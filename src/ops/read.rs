use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::cancel::CancelToken;
use crate::error::{FsError, FsResult};
use crate::sandbox::{Sandbox, map_cap_io_err};

#[derive(Debug, Default)]
pub struct ReadTextOptions {
    pub head: Option<usize>,
    pub tail: Option<usize>,
    /// Optional 1-indexed start line for range reads.
    pub offset_line: Option<usize>,
    /// Optional maximum number of lines to read starting from `offset_line`.
    pub limit_lines: Option<usize>,
}

#[derive(Debug)]
pub struct ReadTextOutput {
    pub content: String,
    pub bytes_read: u64,
}

#[derive(Debug)]
pub struct ReadMediaOutput {
    pub data_base64: String,
    pub mime_type: String,
    pub bytes_read: u64,
}

#[derive(Debug)]
pub struct MultiFileResult {
    pub path: String,
    pub content: Result<String, String>,
    pub bytes_read: u64,
}

/// Read text from a sandboxed file with optional streaming `head`, backwards-chunked `tail`,
/// or line-range (`offset_line` + `limit_lines`) selection.
pub fn read_text_file(
    sandbox: &Sandbox,
    path: &str,
    opts: &ReadTextOptions,
    cancel: &CancelToken,
) -> FsResult<ReadTextOutput> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }
    if opts.head.is_some() && opts.tail.is_some() {
        return Err(FsError::InvalidInput(
            "Cannot specify both head and tail parameters simultaneously".to_string(),
        ));
    }

    let resolved = sandbox.resolve(path)?;
    let abs_display = resolved.abs_path.to_string_lossy().into_owned();

    // Stat BEFORE open to avoid blocking on FIFOs and to return exact ENOENT / EISDIR errors
    let meta = resolved
        .root
        .dir
        .symlink_metadata(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, "lstat", &abs_display))?;

    if meta.is_dir() {
        return Err(FsError::PosixIo(format!(
            "EISDIR: illegal operation on a directory, read '{}'",
            abs_display
        )));
    }
    if !meta.is_file() {
        return Err(FsError::InvalidInput(format!(
            "Refusing to read non-regular file: {}",
            abs_display
        )));
    }

    let file = resolved
        .root
        .dir
        .open(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, "open", &abs_display))?;

    if let Some(n) = opts.head {
        return read_head_lines(file, n, sandbox.max_read_bytes(), cancel);
    }
    if let Some(n) = opts.tail {
        return read_tail_lines(file, n, sandbox.max_read_bytes(), cancel);
    }
    if opts.offset_line.is_some() || opts.limit_lines.is_some() {
        let start = opts.offset_line.unwrap_or(1).max(1);
        let limit = opts.limit_lines.unwrap_or(usize::MAX);
        return read_line_range(file, start, limit, sandbox.max_read_bytes(), cancel);
    }

    let size = meta.len();
    if size > sandbox.max_read_bytes() {
        return Err(FsError::LimitExceeded(format!(
            "File '{}' is {} bytes, exceeding max_read_bytes ({}). Use 'head', 'tail', or 'offset_line'/'limit_lines'.",
            path,
            size,
            sandbox.max_read_bytes()
        )));
    }

    let mut buf = Vec::with_capacity(size as usize);
    let mut reader = file;
    reader
        .read_to_end(&mut buf)
        .map_err(|e| map_cap_io_err(e, "read", &abs_display))?;
    let bytes_read = buf.len() as u64;
    let content = String::from_utf8(buf).map_err(|_| {
        FsError::InvalidInput(format!(
            "File '{}' is not valid UTF-8 text; use read_media_file for binary content",
            path
        ))
    })?;

    Ok(ReadTextOutput {
        content,
        bytes_read,
    })
}

fn read_head_lines(
    file: cap_std::fs::File,
    num_lines: usize,
    max_bytes: u64,
    cancel: &CancelToken,
) -> FsResult<ReadTextOutput> {
    if num_lines == 0 {
        return Ok(ReadTextOutput {
            content: String::new(),
            bytes_read: 0,
        });
    }
    let mut reader = BufReader::new(file);
    let mut lines: Vec<String> = Vec::with_capacity(num_lines.min(1024));
    let mut line = String::new();
    let mut total_bytes: u64 = 0;

    for _ in 0..num_lines {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        total_bytes += n as u64;
        if total_bytes > max_bytes {
            return Err(FsError::LimitExceeded(format!(
                "Head read exceeded max_read_bytes ({})",
                max_bytes
            )));
        }
        // Normalize both LF and CRLF line endings cleanly (#5187)
        let stripped = line.trim_end_matches('\n');
        let stripped = stripped.strip_suffix('\r').unwrap_or(stripped);
        lines.push(stripped.to_string());
    }

    Ok(ReadTextOutput {
        content: lines.join("\n"),
        bytes_read: total_bytes,
    })
}

fn read_line_range(
    file: cap_std::fs::File,
    start_line_1based: usize,
    limit_lines: usize,
    max_bytes: u64,
    cancel: &CancelToken,
) -> FsResult<ReadTextOutput> {
    if limit_lines == 0 {
        return Ok(ReadTextOutput {
            content: String::new(),
            bytes_read: 0,
        });
    }
    let mut reader = BufReader::new(file);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut current_line = 0usize;
    let mut collected = 0usize;
    let mut bytes_read = 0u64;

    loop {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        current_line += 1;
        if current_line < start_line_1based {
            continue;
        }
        bytes_read += n as u64;
        if bytes_read > max_bytes {
            return Err(FsError::LimitExceeded(format!(
                "Range read exceeded max_read_bytes ({})",
                max_bytes
            )));
        }
        let stripped = line.trim_end_matches('\n');
        let stripped = stripped.strip_suffix('\r').unwrap_or(stripped);
        lines.push(stripped.to_string());
        collected += 1;
        if collected >= limit_lines {
            break;
        }
    }

    Ok(ReadTextOutput {
        content: lines.join("\n"),
        bytes_read,
    })
}

/// Memory-efficient backwards chunk reader for `tail`. Reads 8 KiB chunks from EOF
/// and normalizes CRLF -> LF (including CRLF pairs split across chunk boundaries).
fn read_tail_lines(
    mut file: cap_std::fs::File,
    num_lines: usize,
    max_bytes: u64,
    cancel: &CancelToken,
) -> FsResult<ReadTextOutput> {
    if num_lines == 0 {
        return Ok(ReadTextOutput {
            content: String::new(),
            bytes_read: 0,
        });
    }

    const CHUNK_SIZE: usize = 8192;
    let file_size = file.metadata()?.len();
    if file_size == 0 {
        return Ok(ReadTextOutput {
            content: String::new(),
            bytes_read: 0,
        });
    }

    let mut pos = file_size;
    let mut chunks: VecDeque<Vec<u8>> = VecDeque::new();
    let mut newline_count = 0usize;
    let mut total_read = 0u64;
    let mut ignored_trailing_newline = false;

    while pos > 0 && newline_count < num_lines {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        let read_len = (pos as usize).min(CHUNK_SIZE);
        pos -= read_len as u64;
        file.seek(SeekFrom::Start(pos))?;

        let mut chunk = vec![0u8; read_len];
        file.read_exact(&mut chunk)?;
        total_read += read_len as u64;

        if total_read > max_bytes {
            return Err(FsError::LimitExceeded(format!(
                "Tail read exceeded max_read_bytes ({})",
                max_bytes
            )));
        }

        let mut iter_end = chunk.len();
        if !ignored_trailing_newline && pos + read_len as u64 == file_size {
            ignored_trailing_newline = true;
            if chunk.last() == Some(&b'\n') {
                iter_end -= 1;
            }
        }
        for &b in chunk[..iter_end].iter().rev() {
            if b == b'\n' {
                newline_count += 1;
                if newline_count >= num_lines {
                    break;
                }
            }
        }
        chunks.push_front(chunk);
    }

    let mut combined = Vec::with_capacity(total_read as usize);
    for c in chunks {
        combined.extend_from_slice(&c);
    }

    // Trim single trailing newline at EOF if present
    if combined.last() == Some(&b'\n') {
        combined.pop();
        if combined.last() == Some(&b'\r') {
            combined.pop();
        }
    }

    // Keep only the last `num_lines` lines
    let mut found = 0usize;
    let mut slice_start = 0usize;
    for (idx, &b) in combined.iter().enumerate().rev() {
        if b == b'\n' {
            found += 1;
            if found == num_lines {
                slice_start = idx + 1;
                break;
            }
        }
    }

    let raw_str = String::from_utf8_lossy(&combined[slice_start..]);
    let content = raw_str.replace("\r\n", "\n");
    Ok(ReadTextOutput {
        content,
        bytes_read: total_read,
    })
}

/// Read binary/media file as base64 with MIME type detection.
pub fn read_media_file(
    sandbox: &Sandbox,
    path: &str,
    cancel: &CancelToken,
) -> FsResult<ReadMediaOutput> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let resolved = sandbox.resolve(path)?;
    let abs_display = resolved.abs_path.to_string_lossy().into_owned();

    let meta = resolved
        .root
        .dir
        .symlink_metadata(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, "lstat", &abs_display))?;

    if meta.is_dir() {
        return Err(FsError::PosixIo(format!(
            "EISDIR: illegal operation on a directory, read '{}'",
            abs_display
        )));
    }
    if !meta.is_file() {
        return Err(FsError::InvalidInput(format!(
            "Refusing to read non-regular file: {}",
            abs_display
        )));
    }

    let size = meta.len();
    if size > sandbox.max_read_bytes() {
        return Err(FsError::LimitExceeded(format!(
            "Media file '{}' is {} bytes, exceeding max_read_bytes ({})",
            path,
            size,
            sandbox.max_read_bytes()
        )));
    }

    let mut file = resolved
        .root
        .dir
        .open(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, "open", &abs_display))?;

    let mut buf = Vec::with_capacity(size as usize);
    file.read_to_end(&mut buf)
        .map_err(|e| map_cap_io_err(e, "read", &abs_display))?;
    let bytes_read = buf.len() as u64;
    let mime_type = detect_mime_type(&resolved.abs_path).to_string();
    let data_base64 = BASE64.encode(&buf);

    Ok(ReadMediaOutput {
        data_base64,
        mime_type,
        bytes_read,
    })
}

/// Read multiple text files in a single call, returning per-file content or error strings.
pub fn read_multiple_files(
    sandbox: &Sandbox,
    paths: &[String],
    cancel: &CancelToken,
) -> FsResult<Vec<MultiFileResult>> {
    let mut results = Vec::with_capacity(paths.len());
    let default_opts = ReadTextOptions::default();

    for path in paths {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        match read_text_file(sandbox, path, &default_opts, cancel) {
            Ok(out) => results.push(MultiFileResult {
                path: path.clone(),
                content: Ok(out.content),
                bytes_read: out.bytes_read,
            }),
            Err(FsError::Cancelled) => return Err(FsError::Cancelled),
            Err(err) => results.push(MultiFileResult {
                path: path.clone(),
                content: Err(err.to_string()),
                bytes_read: 0,
            }),
        }
    }
    Ok(results)
}

fn detect_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());

    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("m4a") => "audio/mp4",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

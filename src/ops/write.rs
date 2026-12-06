use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cap_std::fs::{Dir, OpenOptions};
use serde::Deserialize;
use similar::TextDiff;

use crate::cancel::CancelToken;
use crate::error::{FsError, FsResult};
use crate::sandbox::{Sandbox, map_cap_io_err};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Deserialize)]
pub struct EditOperation {
    #[serde(rename = "oldText")]
    pub old_text: String,
    #[serde(rename = "newText")]
    pub new_text: String,
}

#[derive(Debug)]
pub struct WriteOutput {
    pub bytes_written: u64,
    pub path: PathBuf,
}

#[derive(Debug)]
pub struct EditOutput {
    pub diff: String,
    pub bytes_written: u64,
    pub dry_run: bool,
}

/// Atomically write content to a file inside the capability sandbox
/// (write to sibling temp file + optional sync + atomic rename via `cap_std::fs::Dir`).
pub fn write_file(
    sandbox: &Sandbox,
    path: &str,
    content: &str,
    cancel: &CancelToken,
) -> FsResult<WriteOutput> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let resolved = sandbox.resolve_writable(path)?;
    if resolved.is_root() {
        return Err(FsError::InvalidInput(
            "Cannot write file directly to root directory path".to_string(),
        ));
    }

    atomic_write_in_dir(
        &resolved.root.dir,
        resolved.cap_path(),
        content.as_bytes(),
        sandbox.fsync_writes(),
        path,
    )?;

    Ok(WriteOutput {
        bytes_written: content.len() as u64,
        path: resolved.abs_path,
    })
}

/// Append text verbatim to a file inside the capability sandbox (creating it if it does not exist).
pub fn append_file(
    sandbox: &Sandbox,
    path: &str,
    content: &str,
    cancel: &CancelToken,
) -> FsResult<WriteOutput> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let resolved = sandbox.resolve_writable(path)?;
    if resolved.is_root() {
        return Err(FsError::InvalidInput(
            "Cannot append directly to a root directory path".to_string(),
        ));
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);

    let mut file = resolved
        .root
        .dir
        .open_with(resolved.cap_path(), &opts)
        .map_err(|e| map_cap_io_err(e, path))?;

    file.write_all(content.as_bytes())
        .map_err(|e| map_cap_io_err(e, path))?;
    if sandbox.fsync_writes() {
        file.sync_data().map_err(|e| map_cap_io_err(e, path))?;
    }

    Ok(WriteOutput {
        bytes_written: content.len() as u64,
        path: resolved.abs_path,
    })
}

/// Copy a file within the capability sandbox without overwriting an existing destination.
pub fn copy_file(
    sandbox: &Sandbox,
    source: &str,
    destination: &str,
    cancel: &CancelToken,
) -> FsResult<(PathBuf, PathBuf, u64)> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let src = sandbox.resolve(source)?;
    let dst = sandbox.resolve_writable(destination)?;

    if src.is_root() || dst.is_root() {
        return Err(FsError::InvalidInput(
            "Cannot copy a root directory".to_string(),
        ));
    }

    let mut src_file = src
        .root
        .dir
        .open(src.cap_path())
        .map_err(|e| map_cap_io_err(e, source))?;
    let meta = src_file.metadata().map_err(|e| map_cap_io_err(e, source))?;
    if !meta.is_file() {
        return Err(FsError::InvalidInput(format!(
            "Source '{}' is not a regular file",
            source
        )));
    }

    // Destination must not already exist (create_new enforces atomic O_EXCL)
    let mut dst_opts = OpenOptions::new();
    dst_opts.write(true).create_new(true);
    let mut dst_file = dst
        .root
        .dir
        .open_with(dst.cap_path(), &dst_opts)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                FsError::InvalidInput(format!("Destination '{}' already exists", destination))
            } else {
                map_cap_io_err(e, destination)
            }
        })?;

    let copied = match std::io::copy(&mut src_file, &mut dst_file) {
        Ok(n) => {
            if sandbox.fsync_writes() {
                if let Err(err) = dst_file.sync_data() {
                    drop(dst_file);
                    let _ = dst.root.dir.remove_file(dst.cap_path());
                    return Err(map_cap_io_err(err, destination));
                }
            }
            n
        }
        Err(err) => {
            drop(dst_file);
            let _ = dst.root.dir.remove_file(dst.cap_path());
            return Err(map_cap_io_err(err, destination));
        }
    };

    Ok((src.abs_path, dst.abs_path, copied))
}

/// Apply one or more pattern edits to a file, supporting exact matching and
/// indentation-preserving whitespace-normalized matching, returning a unified diff.
pub fn edit_file(
    sandbox: &Sandbox,
    path: &str,
    edits: &[EditOperation],
    dry_run: bool,
    cancel: &CancelToken,
) -> FsResult<EditOutput> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }
    if edits.is_empty() {
        return Err(FsError::InvalidInput(
            "At least one edit operation is required".to_string(),
        ));
    }

    let resolved = if dry_run {
        sandbox.resolve(path)?
    } else {
        sandbox.resolve_writable(path)?
    };

    let mut file = resolved
        .root
        .dir
        .open(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, path))?;

    let size = file.metadata()?.len();
    if size > sandbox.max_read_bytes() {
        return Err(FsError::LimitExceeded(format!(
            "File '{}' is {} bytes, exceeding max_read_bytes ({})",
            path,
            size,
            sandbox.max_read_bytes()
        )));
    }

    let mut raw = String::with_capacity(size as usize);
    file.read_to_string(&mut raw)?;
    drop(file);

    let had_crlf = raw.contains("\r\n");
    let original_lf = normalize_line_endings(&raw);
    let mut modified_lf = original_lf.clone();

    for edit in edits {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        let norm_old = normalize_line_endings(&edit.old_text);
        let norm_new = normalize_line_endings(&edit.new_text);

        if norm_old.is_empty() {
            return Err(FsError::InvalidInput(
                "Edit oldText must not be empty".to_string(),
            ));
        }

        if let Some(pos) = modified_lf.find(&norm_old) {
            let mut next =
                String::with_capacity(modified_lf.len() - norm_old.len() + norm_new.len());
            next.push_str(&modified_lf[..pos]);
            next.push_str(&norm_new);
            next.push_str(&modified_lf[pos + norm_old.len()..]);
            modified_lf = next;
        } else if let Some(replaced) = replace_whitespace_normalized(&modified_lf, &norm_old, &norm_new) {
            modified_lf = replaced;
        } else {
            return Err(FsError::InvalidInput(format!(
                "Could not find exact match for edit:\n{}",
                edit.old_text
            )));
        }
    }

    let display_name = resolved.abs_path.to_string_lossy();
    let diff = TextDiff::from_lines(&original_lf, &modified_lf)
        .unified_diff()
        .header(&format!("a/{}", display_name), &format!("b/{}", display_name))
        .to_string();

    let final_content = if had_crlf {
        modified_lf.replace('\n', "\r\n")
    } else {
        modified_lf
    };

    let bytes_written = if !dry_run {
        atomic_write_in_dir(
            &resolved.root.dir,
            resolved.cap_path(),
            final_content.as_bytes(),
            sandbox.fsync_writes(),
            path,
        )?;
        final_content.len() as u64
    } else {
        0
    };

    Ok(EditOutput {
        diff,
        bytes_written,
        dry_run,
    })
}

/// Create a directory (and any missing parents) inside the capability sandbox.
pub fn create_directory(
    sandbox: &Sandbox,
    path: &str,
    cancel: &CancelToken,
) -> FsResult<PathBuf> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }
    let resolved = sandbox.resolve_writable(path)?;
    if !resolved.is_root() {
        resolved
            .root
            .dir
            .create_dir_all(resolved.cap_path())
            .map_err(|e| map_cap_io_err(e, path))?;
    }
    Ok(resolved.abs_path)
}

/// Move or rename a file or directory within the capability sandbox.
/// Supports atomic rename within the same root and safe copy+remove across different roots.
pub fn move_file(
    sandbox: &Sandbox,
    source: &str,
    destination: &str,
    cancel: &CancelToken,
) -> FsResult<(PathBuf, PathBuf)> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let src = sandbox.resolve_writable(source)?;
    let dst = sandbox.resolve_writable(destination)?;

    if src.is_root() || dst.is_root() {
        return Err(FsError::InvalidInput(
            "Cannot move a root directory itself".to_string(),
        ));
    }

    if src.root.canonical_path == dst.root.canonical_path {
        src.root
            .dir
            .rename(src.cap_path(), &dst.root.dir, dst.cap_path())
            .map_err(|e| map_cap_io_err(e, destination))?;
    } else {
        // Cross-root move: copy through capability handles, then remove source
        let meta = src
            .root
            .dir
            .metadata(src.cap_path())
            .map_err(|e| map_cap_io_err(e, source))?;
        if meta.is_file() {
            src.root
                .dir
                .copy(src.cap_path(), &dst.root.dir, dst.cap_path())
                .map_err(|e| map_cap_io_err(e, destination))?;
            src.root
                .dir
                .remove_file(src.cap_path())
                .map_err(|e| map_cap_io_err(e, source))?;
        } else {
            return Err(FsError::InvalidInput(
                "Moving directories across distinct allowed root boundaries is not supported"
                    .to_string(),
            ));
        }
    }

    Ok((src.abs_path, dst.abs_path))
}

fn atomic_write_in_dir(
    dir: &Dir,
    target_rel: &Path,
    data: &[u8],
    fsync: bool,
    hint: &str,
) -> FsResult<()> {
    let parent = target_rel.parent().unwrap_or_else(|| Path::new(""));
    let file_name = target_rel
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| FsError::InvalidInput(format!("Invalid file name in '{}'", hint)))?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(".mcp-tmp-{}-{}-{}", pid, seq, file_name);
    let tmp_rel = if parent.as_os_str().is_empty() {
        PathBuf::from(&tmp_name)
    } else {
        parent.join(&tmp_name)
    };

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);

    let mut tmp_file = dir
        .open_with(&tmp_rel, &opts)
        .map_err(|e| map_cap_io_err(e, hint))?;

    let write_res = tmp_file.write_all(data).and_then(|_| {
        if fsync {
            tmp_file.sync_data()
        } else {
            Ok(())
        }
    });
    if let Err(err) = write_res {
        drop(tmp_file);
        let _ = dir.remove_file(&tmp_rel);
        return Err(map_cap_io_err(err, hint));
    }
    drop(tmp_file);

    if let Err(err) = dir.rename(&tmp_rel, dir, target_rel) {
        let _ = dir.remove_file(&tmp_rel);
        return Err(map_cap_io_err(err, hint));
    }

    Ok(())
}

fn normalize_line_endings(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// Fallback line-based matcher ignoring leading/trailing whitespace on each line,
/// preserving the target file's base indentation on the replaced block.
fn replace_whitespace_normalized(content: &str, old_text: &str, new_text: &str) -> Option<String> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let old_lines: Vec<&str> = old_text.split('\n').collect();
    if old_lines.is_empty() || old_lines.len() > content_lines.len() {
        return None;
    }

    for i in 0..=(content_lines.len() - old_lines.len()) {
        let matched = old_lines
            .iter()
            .enumerate()
            .all(|(j, old_line)| content_lines[i + j].trim() == old_line.trim());

        if matched {
            let orig_indent = leading_whitespace(content_lines[i]);
            let old_indent = leading_whitespace(old_lines[0]);
            let new_lines: Vec<String> = new_text
                .split('\n')
                .enumerate()
                .map(|(idx, line)| {
                    if idx == 0 {
                        format!("{}{}", orig_indent, line.trim_start())
                    } else if let Some(stripped) = line.strip_prefix(old_indent) {
                        format!("{}{}", orig_indent, stripped)
                    } else {
                        line.to_string()
                    }
                })
                .collect();

            let mut out_lines: Vec<String> = Vec::with_capacity(
                content_lines.len() - old_lines.len() + new_lines.len(),
            );
            for l in &content_lines[..i] {
                out_lines.push((*l).to_string());
            }
            out_lines.extend(new_lines);
            for l in &content_lines[i + old_lines.len()..] {
                out_lines.push((*l).to_string());
            }
            return Some(out_lines.join("\n"));
        }
    }
    None
}

fn leading_whitespace(line: &str) -> &str {
    let trimmed = line.trim_start();
    &line[..(line.len() - trimmed.len())]
}

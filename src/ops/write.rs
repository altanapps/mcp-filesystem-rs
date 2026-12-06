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
    let abs_display = resolved.abs_path.to_string_lossy().into_owned();
    if resolved.is_root() {
        return Err(FsError::InvalidInput(format!(
            "Refusing to write: not a regular file: {}",
            abs_display
        )));
    }

    // If destination already exists, refuse overwriting a directory or non-regular file (FIFO/socket)
    let exists = match resolved.root.dir.symlink_metadata(resolved.cap_path()) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(FsError::InvalidInput(format!(
                    "Refusing to write: not a regular file: {}",
                    abs_display
                )));
            }
            true
        }
        Err(_) => false,
    };

    write_file_preserving_inode(
        &resolved.root.dir,
        resolved.cap_path(),
        content.as_bytes(),
        exists,
        sandbox.fsync_writes(),
        &abs_display,
    )?;

    Ok(WriteOutput {
        bytes_written: content.len() as u64,
        path: resolved.abs_path,
    })
}

/// Append text verbatim to a file inside the capability sandbox (creating it if it does not exist).
/// Refuses directories, FIFOs, and non-regular files without blocking.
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
    let abs_display = resolved.abs_path.to_string_lossy().into_owned();
    if resolved.is_root() {
        return Err(FsError::InvalidInput(format!(
            "Refusing to append: not a regular file: {}",
            abs_display
        )));
    }

    // Stat BEFORE open so FIFOs never block and directories get a clear error
    if let Ok(meta) = resolved.root.dir.symlink_metadata(resolved.cap_path())
        && !meta.is_file()
    {
        return Err(FsError::InvalidInput(format!(
            "Refusing to append: not a regular file: {}",
            abs_display
        )));
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);

    let mut file = resolved
        .root
        .dir
        .open_with(resolved.cap_path(), &opts)
        .map_err(|e| map_cap_io_err(e, "open", &abs_display))?;

    file.write_all(content.as_bytes())
        .map_err(|e| map_cap_io_err(e, "write", &abs_display))?;
    if sandbox.fsync_writes() {
        file.sync_data()
            .map_err(|e| map_cap_io_err(e, "fsync", &abs_display))?;
    }

    Ok(WriteOutput {
        bytes_written: content.len() as u64,
        path: resolved.abs_path,
    })
}

/// Copy a file within the capability sandbox without overwriting an existing destination,
/// preserving permissions and modification time.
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
    let src_display = src.abs_path.to_string_lossy().into_owned();
    let dst_display = dst.abs_path.to_string_lossy().into_owned();

    if src.is_root() {
        return Err(FsError::InvalidInput(format!(
            "Cannot copy a directory: {}",
            src_display
        )));
    }
    if dst.is_root() {
        return Err(FsError::AlreadyExists(dst_display));
    }

    // Stat source before open (avoids blocking on FIFOs and catches directories)
    let meta = src
        .root
        .dir
        .symlink_metadata(src.cap_path())
        .map_err(|e| map_cap_io_err(e, "lstat", &src_display))?;
    if meta.is_dir() {
        return Err(FsError::InvalidInput(format!(
            "Cannot copy a directory: {}",
            src_display
        )));
    }
    if !meta.is_file() {
        return Err(FsError::InvalidInput(format!(
            "Cannot copy: not a regular file: {}",
            src_display
        )));
    }

    let src_perms = meta.permissions();
    let src_mtime = meta.modified().ok();

    let mut src_file = src
        .root
        .dir
        .open(src.cap_path())
        .map_err(|e| map_cap_io_err(e, "open", &src_display))?;

    // Destination must not already exist (create_new enforces atomic O_EXCL)
    let mut dst_opts = OpenOptions::new();
    dst_opts.write(true).create_new(true);
    let mut dst_file = dst
        .root
        .dir
        .open_with(dst.cap_path(), &dst_opts)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                FsError::AlreadyExists(dst_display.clone())
            } else {
                map_cap_io_err(e, "open", &dst_display)
            }
        })?;

    let copied = match std::io::copy(&mut src_file, &mut dst_file) {
        Ok(n) => {
            if sandbox.fsync_writes()
                && let Err(err) = dst_file.sync_data()
            {
                drop(dst_file);
                let _ = dst.root.dir.remove_file(dst.cap_path());
                return Err(map_cap_io_err(err, "fsync", &dst_display));
            }
            // Preserve permissions and modification time on best-effort basis
            let _ = dst_file.set_permissions(src_perms);
            if let Some(mtime) = src_mtime {
                let std_file = dst_file.into_std();
                let _ = std_file.set_modified(mtime.into_std());
            }
            n
        }
        Err(err) => {
            drop(dst_file);
            let _ = dst.root.dir.remove_file(dst.cap_path());
            return Err(map_cap_io_err(err, "copy", &dst_display));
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
            "Refusing to edit non-regular file: {}",
            abs_display
        )));
    }

    let size = meta.len();
    if size > sandbox.max_read_bytes() {
        return Err(FsError::LimitExceeded(format!(
            "File '{}' is {} bytes, exceeding max_read_bytes ({})",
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

    let mut raw = String::with_capacity(size as usize);
    file.read_to_string(&mut raw)
        .map_err(|e| map_cap_io_err(e, "read", &abs_display))?;
    drop(file);

    let had_crlf = raw.contains("\r\n");
    let original_lf = normalize_line_endings(&raw);
    let mut modified_lf = original_lf.clone();

    for (edit_idx, edit) in edits.iter().enumerate() {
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
        } else {
            match replace_whitespace_normalized(
                &modified_lf,
                &norm_old,
                &norm_new,
                edit_idx + 1,
                edits.len(),
            ) {
                Ok(replaced) => modified_lf = replaced,
                Err(msg) => return Err(FsError::InvalidInput(msg)),
            }
        }
    }

    let raw_diff = TextDiff::from_lines(&original_lf, &modified_lf)
        .unified_diff()
        .header(
            &format!("{}\toriginal", abs_display),
            &format!("{}\tmodified", abs_display),
        )
        .to_string();
    let diff_body = format!(
        "Index: {}\n===================================================================\n{}",
        abs_display, raw_diff
    );
    let diff = fence_diff(&diff_body);

    let final_content = if had_crlf {
        modified_lf.replace('\n', "\r\n")
    } else {
        modified_lf
    };

    let bytes_written = if !dry_run {
        write_file_preserving_inode(
            &resolved.root.dir,
            resolved.cap_path(),
            final_content.as_bytes(),
            true,
            sandbox.fsync_writes(),
            &abs_display,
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
pub fn create_directory(sandbox: &Sandbox, path: &str, cancel: &CancelToken) -> FsResult<PathBuf> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }
    let resolved = sandbox.resolve_writable_create_dir(path)?;
    if !resolved.is_root() {
        resolved
            .root
            .dir
            .create_dir_all(resolved.cap_path())
            .map_err(|e| map_cap_io_err(e, "mkdir", &resolved.abs_path.to_string_lossy()))?;
    }
    Ok(resolved.abs_path)
}

/// Move or rename a file or directory within the capability sandbox.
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
    let src_display = src.abs_path.to_string_lossy().into_owned();
    let dst_display = dst.abs_path.to_string_lossy().into_owned();

    if src.is_root() || dst.is_root() {
        return Err(FsError::InvalidInput(
            "Cannot move a root directory itself".to_string(),
        ));
    }

    // Prevent moving a directory into its own subtree (#5555)
    if dst.abs_path.starts_with(&src.abs_path) && dst.abs_path != src.abs_path {
        return Err(FsError::InvalidInput(format!(
            "Cannot move a directory into itself: {} is inside {}",
            dst_display, src_display
        )));
    }

    // Refuse overwriting an existing destination
    if dst.root.dir.symlink_metadata(dst.cap_path()).is_ok() {
        return Err(FsError::AlreadyExists(dst_display));
    }

    if src.root.canonical_path == dst.root.canonical_path {
        src.root
            .dir
            .rename(src.cap_path(), &dst.root.dir, dst.cap_path())
            .map_err(|e| map_cap_io_err(e, "rename", &dst_display))?;
    } else {
        let meta = src
            .root
            .dir
            .symlink_metadata(src.cap_path())
            .map_err(|e| map_cap_io_err(e, "lstat", &src_display))?;
        if meta.is_file() {
            src.root
                .dir
                .copy(src.cap_path(), &dst.root.dir, dst.cap_path())
                .map_err(|e| map_cap_io_err(e, "copy", &dst_display))?;
            src.root
                .dir
                .remove_file(src.cap_path())
                .map_err(|e| map_cap_io_err(e, "unlink", &src_display))?;
        } else {
            return Err(FsError::InvalidInput(
                "Moving directories across distinct allowed root boundaries is not supported"
                    .to_string(),
            ));
        }
    }

    Ok((src.abs_path, dst.abs_path))
}

/// Write an existing regular file in-place (preserving inode, birthtime, permissions, hard links,
/// and respecting read-only `0444` mode per upstream #4512) or create a new file atomically.
fn write_file_preserving_inode(
    dir: &Dir,
    target_rel: &Path,
    data: &[u8],
    exists: bool,
    fsync: bool,
    hint: &str,
) -> FsResult<()> {
    if exists {
        let mut opts = OpenOptions::new();
        opts.write(true).truncate(true);
        let mut file = dir
            .open_with(target_rel, &opts)
            .map_err(|e| map_cap_io_err(e, "open", hint))?;
        file.write_all(data)
            .map_err(|e| map_cap_io_err(e, "write", hint))?;
        if fsync {
            file.sync_data()
                .map_err(|e| map_cap_io_err(e, "fsync", hint))?;
        }
        Ok(())
    } else {
        atomic_write_in_dir(dir, target_rel, data, fsync, hint)
    }
}

fn fence_diff(body: &str) -> String {
    let mut fence_len = 3usize;
    let mut run = 0usize;
    for ch in body.chars() {
        if ch == '`' {
            run += 1;
            if run >= fence_len {
                fence_len = run + 1;
            }
        } else {
            run = 0;
        }
    }
    let fence: String = "`".repeat(fence_len);
    format!(
        "{}diff\n{}\n{}\n\n",
        fence,
        body.trim_end_matches('\n'),
        fence
    )
}

#[allow(dead_code)]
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
        .map_err(|e| map_cap_io_err(e, "open", hint))?;

    let write_res = tmp_file
        .write_all(data)
        .and_then(|_| if fsync { tmp_file.sync_data() } else { Ok(()) });
    if let Err(err) = write_res {
        drop(tmp_file);
        let _ = dir.remove_file(&tmp_rel);
        return Err(map_cap_io_err(err, "write", hint));
    }
    drop(tmp_file);

    if let Err(err) = dir.rename(&tmp_rel, dir, target_rel) {
        let _ = dir.remove_file(&tmp_rel);
        return Err(map_cap_io_err(err, "rename", hint));
    }

    Ok(())
}

fn normalize_line_endings(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// Fallback line-based matcher ignoring leading/trailing whitespace on each line,
/// properly handling trailing newlines in `old_text` and `new_text` and preserving
/// the target file's base indentation.
fn replace_whitespace_normalized(
    content: &str,
    old_text: &str,
    new_text: &str,
    edit_num: usize,
    total_edits: usize,
) -> Result<String, String> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let old_has_trailing_nl = old_text.ends_with('\n');
    let old_core = if old_has_trailing_nl {
        &old_text[..old_text.len() - 1]
    } else {
        old_text
    };
    let old_lines: Vec<&str> = old_core.split('\n').collect();
    if old_lines.is_empty() || old_lines.len() > content_lines.len() {
        return Err(format_no_match_error(
            edit_num,
            total_edits,
            old_text,
            &content_lines,
            None,
        ));
    }

    let mut matched_at_eof_without_nl = false;

    for i in 0..=(content_lines.len() - old_lines.len()) {
        let matched = old_lines
            .iter()
            .enumerate()
            .all(|(j, old_line)| content_lines[i + j].trim() == old_line.trim());

        if !matched {
            continue;
        }

        let end_idx = i + old_lines.len();
        // If oldText ended with '\n', the file must actually have a newline after this matched run
        // (i.e., end_idx < content_lines.len()).
        if old_has_trailing_nl && end_idx >= content_lines.len() {
            matched_at_eof_without_nl = true;
            continue;
        }

        // Handle empty newText when oldText ends with '\n': delete matched lines + their newline
        if old_has_trailing_nl && new_text.is_empty() {
            let mut out_lines: Vec<String> =
                Vec::with_capacity(content_lines.len() - old_lines.len());
            for l in &content_lines[..i] {
                out_lines.push((*l).to_string());
            }
            for l in &content_lines[end_idx..] {
                out_lines.push((*l).to_string());
            }
            return Ok(out_lines.join("\n"));
        }

        let new_has_trailing_nl = new_text.ends_with('\n');
        let new_core = if old_has_trailing_nl && new_has_trailing_nl {
            &new_text[..new_text.len() - 1]
        } else {
            new_text
        };

        let replacement_lines: Vec<&str> = new_core.split('\n').collect();
        let mut edit_sample: Vec<&str> =
            Vec::with_capacity(old_lines.len() + replacement_lines.len());
        edit_sample.extend_from_slice(&old_lines);
        edit_sample.extend_from_slice(&replacement_lines);
        let edit_unit = indent_unit(&edit_sample);
        let file_unit = indent_unit(&content_lines);

        let mut new_lines: Vec<String> = replacement_lines
            .iter()
            .enumerate()
            .map(|(j, line)| {
                let k = j.min(old_lines.len() - 1);
                reindent_line(
                    line,
                    content_lines[i + k],
                    old_lines[k],
                    &edit_unit,
                    &file_unit,
                )
            })
            .collect();

        // If oldText consumed a trailing newline but newText did not, join newText's last line
        // directly onto the line that followed oldText.
        let mut resume_idx = end_idx;
        if old_has_trailing_nl && !new_has_trailing_nl && resume_idx < content_lines.len() {
            if let Some(last) = new_lines.last_mut() {
                last.push_str(content_lines[resume_idx]);
            }
            resume_idx += 1;
        }

        let mut out_lines: Vec<String> = Vec::with_capacity(content_lines.len() + new_lines.len());
        for l in &content_lines[..i] {
            out_lines.push((*l).to_string());
        }
        out_lines.extend(new_lines);
        for l in &content_lines[resume_idx..] {
            out_lines.push((*l).to_string());
        }
        return Ok(out_lines.join("\n"));
    }

    if matched_at_eof_without_nl {
        let reason = format!(
            "oldText line {} (\"\") runs past the end of the file, which ends at line {}.",
            old_lines.len() + 1,
            content_lines.len()
        );
        return Err(format_no_match_error(
            edit_num,
            total_edits,
            old_text,
            &content_lines,
            Some(&reason),
        ));
    }

    Err(format_no_match_error(
        edit_num,
        total_edits,
        old_text,
        &content_lines,
        None,
    ))
}

fn format_no_match_error(
    edit_num: usize,
    total_edits: usize,
    old_text: &str,
    content_lines: &[&str],
    detail: Option<&str>,
) -> String {
    let total = content_lines.len();
    // Drop trailing empty split element when file ends with '\n' for clean display count
    let display_lines = if total > 1 && content_lines.last() == Some(&"") {
        &content_lines[..total - 1]
    } else {
        content_lines
    };
    let disp_total = display_lines.len().max(1);
    let end_idx = disp_total.min(20);
    let width = end_idx.to_string().len();
    let snippet: Vec<String> = display_lines[..end_idx]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{:>width$}: {}", i + 1, l, width = width))
        .collect();

    let after_note = if edit_num > 1 {
        ", after the earlier edits in this call"
    } else {
        ""
    };
    let reason = detail.unwrap_or(
        "oldText must match the file's text exactly; only line endings, and leading and trailing whitespace on whole lines, may differ. No edits were applied.",
    );
    format!(
        "Could not find exact match for edit {} of {}. {}\n\noldText:\n{}\n\nClosest text in the file (lines 1-{} of {}{}):\n{}\n",
        edit_num,
        total_edits,
        reason,
        old_text,
        end_idx,
        disp_total,
        after_note,
        snippet.join("\n")
    )
}

fn indent_unit(lines: &[&str]) -> String {
    let mut narrowest = usize::MAX;
    for line in lines {
        let indent = leading_whitespace(line);
        if indent.is_empty() || line.trim().is_empty() {
            continue;
        }
        if indent.contains('\t') {
            return "\t".to_string();
        }
        narrowest = narrowest.min(indent.len());
    }
    if narrowest == usize::MAX {
        String::new()
    } else {
        " ".repeat(narrowest)
    }
}

fn reindent_line(
    line: &str,
    file_line: &str,
    old_line: &str,
    edit_unit: &str,
    file_unit: &str,
) -> String {
    let body = line.trim_start();
    if body.is_empty() {
        return line.to_string();
    }
    let file_indent = leading_whitespace(file_line);
    let new_indent = leading_whitespace(line);
    let old_indent = leading_whitespace(old_line);
    let delta = new_indent.len() as isize - old_indent.len() as isize;

    if !edit_unit.is_empty()
        && !file_unit.is_empty()
        && ((edit_unit == "\t") != (file_unit == "\t"))
    {
        let levels = delta / edit_unit.len() as isize;
        let indent = if levels >= 0 {
            format!("{}{}", file_indent, file_unit.repeat(levels as usize))
        } else {
            let cut = ((-levels) as usize) * file_unit.len();
            let keep = file_indent.len().saturating_sub(cut);
            file_indent[..keep].to_string()
        };
        return format!("{}{}", indent, body);
    }

    let indent = if delta >= 0 {
        let extra = &new_indent[new_indent.len() - delta as usize..];
        format!("{}{}", file_indent, extra)
    } else {
        let keep = file_indent.len().saturating_sub((-delta) as usize);
        file_indent[..keep].to_string()
    };
    format!("{}{}", indent, body)
}

fn leading_whitespace(line: &str) -> &str {
    let trimmed = line.trim_start();
    &line[..(line.len() - trimmed.len())]
}

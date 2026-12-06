use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use ignore::{WalkBuilder, WalkState};
use regex::RegexBuilder;
use serde::Serialize;

use crate::cancel::CancelToken;
use crate::error::{FsError, FsResult};
use crate::ops::dir::build_globset;
use crate::sandbox::{RootEntry, Sandbox};

#[derive(Debug, Clone)]
pub struct GrepOptions {
    pub query: String,
    pub fixed_strings: bool,
    pub case_insensitive: bool,
    pub include_pattern: Option<String>,
    pub exclude_patterns: Vec<String>,
    pub respect_gitignore: bool,
    pub include_hidden: bool,
    pub context_lines: usize,
    pub max_matches: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct GrepMatch {
    pub path: String,
    pub line_number: usize,
    pub line: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_before: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_after: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GrepOutput {
    pub matches: Vec<GrepMatch>,
    pub files_scanned: usize,
    pub bytes_scanned: u64,
    pub truncated: bool,
}

/// High-speed parallel content search (ripgrep-style) confined to sandboxed directories.
/// Automatically skips binary files, respects `.gitignore`, and aborts immediately on cancellation.
pub fn grep_files(
    sandbox: &Sandbox,
    path: &str,
    opts: &GrepOptions,
    cancel: &CancelToken,
) -> FsResult<GrepOutput> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }
    if opts.query.is_empty() {
        return Err(FsError::InvalidInput(
            "Grep query must not be empty".to_string(),
        ));
    }

    let resolved = sandbox.resolve(path)?;
    let abs_display = resolved.abs_path.to_string_lossy().into_owned();
    let meta = resolved
        .root
        .dir
        .symlink_metadata(resolved.cap_path())
        .map_err(|e| crate::sandbox::map_cap_io_err(e, "lstat", &abs_display))?;

    let pattern = if opts.fixed_strings {
        regex::escape(&opts.query)
    } else {
        opts.query.clone()
    };

    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(opts.case_insensitive)
        .build()
        .map_err(|e| FsError::InvalidInput(format!("Invalid regex '{}': {}", opts.query, e)))?;

    let includes = match &opts.include_pattern {
        Some(p) if !p.trim().is_empty() => Some(build_globset(std::slice::from_ref(p))?),
        _ => None,
    };
    let excludes = build_globset(&opts.exclude_patterns)?;

    let max_matches = opts.max_matches.max(1);
    let max_file_size = sandbox.max_read_bytes();

    // Fast path: searching a single file directly via capability handle
    if meta.is_file() {
        let mut matches = Vec::new();
        let mut bytes_scanned = 0u64;
        let mut truncated = false;
        scan_file(
            &resolved.root,
            resolved.cap_path(),
            &resolved.abs_path,
            &regex,
            opts.context_lines,
            max_file_size,
            max_matches,
            &mut matches,
            &mut bytes_scanned,
            &mut truncated,
            cancel,
        );
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        return Ok(GrepOutput {
            matches,
            files_scanned: 1,
            bytes_scanned,
            truncated,
        });
    }

    let root_entry = Arc::clone(&resolved.root);
    let root_canon = resolved.root.canonical_path.clone();
    let start_abs = resolved.abs_path.clone();

    let matches_acc: Mutex<Vec<GrepMatch>> = Mutex::new(Vec::with_capacity(max_matches.min(128)));
    let match_count = AtomicUsize::new(0);
    let files_scanned = AtomicUsize::new(0);
    let bytes_scanned = AtomicU64::new(0);
    let truncated = AtomicBool::new(false);

    let mut builder = WalkBuilder::new(&start_abs);
    builder
        .follow_links(false)
        .hidden(!opts.include_hidden)
        .git_ignore(opts.respect_gitignore)
        .git_global(opts.respect_gitignore)
        .git_exclude(opts.respect_gitignore)
        .ignore(opts.respect_gitignore)
        .parents(opts.respect_gitignore);

    builder.build_parallel().run(|| {
        let regex = regex.clone();
        let includes = includes.clone();
        let excludes = excludes.clone();
        let root_entry = Arc::clone(&root_entry);
        let root_canon = root_canon.clone();
        let start_abs = start_abs.clone();
        let cancel = cancel.clone();
        let matches_acc = &matches_acc;
        let match_count = &match_count;
        let files_scanned = &files_scanned;
        let bytes_scanned = &bytes_scanned;
        let truncated = &truncated;
        let context_lines = opts.context_lines;

        Box::new(move |entry_res| {
            if cancel.is_cancelled() {
                return WalkState::Quit;
            }
            if match_count.load(Ordering::Relaxed) >= max_matches {
                truncated.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }

            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };

            let ft = match entry.file_type() {
                Some(ft) => ft,
                None => return WalkState::Continue,
            };
            if ft.is_symlink() {
                return WalkState::Skip;
            }

            let entry_path = entry.path();
            if !entry_path.starts_with(&root_canon) {
                return WalkState::Skip;
            }

            let rel = entry_path.strip_prefix(&start_abs).unwrap_or(entry_path);
            let name = entry.file_name();

            if excludes.is_match(rel) || excludes.is_match(name) {
                return if ft.is_dir() {
                    WalkState::Skip
                } else {
                    WalkState::Continue
                };
            }

            if !ft.is_file() {
                return WalkState::Continue;
            }

            if let Some(ref inc) = includes
                && !inc.is_match(rel)
                && !inc.is_match(name)
            {
                return WalkState::Continue;
            }

            files_scanned.fetch_add(1, Ordering::Relaxed);

            let remaining = max_matches.saturating_sub(match_count.load(Ordering::Relaxed));
            if remaining == 0 {
                truncated.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }

            let Ok(rel_to_root) = entry_path.strip_prefix(&root_canon) else {
                return WalkState::Skip;
            };

            let mut local_matches = Vec::new();
            let mut local_bytes = 0u64;
            let mut local_trunc = false;
            scan_file(
                &root_entry,
                rel_to_root,
                entry_path,
                &regex,
                context_lines,
                max_file_size,
                remaining,
                &mut local_matches,
                &mut local_bytes,
                &mut local_trunc,
                &cancel,
            );
            bytes_scanned.fetch_add(local_bytes, Ordering::Relaxed);

            if !local_matches.is_empty() {
                let added = local_matches.len();
                let mut guard = matches_acc.lock().expect("grep matches mutex poisoned");
                for m in local_matches {
                    if guard.len() < max_matches {
                        guard.push(m);
                    } else {
                        truncated.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                if match_count.fetch_add(added, Ordering::Relaxed) + added >= max_matches {
                    truncated.store(true, Ordering::Relaxed);
                }
            }
            if local_trunc {
                truncated.store(true, Ordering::Relaxed);
            }

            if match_count.load(Ordering::Relaxed) >= max_matches {
                WalkState::Quit
            } else {
                WalkState::Continue
            }
        })
    });

    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let mut matches = matches_acc
        .into_inner()
        .expect("grep matches mutex poisoned");
    matches.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.line_number.cmp(&b.line_number))
    });
    matches.truncate(max_matches);

    Ok(GrepOutput {
        matches,
        files_scanned: files_scanned.load(Ordering::Relaxed),
        bytes_scanned: bytes_scanned.load(Ordering::Relaxed),
        truncated: truncated.load(Ordering::Relaxed),
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_file(
    root: &RootEntry,
    rel_to_root: &Path,
    display_path: &Path,
    regex: &regex::Regex,
    context_lines: usize,
    max_file_size: u64,
    max_matches: usize,
    out: &mut Vec<GrepMatch>,
    bytes_scanned: &mut u64,
    truncated: &mut bool,
    cancel: &CancelToken,
) {
    let Ok(file) = root.dir.open(rel_to_root) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_file_size {
        return;
    }

    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    if reader.read_to_end(&mut buf).is_err() {
        return;
    }
    *bytes_scanned += buf.len() as u64;

    // Skip binary files by checking the first 8 KiB for NUL bytes (ripgrep heuristic)
    let probe_len = buf.len().min(8192);
    if buf[..probe_len].contains(&0) {
        return;
    }

    let text = match std::str::from_utf8(&buf) {
        Ok(s) => s,
        Err(_) => return,
    };

    // Fast path: check whole file first before splitting lines
    if !regex.is_match(text) {
        return;
    }

    let path_str = display_path.to_string_lossy().into_owned();
    let lines: Vec<&str> = text.lines().collect();

    for (idx, line) in lines.iter().enumerate() {
        if cancel.is_cancelled() {
            return;
        }
        if regex.is_match(line) {
            if out.len() >= max_matches {
                *truncated = true;
                return;
            }
            let context_before = if context_lines > 0 {
                let start = idx.saturating_sub(context_lines);
                lines[start..idx].iter().map(|s| (*s).to_string()).collect()
            } else {
                Vec::new()
            };
            let context_after = if context_lines > 0 {
                let end = (idx + 1 + context_lines).min(lines.len());
                lines[idx + 1..end]
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            } else {
                Vec::new()
            };

            out.push(GrepMatch {
                path: path_str.clone(),
                line_number: idx + 1,
                line: (*line).to_string(),
                context_before,
                context_after,
            });
        }
    }
}

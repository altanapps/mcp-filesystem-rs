use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use globset::{GlobBuilder, GlobSetBuilder};
use ignore::{WalkBuilder, WalkState};
use serde::Serialize;

use crate::cancel::CancelToken;
use crate::error::{FsError, FsResult};
use crate::ops::dir::build_globset;
use crate::sandbox::Sandbox;

#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub pattern: String,
    pub exclude_patterns: Vec<String>,
    pub respect_gitignore: bool,
    pub include_hidden: bool,
    pub max_results: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchOutput {
    pub matches: Vec<String>,
    pub total_scanned: usize,
    pub truncated: bool,
}

/// Parallel, `.gitignore`-aware, DFA-glob file search bounded strictly inside the sandbox root.
pub fn search_files(
    sandbox: &Sandbox,
    path: &str,
    opts: &SearchOptions,
    cancel: &CancelToken,
) -> FsResult<SearchOutput> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let resolved = sandbox.resolve(path)?;
    let abs_display = resolved.abs_path.to_string_lossy().into_owned();
    // Verify the start directory actually exists via the capability handle.
    let meta = resolved
        .root
        .dir
        .symlink_metadata(resolved.cap_path())
        .map_err(|e| crate::sandbox::map_cap_io_err(e, "lstat", &abs_display))?;
    if !meta.is_dir() {
        return Err(FsError::PosixIo(format!(
            "ENOTDIR: not a directory, scandir '{}'",
            abs_display
        )));
    }

    let matcher = compile_search_matcher(&opts.pattern)?;
    let excludes = build_globset(&opts.exclude_patterns)?;

    let root_canon = resolved.root.canonical_path.clone();
    let start_abs = resolved.abs_path.clone();
    let max_results = opts.max_results.max(1);

    let results: Mutex<Vec<String>> = Mutex::new(Vec::with_capacity(max_results.min(256)));
    let match_count = AtomicUsize::new(0);
    let scanned_count = AtomicUsize::new(0);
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
        let matcher = matcher.clone();
        let excludes = excludes.clone();
        let root_canon = root_canon.clone();
        let start_abs = start_abs.clone();
        let cancel = cancel.clone();
        let results = &results;
        let match_count = &match_count;
        let scanned_count = &scanned_count;
        let truncated = &truncated;

        Box::new(move |entry_res| {
            if cancel.is_cancelled() {
                return WalkState::Quit;
            }
            if match_count.load(Ordering::Relaxed) >= max_results {
                truncated.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }

            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };

            let entry_path = entry.path();
            if entry_path == start_abs {
                return WalkState::Continue;
            }

            // Never follow symlinks or anything outside the canonical root boundary
            if entry.file_type().map(|ft| ft.is_symlink()).unwrap_or(false) {
                return WalkState::Skip;
            }
            if !entry_path.starts_with(&root_canon) {
                return WalkState::Skip;
            }

            let rel_to_start = entry_path
                .strip_prefix(&start_abs)
                .unwrap_or(entry_path);

            let file_name = entry.file_name();
            if excludes.is_match(rel_to_start) || excludes.is_match(file_name) {
                return if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    WalkState::Skip
                } else {
                    WalkState::Continue
                };
            }

            scanned_count.fetch_add(1, Ordering::Relaxed);

            if matcher.is_match(rel_to_start) {
                let prev = match_count.fetch_add(1, Ordering::Relaxed);
                if prev < max_results {
                    let mut guard = results.lock().expect("results mutex poisoned");
                    guard.push(entry_path.to_string_lossy().into_owned());
                } else {
                    truncated.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
            }

            WalkState::Continue
        })
    });

    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let mut matches = results.into_inner().expect("results mutex poisoned");
    matches.sort();
    matches.truncate(max_results);

    Ok(SearchOutput {
        matches,
        total_scanned: scanned_count.load(Ordering::Relaxed),
        truncated: truncated.load(Ordering::Relaxed),
    })
}

fn compile_search_matcher(pattern: &str) -> FsResult<globset::GlobSet> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(FsError::InvalidInput(
            "Search pattern must not be empty".to_string(),
        ));
    }

    let mut builder = GlobSetBuilder::new();
    let has_glob_meta = trimmed.contains('*') || trimmed.contains('?') || trimmed.contains('[');

    let effective_patterns: Vec<String> = if has_glob_meta {
        // Match globs directly against relative path: '*.ts' is top-level only, '**/*.ts' is any depth.
        vec![trimmed.to_string()]
    } else {
        // Bare terms match as substrings at any depth
        vec![format!("*{}*", trimmed), format!("**/*{}*", trimmed)]
    };

    for p in effective_patterns {
        let glob = GlobBuilder::new(&p)
            .case_insensitive(true)
            .literal_separator(has_glob_meta)
            .build()
            .map_err(|e| FsError::InvalidInput(format!("Invalid search pattern '{}': {}", p, e)))?;
        builder.add(glob);
    }

    builder
        .build()
        .map_err(|e| FsError::InvalidInput(format!("Failed to build glob matcher: {}", e)))
}

#[allow(dead_code)]
fn _ensure_pathbuf(_p: PathBuf) {}

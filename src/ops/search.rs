use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use globset::{GlobBuilder, GlobSetBuilder};
use ignore::{WalkBuilder, WalkState};
use serde::Serialize;

use crate::cancel::CancelToken;
use crate::error::{FsError, FsResult};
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
    pub unreadable: Vec<String>,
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
    // Verify the start directory exists AND is readable via the capability handle.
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
    let _ = resolved
        .root
        .dir
        .read_dir(resolved.cap_path())
        .map_err(|e| crate::sandbox::map_cap_io_err(e, "scandir", &abs_display))?;

    let matcher = compile_search_matcher(&opts.pattern)?;
    let (excludes_all, excludes_dirs_only) = build_exclude_matchers(&opts.exclude_patterns)?;

    let root_canon = resolved.root.canonical_path.clone();
    let start_abs = resolved.abs_path.clone();
    let max_results = opts.max_results.max(1);

    let results: Mutex<Vec<String>> = Mutex::new(Vec::with_capacity(max_results.min(256)));
    let unreadable: Mutex<Vec<String>> = Mutex::new(Vec::new());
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
        let excludes_all = excludes_all.clone();
        let excludes_dirs_only = excludes_dirs_only.clone();
        let root_canon = root_canon.clone();
        let start_abs = start_abs.clone();
        let cancel = cancel.clone();
        let results = &results;
        let unreadable = &unreadable;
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

            let entry = match entry_res {
                Ok(e) => e,
                Err(err) => {
                    if let Some(p) = extract_ignore_error_path(&err) {
                        let code = extract_ignore_error_code(&err);
                        let formatted = match code {
                            Some(c) => format!("{} ({})", p, c),
                            None => p,
                        };
                        let mut guard = unreadable.lock().expect("unreadable mutex poisoned");
                        guard.push(formatted);
                    }
                    return WalkState::Continue;
                }
            };

            let entry_path = entry.path();
            if entry_path == start_abs {
                return WalkState::Continue;
            }

            if entry.file_type().map(|ft| ft.is_symlink()).unwrap_or(false) {
                return WalkState::Skip;
            }
            if !entry_path.starts_with(&root_canon) {
                return WalkState::Skip;
            }

            let rel_to_start = entry_path.strip_prefix(&start_abs).unwrap_or(entry_path);
            let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);

            if excludes_all.is_match(rel_to_start)
                || (is_dir && excludes_dirs_only.is_match(rel_to_start))
            {
                return if is_dir {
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

    let mut unreadable_list = unreadable.into_inner().expect("unreadable mutex poisoned");
    unreadable_list.sort();
    unreadable_list.dedup();

    Ok(SearchOutput {
        matches,
        unreadable: unreadable_list,
        total_scanned: scanned_count.load(Ordering::Relaxed),
        truncated: truncated.load(Ordering::Relaxed),
    })
}

fn extract_ignore_error_path(err: &ignore::Error) -> Option<String> {
    match err {
        ignore::Error::WithPath { path, .. } => Some(path.to_string_lossy().into_owned()),
        ignore::Error::WithDepth { err, .. } => extract_ignore_error_path(err),
        ignore::Error::Partial(errs) => errs.iter().find_map(extract_ignore_error_path),
        _ => None,
    }
}

fn extract_ignore_error_code(err: &ignore::Error) -> Option<&'static str> {
    match err {
        ignore::Error::Io(io_err) => match io_err.kind() {
            std::io::ErrorKind::PermissionDenied => Some("EACCES"),
            std::io::ErrorKind::NotFound => Some("ENOENT"),
            _ => None,
        },
        ignore::Error::WithPath { err, .. } | ignore::Error::WithDepth { err, .. } => {
            extract_ignore_error_code(err)
        }
        ignore::Error::Partial(errs) => errs.iter().find_map(extract_ignore_error_code),
        _ => None,
    }
}

/// Split exclude patterns into (matches files & dirs, matches directories only — for `foo/**` patterns).
pub fn build_exclude_matchers(
    patterns: &[String],
) -> FsResult<(globset::GlobSet, globset::GlobSet)> {
    let mut all_builder = GlobSetBuilder::new();
    let mut dir_builder = GlobSetBuilder::new();
    for pat in patterns {
        let has_star = pat.contains('*');
        if !has_star {
            for p in [
                pat.clone(),
                format!("**/{}", pat),
                format!("{}/**", pat),
                format!("**/{}/**", pat),
            ] {
                if let Ok(g) = GlobBuilder::new(&p).literal_separator(true).build() {
                    all_builder.add(g);
                }
            }
        } else if let Some(dir_prefix) = pat.strip_suffix("/**") {
            let g_all = GlobBuilder::new(pat)
                .literal_separator(true)
                .build()
                .map_err(|e| FsError::InvalidInput(format!("Invalid glob '{}': {}", pat, e)))?;
            all_builder.add(g_all);
            if let Ok(g_dir) = GlobBuilder::new(dir_prefix).literal_separator(true).build() {
                dir_builder.add(g_dir);
            }
        } else {
            let g = GlobBuilder::new(pat)
                .literal_separator(true)
                .build()
                .map_err(|e| FsError::InvalidInput(format!("Invalid glob '{}': {}", pat, e)))?;
            all_builder.add(g);
        }
    }
    let all_set = all_builder
        .build()
        .map_err(|e| FsError::InvalidInput(format!("Failed to compile globset: {}", e)))?;
    let dir_set = dir_builder
        .build()
        .map_err(|e| FsError::InvalidInput(format!("Failed to compile globset: {}", e)))?;
    Ok((all_set, dir_set))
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

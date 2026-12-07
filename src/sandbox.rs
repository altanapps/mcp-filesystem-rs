use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use cap_std::ambient_authority;
use cap_std::fs::Dir;

use crate::error::{FsError, FsResult, format_posix_io};

/// A single allowed root directory backed by a kernel capability handle (`cap_std::fs::Dir`).
pub struct RootEntry {
    /// Canonical filesystem path of the root directory.
    pub canonical_path: PathBuf,
    /// Original normalized path alias (important on macOS where /tmp -> /private/tmp).
    pub display_path: PathBuf,
    /// Open capability handle; all filesystem operations execute strictly through this handle.
    pub dir: Dir,
    /// Whether writes are disallowed under this specific root.
    pub read_only: bool,
}

/// Resolved target inside a sandboxed root directory.
pub struct ResolvedPath {
    pub root: Arc<RootEntry>,
    /// Strictly relative path inside `root.dir` ("" for the root itself, never contains `..` or leading `/`).
    pub rel_path: PathBuf,
    /// Canonical absolute display path for returning to clients.
    pub abs_path: PathBuf,
}

impl ResolvedPath {
    pub fn is_root(&self) -> bool {
        self.rel_path.as_os_str().is_empty() || self.rel_path == Path::new(".")
    }

    /// Relative path suitable for passing to `cap_std::fs::Dir` methods ("." for root).
    pub fn cap_path(&self) -> &Path {
        if self.rel_path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &self.rel_path
        }
    }
}

/// Capability-based filesystem sandbox managing one or more allowed root directories.
pub struct Sandbox {
    roots: RwLock<Vec<Arc<RootEntry>>>,
    cli_root_paths: Vec<PathBuf>,
    read_only_root_paths: Vec<PathBuf>,
    confine_roots: bool,
    global_read_only: bool,
    max_read_bytes: u64,
    fsync_writes: bool,
}

#[derive(Clone, Debug)]
pub struct RootConfig {
    pub path: PathBuf,
    pub read_only: bool,
}

impl Sandbox {
    pub const DEFAULT_MAX_READ_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB

    pub fn new(
        configs: Vec<RootConfig>,
        global_read_only: bool,
        max_read_bytes: Option<u64>,
    ) -> FsResult<Self> {
        let mut entries = Vec::with_capacity(configs.len());
        let had_configs = !configs.is_empty();
        for cfg in configs {
            match open_root(&cfg.path, cfg.read_only || global_read_only) {
                Ok(entry) => entries.push(Arc::new(entry)),
                Err(err) => {
                    eprintln!("Warning: skipping '{}': {}", cfg.path.display(), err);
                }
            }
        }
        if had_configs && entries.is_empty() {
            return Err(FsError::InvalidInput(
                "None of the specified directories are accessible".to_string(),
            ));
        }

        entries.sort_by(|a, b| {
            b.canonical_path
                .components()
                .count()
                .cmp(&a.canonical_path.components().count())
        });

        let cli_root_paths: Vec<PathBuf> =
            entries.iter().map(|r| r.canonical_path.clone()).collect();
        let read_only_root_paths: Vec<PathBuf> = entries
            .iter()
            .filter(|r| r.read_only)
            .map(|r| r.canonical_path.clone())
            .collect();

        Ok(Self {
            roots: RwLock::new(entries),
            cli_root_paths,
            read_only_root_paths,
            confine_roots: false,
            global_read_only,
            max_read_bytes: max_read_bytes.unwrap_or(Self::DEFAULT_MAX_READ_BYTES),
            fsync_writes: false,
        })
    }

    pub fn with_fsync_writes(mut self, enabled: bool) -> Self {
        self.fsync_writes = enabled;
        self
    }

    pub fn with_confine_roots(mut self, enabled: bool) -> Self {
        self.confine_roots = enabled;
        self
    }

    pub fn fsync_writes(&self) -> bool {
        self.fsync_writes
    }

    pub fn max_read_bytes(&self) -> u64 {
        self.max_read_bytes
    }

    pub fn is_global_read_only(&self) -> bool {
        self.global_read_only
    }

    pub fn has_allowed_directories(&self) -> bool {
        let guard = self.roots.read().expect("roots rwlock poisoned");
        !guard.is_empty()
    }

    /// Replace allowed roots dynamically (e.g., from MCP `roots/list` responses).
    pub fn update_roots_from_uris(
        &self,
        uris: &[String],
        allow_empty_replace: bool,
    ) -> FsResult<Vec<PathBuf>> {
        let mut new_entries = Vec::new();
        for uri in uris {
            if uri.contains('\u{FFFD}') {
                continue;
            }
            let Some(path) = parse_file_uri(uri) else {
                continue;
            };
            if path.to_string_lossy().contains('\u{FFFD}') {
                continue;
            }
            let Ok(mut entry) = open_root(&path, self.global_read_only) else {
                continue;
            };
            if self.confine_roots
                && !self
                    .cli_root_paths
                    .iter()
                    .any(|cli_root| path_is_within(&entry.canonical_path, cli_root))
            {
                continue;
            }
            if !entry.read_only
                && self
                    .read_only_root_paths
                    .iter()
                    .any(|ro| path_is_within(&entry.canonical_path, ro))
            {
                entry.read_only = true;
            }
            new_entries.push(Arc::new(entry));
        }

        if new_entries.is_empty() && !allow_empty_replace {
            return Ok(self.allowed_directories());
        }

        new_entries.sort_by(|a, b| {
            b.canonical_path
                .components()
                .count()
                .cmp(&a.canonical_path.components().count())
        });
        let paths: Vec<PathBuf> = new_entries
            .iter()
            .map(|r| r.canonical_path.clone())
            .collect();
        let mut guard = self.roots.write().expect("roots rwlock poisoned");
        *guard = new_entries;
        Ok(paths)
    }

    pub fn allowed_directories(&self) -> Vec<PathBuf> {
        let guard = self.roots.read().expect("roots rwlock poisoned");
        let mut out = Vec::new();
        for r in guard.iter() {
            if r.display_path != r.canonical_path && !out.contains(&r.display_path) {
                out.push(r.display_path.clone());
            }
            if !out.contains(&r.canonical_path) {
                out.push(r.canonical_path.clone());
            }
        }
        out
    }

    pub fn roots_snapshot(&self) -> Vec<Arc<RootEntry>> {
        let guard = self.roots.read().expect("roots rwlock poisoned");
        guard.clone()
    }

    /// Resolve a path for reading/stat/listing.
    /// Supports valid in-sandbox symlinks (including absolute symlinks targeting inside an allowed dir),
    /// rejects symlinks escaping allowed directories with `Access denied - path outside allowed directories`,
    /// and reports dangling symlinks as `Broken symlink: <path>`.
    pub fn resolve(&self, raw: &str) -> FsResult<ResolvedPath> {
        self.resolve_internal(raw, false, false)
    }

    /// Resolve a path for writing/appending/creating a file whose parent directory must exist.
    /// Rejects dangling symlinks at the target or any ancestor, rejects missing parent directories
    /// with `Parent directory does not exist: <parent>`, and enforces read-only roots.
    pub fn resolve_writable(&self, raw: &str) -> FsResult<ResolvedPath> {
        self.resolve_writable_opts(raw, true)
    }

    /// Resolve a path for `create_directory` (where intermediate parents may not yet exist).
    pub fn resolve_writable_create_dir(&self, raw: &str) -> FsResult<ResolvedPath> {
        self.resolve_writable_opts(raw, false)
    }

    fn resolve_writable_opts(&self, raw: &str, require_parent: bool) -> FsResult<ResolvedPath> {
        if self.global_read_only {
            return Err(FsError::ReadOnly(
                "Server is running in read-only mode".to_string(),
            ));
        }
        let resolved = self.resolve_internal(raw, true, require_parent)?;
        if resolved.root.read_only {
            return Err(FsError::ReadOnly(format!(
                "Directory '{}' is configured as read-only",
                resolved.root.canonical_path.display()
            )));
        }
        Ok(resolved)
    }

    fn resolve_internal(
        &self,
        raw: &str,
        for_write: bool,
        require_parent: bool,
    ) -> FsResult<ResolvedPath> {
        if raw.contains('\0') {
            return Err(FsError::AccessDenied(format!(
                "Access denied - path outside allowed directories: {}",
                raw
            )));
        }

        if raw.contains('\u{FFFD}') {
            return Err(FsError::AccessDenied(format!(
                "Access denied - path {} cannot be used: it is not valid UTF-8 text",
                raw
            )));
        }

        // Reject Windows drive-letter paths on POSIX (e.g. C:\Users\...)
        #[cfg(unix)]
        if is_windows_drive_path(raw) {
            return Err(FsError::AccessDenied(format!(
                "Access denied - Windows-style path received on a POSIX host: {}",
                raw
            )));
        }

        let expanded = expand_tilde(raw);
        let roots = self.roots.read().expect("roots rwlock poisoned");
        if roots.is_empty() {
            let cwd = std::env::current_dir()?;
            let cand = if expanded.is_absolute() {
                lexical_normalize(&expanded)
            } else {
                lexical_normalize(&cwd.join(&expanded))
            };
            return Err(FsError::AccessDenied(format!(
                "Access denied - no allowed directories: the client exposes no valid roots ({})",
                cand.display()
            )));
        }

        // Preserve trailing slash requirement (POSIX: `file/` must fail with ENOTDIR!)
        let trailing_slash = raw.len() > 1 && raw.ends_with('/');

        // Resolve relative paths cleanly: try each allowed root in order so multi-root
        // setups fall through to a later root if an earlier root would escape or not match.
        let raw_abs = if expanded.is_absolute() {
            expanded.clone()
        } else {
            let mut chosen: Option<PathBuf> = None;
            for root in roots.iter() {
                let joined = root.canonical_path.join(&expanded);
                let norm = lexical_normalize(&joined);
                if match_roots(&roots, &norm).is_some() {
                    if std::fs::symlink_metadata(&norm).is_ok() {
                        chosen = Some(joined);
                        break;
                    }
                    if chosen.is_none() {
                        chosen = Some(joined);
                    }
                }
            }
            chosen.unwrap_or_else(|| roots[0].canonical_path.join(&expanded))
        };
        let lexical_candidate = lexical_normalize(&raw_abs);

        // Quick lexical check for paths starting completely outside allowed roots with no `..`
        let has_parent_dir = raw_abs
            .components()
            .any(|c| matches!(c, Component::ParentDir));

        let Some((start_root, mut remaining)) =
            find_walk_start(&roots, &raw_abs, &lexical_candidate, has_parent_dir)
        else {
            if let Ok(canon) = std::fs::canonicalize(&lexical_candidate)
                && let Some((root, rel)) = match_roots(&roots, &canon)
            {
                return build_resolved(root, &rel);
            }
            return Err(FsError::AccessDenied(access_denied_msg(
                &lexical_candidate,
                &roots,
            )));
        };

        if trailing_slash {
            remaining.push_back(WalkStep::RequireDir);
        }

        // Verify the matched allowed root still exists on disk
        if let Err(e) = std::fs::symlink_metadata(&start_root.canonical_path) {
            if e.kind() == std::io::ErrorKind::NotFound && for_write && require_parent {
                let missing_parent = lexical_candidate
                    .parent()
                    .unwrap_or(&lexical_candidate)
                    .to_string_lossy()
                    .into_owned();
                return Err(FsError::ParentNotFound(missing_parent));
            }
            return Err(format_posix_io(
                &e,
                "lstat",
                &start_root.canonical_path.to_string_lossy(),
            ));
        }

        // True POSIX component-by-component walker:
        // - Does NOT prematurely collapse `..` inside symlink targets!
        // - Tracks `active_symlink` so dangling targets report the original symlink path.
        // - Stops without leaking outside ENOENT/ENOTDIR/EACCES/ELOOP whenever a path ends outside allowed roots.
        let mut cur_path = start_root.canonical_path.clone();
        let mut symlink_hops = 0usize;
        let mut active_symlink: Option<PathBuf> = None;
        let mut ever_left_roots = false;

        while let Some(step) = remaining.pop_front() {
            match step {
                WalkStep::RequireDir => match std::fs::symlink_metadata(&cur_path) {
                    Ok(m) if !m.is_dir() => {
                        if match_roots(&roots, &cur_path).is_none() {
                            return Err(FsError::AccessDenied(access_denied_msg(
                                &lexical_candidate,
                                &roots,
                            )));
                        }
                        return Err(FsError::PosixIo(format!(
                            "ENOTDIR: not a directory, lstat '{}'",
                            cur_path.display()
                        )));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        if match_roots(&roots, &cur_path).is_none() {
                            return Err(FsError::AccessDenied(access_denied_msg(
                                &lexical_candidate,
                                &roots,
                            )));
                        }
                        return Err(format_posix_io(&e, "lstat", &cur_path.to_string_lossy()));
                    }
                },
                WalkStep::Parent => {
                    // Check `cur_path` is a directory before stepping to parent (`file/..` -> ENOTDIR)
                    match std::fs::symlink_metadata(&cur_path) {
                        Ok(m) if !m.is_dir() => {
                            let projected = project_remaining(&cur_path, &remaining, true);
                            if match_roots(&roots, &cur_path).is_none()
                                && match_roots(&roots, &projected).is_none()
                            {
                                return Err(FsError::AccessDenied(access_denied_msg(
                                    &lexical_candidate,
                                    &roots,
                                )));
                            }
                            return Err(FsError::PosixIo(format!(
                                "ENOTDIR: not a directory, lstat '{}'",
                                cur_path.display()
                            )));
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            let projected = project_remaining(&cur_path, &remaining, true);
                            if match_roots(&roots, &projected).is_none() {
                                return Err(FsError::AccessDenied(access_denied_msg(
                                    &lexical_candidate,
                                    &roots,
                                )));
                            }
                        }
                        Err(e) => {
                            if match_roots(&roots, &cur_path).is_none() {
                                return Err(FsError::AccessDenied(access_denied_msg(
                                    &lexical_candidate,
                                    &roots,
                                )));
                            }
                            return Err(format_posix_io(&e, "lstat", &cur_path.to_string_lossy()));
                        }
                    }
                    cur_path.pop();
                    if match_roots(&roots, &cur_path).is_none() {
                        ever_left_roots = true;
                    }
                }
                WalkStep::Normal(seg) => {
                    // If `cur_path` is an existing non-directory, descending into `seg` is ENOTDIR
                    if let Ok(cm) = std::fs::symlink_metadata(&cur_path)
                        && !cm.is_dir()
                    {
                        let projected = project_remaining(&cur_path.join(&seg), &remaining, false);
                        if match_roots(&roots, &cur_path).is_none()
                            && match_roots(&roots, &projected).is_none()
                        {
                            return Err(FsError::AccessDenied(access_denied_msg(
                                &lexical_candidate,
                                &roots,
                            )));
                        }
                        return Err(FsError::PosixIo(format!(
                            "ENOTDIR: not a directory, lstat '{}'",
                            cur_path.join(&seg).display()
                        )));
                    }

                    let mut next_path = cur_path.join(&seg);
                    let meta_res = std::fs::symlink_metadata(&next_path);

                    // Unicode space separator folding (#1970): if `seg` is missing inside an
                    // existing allowed directory and contains space characters, match folded names.
                    let meta_res = match meta_res {
                        Err(ref e)
                            if e.kind() == std::io::ErrorKind::NotFound
                                && active_symlink.is_none()
                                && match_roots(&roots, &cur_path).is_some() =>
                        {
                            if let Some(seg_str) = seg.to_str() {
                                if contains_foldable_space(seg_str) {
                                    match resolve_unicode_space_entry(&cur_path, seg_str)? {
                                        Some(matched_name) => {
                                            next_path = cur_path.join(matched_name);
                                            std::fs::symlink_metadata(&next_path)
                                        }
                                        None => meta_res,
                                    }
                                } else {
                                    meta_res
                                }
                            } else {
                                meta_res
                            }
                        }
                        other => other,
                    };

                    match meta_res {
                        Ok(meta) => {
                            if meta.file_type().is_symlink() {
                                symlink_hops += 1;
                                if symlink_hops > 40 {
                                    if ever_left_roots || match_roots(&roots, &next_path).is_none()
                                    {
                                        return Err(FsError::AccessDenied(access_denied_msg(
                                            &lexical_candidate,
                                            &roots,
                                        )));
                                    }
                                    return Err(FsError::PosixIo(format!(
                                        "ELOOP: too many symbolic links encountered, lstat '{}'",
                                        next_path.display()
                                    )));
                                }

                                // If we are already outside allowed roots and hit an outside symlink
                                // whose remaining path won't climb back in, deny without probing further
                                let link_target = match std::fs::read_link(&next_path) {
                                    Ok(t) => t,
                                    Err(e) => {
                                        if match_roots(&roots, &next_path).is_none() {
                                            return Err(FsError::AccessDenied(access_denied_msg(
                                                &lexical_candidate,
                                                &roots,
                                            )));
                                        }
                                        return Err(format_posix_io(
                                            &e,
                                            "readlink",
                                            &next_path.to_string_lossy(),
                                        ));
                                    }
                                };

                                if link_target.to_string_lossy().contains('\u{FFFD}') {
                                    return Err(FsError::AccessDenied(format!(
                                        "Access denied - path {} cannot be used: it is not valid UTF-8 text",
                                        next_path.display()
                                    )));
                                }

                                if active_symlink.is_none() {
                                    active_symlink = Some(next_path.clone());
                                }

                                let link_trailing_slash = {
                                    let s = link_target.to_string_lossy();
                                    s.len() > 1 && s.ends_with('/')
                                };

                                // If an absolute link target starts inside an allowed root, jump directly
                                // to that root instead of walking `/`, `/private`, etc. (keeps `ever_left_roots` accurate!)
                                let target_norm_preview = if link_target.is_absolute() {
                                    lexical_normalize(&link_target)
                                } else {
                                    lexical_normalize(&cur_path.join(&link_target))
                                };
                                if match_roots(&roots, &target_norm_preview).is_none() {
                                    ever_left_roots = true;
                                }

                                let mut target_steps: Vec<WalkStep>;
                                if link_target.is_absolute() {
                                    if let Some((t_root, t_rel)) = match_roots(&roots, &link_target)
                                    {
                                        cur_path = t_root.canonical_path.clone();
                                        target_steps = t_rel
                                            .components()
                                            .filter_map(|c| match c {
                                                Component::Normal(s) => {
                                                    Some(WalkStep::Normal(s.to_os_string()))
                                                }
                                                Component::ParentDir => Some(WalkStep::Parent),
                                                _ => None,
                                            })
                                            .collect();
                                    } else {
                                        cur_path = PathBuf::from("/");
                                        target_steps = link_target
                                            .components()
                                            .filter_map(|c| match c {
                                                Component::Normal(s) => {
                                                    Some(WalkStep::Normal(s.to_os_string()))
                                                }
                                                Component::ParentDir => Some(WalkStep::Parent),
                                                _ => None,
                                            })
                                            .collect();
                                    }
                                } else {
                                    target_steps = link_target
                                        .components()
                                        .filter_map(|c| match c {
                                            Component::Normal(s) => {
                                                Some(WalkStep::Normal(s.to_os_string()))
                                            }
                                            Component::ParentDir => Some(WalkStep::Parent),
                                            _ => None,
                                        })
                                        .collect();
                                }
                                if link_trailing_slash {
                                    target_steps.push(WalkStep::RequireDir);
                                }

                                for s in target_steps.into_iter().rev() {
                                    remaining.push_front(s);
                                }

                                // Fast escape check for absolute targets with no `..` remaining
                                if link_target.is_absolute() {
                                    let proj = project_remaining(&cur_path, &remaining, false);
                                    if !remaining.iter().any(|s| matches!(s, WalkStep::Parent))
                                        && match_roots(&roots, &proj).is_none()
                                    {
                                        return Err(FsError::AccessDenied(access_denied_msg(
                                            &lexical_candidate,
                                            &roots,
                                        )));
                                    }
                                }
                            } else {
                                cur_path = next_path;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            // If this missing path is outside allowed roots (and doesn't climb back in),
                            // NEVER leak ENOENT or Broken symlink — always return Access denied!
                            let projected = project_remaining(&next_path, &remaining, false);
                            if match_roots(&roots, &projected).is_none() {
                                return Err(FsError::AccessDenied(access_denied_msg(
                                    &lexical_candidate,
                                    &roots,
                                )));
                            }

                            // If we got here by dereferencing a symlink whose target doesn't exist
                            // inside allowed roots, report Broken symlink!
                            if let Some(ref sym) = active_symlink {
                                // Only if no `..` remains that could resolve away from this missing segment
                                if !remaining.iter().any(|s| matches!(s, WalkStep::Parent)) {
                                    return Err(FsError::BrokenSymlink(
                                        sym.to_string_lossy().into_owned(),
                                    ));
                                }
                            }

                            let rest_has_parent =
                                remaining.iter().any(|s| matches!(s, WalkStep::Parent));
                            if rest_has_parent {
                                cur_path = next_path;
                                continue;
                            }

                            let remaining_normals: Vec<&std::ffi::OsStr> = remaining
                                .iter()
                                .filter_map(|s| match s {
                                    WalkStep::Normal(o) => Some(o.as_os_str()),
                                    _ => None,
                                })
                                .collect();

                            if for_write && require_parent && !remaining_normals.is_empty() {
                                let mut missing_parent = next_path.clone();
                                for extra in &remaining_normals[..remaining_normals.len() - 1] {
                                    missing_parent.push(extra);
                                }
                                return Err(FsError::ParentNotFound(
                                    missing_parent.to_string_lossy().into_owned(),
                                ));
                            }

                            cur_path = next_path;
                            for extra in remaining_normals {
                                cur_path.push(extra);
                            }
                            break;
                        }
                        Err(e) => {
                            if match_roots(&roots, &next_path).is_none() {
                                return Err(FsError::AccessDenied(access_denied_msg(
                                    &lexical_candidate,
                                    &roots,
                                )));
                            }
                            return Err(format_posix_io(&e, "lstat", &next_path.to_string_lossy()));
                        }
                    }
                }
            }
        }

        let Some((final_root, final_rel)) = match_roots(&roots, &cur_path) else {
            return Err(FsError::AccessDenied(access_denied_msg(
                &lexical_candidate,
                &roots,
            )));
        };
        build_resolved(final_root, &final_rel)
    }
}

enum WalkStep {
    Normal(std::ffi::OsString),
    Parent,
    RequireDir,
}

fn project_remaining(
    base: &Path,
    remaining: &std::collections::VecDeque<WalkStep>,
    pop_one: bool,
) -> PathBuf {
    let mut p = base.to_path_buf();
    if pop_one {
        p.pop();
    }
    for step in remaining {
        match step {
            WalkStep::Normal(s) => p.push(s),
            WalkStep::Parent => {
                p.push("..");
            }
            WalkStep::RequireDir => {}
        }
    }
    lexical_normalize(&p)
}

fn contains_foldable_space(s: &str) -> bool {
    s.chars().any(is_unicode_space_separator)
}

fn is_unicode_space_separator(c: char) -> bool {
    matches!(
        c,
        ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

fn fold_unicode_spaces(s: &str) -> String {
    s.chars()
        .map(|c| {
            if is_unicode_space_separator(c) {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn resolve_unicode_space_entry(dir: &Path, wanted: &str) -> FsResult<Option<std::ffi::OsString>> {
    let wanted_folded = fold_unicode_spaces(wanted);
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Ok(None);
    };
    let mut matches = Vec::new();
    for entry in rd.flatten() {
        let os_name = entry.file_name();
        if let Some(name_str) = os_name.to_str()
            && fold_unicode_spaces(name_str) == wanted_folded
        {
            matches.push(os_name);
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.remove(0))),
        _ => Err(FsError::InvalidInput(format!(
            "Ambiguous Unicode path component: {}",
            wanted
        ))),
    }
}

fn find_walk_start(
    roots: &[Arc<RootEntry>],
    raw_abs: &Path,
    lexical_candidate: &Path,
    has_parent_dir: bool,
) -> Option<(Arc<RootEntry>, std::collections::VecDeque<WalkStep>)> {
    // Prefer matching the raw prefix before any `..` so symlinks before `..` are resolved first!
    if let Some((root, raw_rel)) = match_roots(roots, raw_abs) {
        let steps = raw_rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(WalkStep::Normal(s.to_os_string())),
                Component::ParentDir => Some(WalkStep::Parent),
                _ => None,
            })
            .collect();
        return Some((root, steps));
    }
    if !has_parent_dir {
        return None;
    }
    let (root, rel) = match_roots(roots, lexical_candidate)?;
    let steps = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(WalkStep::Normal(s.to_os_string())),
            _ => None,
        })
        .collect();
    Some((root, steps))
}

fn access_denied_msg(path: &Path, roots: &[Arc<RootEntry>]) -> String {
    let allowed: Vec<String> = roots
        .iter()
        .map(|r| r.canonical_path.to_string_lossy().into_owned())
        .collect();
    format!(
        "Access denied - path outside allowed directories: {} not in {}",
        path.display(),
        allowed.join(", ")
    )
}

fn is_windows_drive_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn match_roots(roots: &[Arc<RootEntry>], candidate: &Path) -> Option<(Arc<RootEntry>, PathBuf)> {
    for root in roots.iter() {
        if let Some(rel) = strip_prefix_platform(candidate, &root.canonical_path) {
            return Some((Arc::clone(root), rel));
        }
        if root.display_path != root.canonical_path
            && let Some(rel) = strip_prefix_platform(candidate, &root.display_path)
            && let Ok(live_canon) = std::fs::canonicalize(&root.display_path)
            && live_canon == root.canonical_path
        {
            return Some((Arc::clone(root), rel));
        }
    }
    None
}

fn path_is_within(child: &Path, parent: &Path) -> bool {
    strip_prefix_platform(child, parent).is_some()
}

/// Strip `base` prefix from `path`, matching path components case-insensitively on macOS/Windows
/// (fixes #470 respelled allowed directory names on case-insensitive APFS/NTFS).
fn strip_prefix_platform(path: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(base) {
        return Some(rel.to_path_buf());
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let base_comps: Vec<Component<'_>> = base.components().collect();
        let path_comps: Vec<Component<'_>> = path.components().collect();
        if path_comps.len() < base_comps.len() {
            return None;
        }
        for (bc, pc) in base_comps.iter().zip(path_comps.iter()) {
            let eq = match (bc, pc) {
                (Component::Normal(a), Component::Normal(b)) => {
                    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
                }
                (a, b) => a == b,
            };
            if !eq {
                return None;
            }
        }
        let mut rel = PathBuf::new();
        for pc in &path_comps[base_comps.len()..] {
            rel.push(pc.as_os_str());
        }
        Some(rel)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

fn build_resolved(root: Arc<RootEntry>, rel: &Path) -> FsResult<ResolvedPath> {
    let mut clean_rel = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => clean_rel.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(FsError::AccessDenied(
                    "Access denied - path escapes root directory".to_string(),
                ));
            }
        }
    }

    let abs_path = if clean_rel.as_os_str().is_empty() {
        root.canonical_path.clone()
    } else {
        root.canonical_path.join(&clean_rel)
    };

    Ok(ResolvedPath {
        root,
        rel_path: clean_rel,
        abs_path,
    })
}

fn open_root(raw_path: &Path, read_only: bool) -> FsResult<RootEntry> {
    let expanded = expand_tilde(&raw_path.to_string_lossy());
    let display_path = if expanded.is_absolute() {
        lexical_normalize(&expanded)
    } else {
        lexical_normalize(&std::env::current_dir()?.join(&expanded))
    };

    let canonical_path = std::fs::canonicalize(&display_path).map_err(|e| {
        FsError::InvalidInput(format!(
            "Allowed directory '{}' is invalid or inaccessible: {}",
            raw_path.display(),
            e
        ))
    })?;

    if canonical_path.to_string_lossy().contains('\u{FFFD}')
        || display_path.to_string_lossy().contains('\u{FFFD}')
    {
        return Err(FsError::AccessDenied(format!(
            "Access denied - path {} cannot be used: it is not valid UTF-8 text",
            raw_path.display()
        )));
    }

    if !canonical_path.is_dir() {
        return Err(FsError::InvalidInput(format!(
            "Allowed path '{}' is not a directory",
            canonical_path.display()
        )));
    }

    let dir = Dir::open_ambient_dir(&canonical_path, ambient_authority())?;
    Ok(RootEntry {
        canonical_path,
        display_path,
        dir,
        read_only,
    })
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if input == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = input.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(input)
}

pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            other => stack.push(other),
        }
    }
    stack.iter().collect()
}

pub fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let raw_path = if let Some(after_local) = rest.strip_prefix("localhost/") {
        format!("/{}", percent_decode(after_local))
    } else if rest.starts_with('/') || (cfg!(windows) && is_windows_drive_path(rest)) {
        percent_decode(rest)
    } else {
        return None;
    };

    // RFC 8089 Windows drive URIs have a leading slash before the drive letter:
    // `file:///C:/Users/...` -> `C:/Users/...`
    let normalized = strip_leading_slash_before_drive(&raw_path);
    Some(PathBuf::from(normalized))
}

fn strip_leading_slash_before_drive(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        &s[1..]
    } else {
        s
    }
}

/// Percent-encode a local path into an RFC 8089 `file://` URL (matching Node's `pathToFileURL`).
pub fn path_to_file_url(path: &Path) -> String {
    let raw_os = path.to_string_lossy();
    // Strip Windows verbatim prefix `\\?\` if present and normalize backslashes to `/`
    let cleaned = raw_os.strip_prefix(r"\\?\").unwrap_or(&raw_os);
    let forward = cleaned.replace('\\', "/");
    let mut out = String::with_capacity(forward.len() + 16);
    if forward.starts_with('/') {
        out.push_str("file://");
    } else {
        out.push_str("file:///");
    }
    for &b in forward.as_bytes() {
        let safe = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'-'
                    | b'_'
                    | b'.'
                    | b'~'
                    | b':'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b'@'
            );
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Map `cap_std` I/O errors into POSIX/upstream-compatible `FsError` variants.
pub fn map_cap_io_err(err: std::io::Error, op: &str, path_hint: &str) -> FsError {
    let msg = err.to_string();
    if msg.contains("escape") || msg.contains("outside") || msg.contains("symlink") {
        return FsError::AccessDenied(format!(
            "Access denied - path outside allowed directories: {}",
            path_hint
        ));
    }
    format_posix_io(&err, op, path_hint)
}

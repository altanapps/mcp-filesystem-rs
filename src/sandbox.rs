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
            let Some(path) = parse_file_uri(uri) else {
                continue;
            };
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
        guard.iter().map(|r| r.canonical_path.clone()).collect()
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

        // Reject Windows drive-letter paths on POSIX (e.g. C:\Users\...)
        #[cfg(unix)]
        if is_windows_drive_path(raw) {
            return Err(FsError::AccessDenied(
                "Access denied - Windows-style path rejected on POSIX".to_string(),
            ));
        }

        let expanded = expand_tilde(raw);
        let roots = self.roots.read().expect("roots rwlock poisoned");
        if roots.is_empty() {
            return Err(FsError::AccessDenied(
                "Access denied - no allowed directories configured".to_string(),
            ));
        }

        // Build raw absolute path WITHOUT collapsing `..` yet so POSIX `symlink/..` works accurately!
        let raw_abs = if expanded.is_absolute() {
            expanded.clone()
        } else if roots.len() == 1 {
            roots[0].canonical_path.join(&expanded)
        } else {
            let cwd = std::env::current_dir()?;
            cwd.join(&expanded)
        };
        let lexical_candidate = lexical_normalize(&raw_abs);

        // Quick check: if there are no `..` components, verify lexical containment against allowed roots
        let has_parent_dir = raw_abs
            .components()
            .any(|c| matches!(c, Component::ParentDir));

        let Some((start_root, walk_tail)) = find_walk_start(&roots, &raw_abs, &lexical_candidate, has_parent_dir) else {
            // If path exists and canonicalizes inside an allowed root (e.g. symlinked ancestor outside)
            if let Ok(canon) = std::fs::canonicalize(&lexical_candidate) {
                if let Some((root, rel)) = match_roots(&roots, &canon) {
                    return build_resolved(root, &rel);
                }
            }
            return Err(FsError::AccessDenied(access_denied_msg(
                &lexical_candidate,
                &roots,
            )));
        };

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

        // Walk components TOP-DOWN preserving `..` order so:
        // 1) Any symlink leaving allowed roots stops IMMEDIATELY without probing outside disk
        // 2) `symlink_to_subdir/../file` resolves `symlink_to_subdir` first, then applies `..`
        // 3) `regular_file/../other` returns ENOTDIR (not lexically folded to `other`!)
        let mut cur_path = start_root.canonical_path.clone();
        let mut remaining: std::collections::VecDeque<WalkStep> = walk_tail;
        let mut symlink_hops = 0usize;

        while let Some(step) = remaining.pop_front() {
            match step {
                WalkStep::Parent => {
                    // In POSIX, `file/..` requires `cur_path` to be an existing directory!
                    match std::fs::symlink_metadata(&cur_path) {
                        Ok(m) if !m.is_dir() => {
                            return Err(FsError::PosixIo(format!(
                                "ENOTDIR: not a directory, lstat '{}'",
                                cur_path.display()
                            )));
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(format_posix_io(&e, "lstat", &cur_path.to_string_lossy()));
                        }
                    }
                    cur_path.pop();
                    if match_roots(&roots, &cur_path).is_none() {
                        return Err(FsError::AccessDenied(access_denied_msg(
                            &lexical_candidate,
                            &roots,
                        )));
                    }
                }
                WalkStep::Normal(seg) => {
                    // Verify current path is not a regular file when descending into a child
                    if let Ok(cm) = std::fs::symlink_metadata(&cur_path) {
                        if !cm.is_dir() {
                            return Err(FsError::PosixIo(format!(
                                "ENOTDIR: not a directory, lstat '{}'",
                                cur_path.join(&seg).display()
                            )));
                        }
                    }

                    let next_path = cur_path.join(&seg);
                    match std::fs::symlink_metadata(&next_path) {
                        Ok(meta) => {
                            if meta.file_type().is_symlink() {
                                symlink_hops += 1;
                                if symlink_hops > 40 {
                                    return Err(FsError::PosixIo(format!(
                                        "ELOOP: too many symbolic links encountered, lstat '{}'",
                                        next_path.display()
                                    )));
                                }
                                let link_target = std::fs::read_link(&next_path).map_err(|e| {
                                    format_posix_io(&e, "readlink", &next_path.to_string_lossy())
                                })?;
                                let target_raw = if link_target.is_absolute() {
                                    link_target
                                } else {
                                    cur_path.join(&link_target)
                                };
                                let target_norm = lexical_normalize(&target_raw);

                                // STOP immediately if symlink target leaves allowed directories!
                                let Some((target_root, target_rel)) =
                                    match_roots(&roots, &target_norm)
                                else {
                                    return Err(FsError::AccessDenied(access_denied_msg(
                                        &lexical_candidate,
                                        &roots,
                                    )));
                                };

                                // If symlink target inside allowed dirs doesn't exist -> Broken symlink
                                if let Err(e) = std::fs::symlink_metadata(&target_norm) {
                                    if e.kind() == std::io::ErrorKind::NotFound {
                                        return Err(FsError::BrokenSymlink(
                                            next_path.to_string_lossy().into_owned(),
                                        ));
                                    }
                                    return Err(format_posix_io(
                                        &e,
                                        "lstat",
                                        &next_path.to_string_lossy(),
                                    ));
                                }

                                let target_steps: Vec<WalkStep> = target_rel
                                    .components()
                                    .filter_map(|c| match c {
                                        Component::Normal(s) => {
                                            Some(WalkStep::Normal(s.to_os_string()))
                                        }
                                        Component::ParentDir => Some(WalkStep::Parent),
                                        _ => None,
                                    })
                                    .collect();
                                for s in target_steps.into_iter().rev() {
                                    remaining.push_front(s);
                                }
                                cur_path = target_root.canonical_path.clone();
                            } else {
                                cur_path = next_path;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            // If remaining has `..` after a non-existent segment, we still check boundaries
                            let rest_has_parent =
                                remaining.iter().any(|s| matches!(s, WalkStep::Parent));
                            if rest_has_parent {
                                // Continue lexical resolution for missing tail
                                cur_path = next_path;
                                continue;
                            }
                            if for_write && require_parent && !remaining.is_empty() {
                                let mut missing_parent = next_path.clone();
                                for extra in remaining.iter().take(remaining.len() - 1) {
                                    if let WalkStep::Normal(s) = extra {
                                        missing_parent.push(s);
                                    }
                                }
                                return Err(FsError::ParentNotFound(
                                    missing_parent.to_string_lossy().into_owned(),
                                ));
                            }
                            cur_path = next_path;
                            while let Some(rest_step) = remaining.pop_front() {
                                if let WalkStep::Normal(s) = rest_step {
                                    cur_path.push(s);
                                }
                            }
                            break;
                        }
                        Err(e) => {
                            return Err(format_posix_io(
                                &e,
                                "lstat",
                                &next_path.to_string_lossy(),
                            ));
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

#[cfg(unix)]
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
        if root.display_path != root.canonical_path {
            if let Some(rel) = strip_prefix_platform(candidate, &root.display_path) {
                return Some((Arc::clone(root), rel));
            }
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
    } else if let Some(rest) = input.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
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
    // Reject remote hosts (anything other than empty authority `file:///...` or `file://localhost/...`)
    let path_str = if rest.starts_with('/') {
        rest
    } else if let Some(after_local) = rest.strip_prefix("localhost/") {
        // Restore leading slash
        return Some(PathBuf::from(format!("/{}", percent_decode(after_local))));
    } else {
        return None;
    };
    let decoded = percent_decode(path_str);
    Some(PathBuf::from(decoded))
}

/// Percent-encode a local path into a `file://` URL (matching Node's `pathToFileURL`).
pub fn path_to_file_url(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 16);
    out.push_str("file://");
    for &b in raw.as_bytes() {
        let safe = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b'@');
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
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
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

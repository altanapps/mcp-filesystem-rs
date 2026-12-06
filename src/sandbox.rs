use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use cap_std::ambient_authority;
use cap_std::fs::Dir;

use crate::error::{FsError, FsResult};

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
    /// Strictly relative path inside `root.dir` ("." for the root itself, never contains `..` or leading `/`).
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
    /// Original CLI-configured roots kept for `--confine-roots` enforcement.
    cli_root_paths: Vec<PathBuf>,
    /// Read-only CLI directories preserved across dynamic root refreshes.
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
        for cfg in configs {
            entries.push(Arc::new(open_root(&cfg.path, cfg.read_only || global_read_only)?));
        }
        // Sort longest canonical path first so nested roots match the most specific root.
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

    pub fn has_allowed_directories(&self) -> bool {
        let guard = self.roots.read().expect("roots rwlock poisoned");
        !guard.is_empty()
    }

    pub fn max_read_bytes(&self) -> u64 {
        self.max_read_bytes
    }

    pub fn is_global_read_only(&self) -> bool {
        self.global_read_only
    }

    /// Replace allowed roots dynamically (e.g., from MCP `roots/list` responses).
    /// When `confine_roots` is enabled, any client root outside the initial CLI directories is ignored.
    /// When `allow_empty_replace` is true (client roots already in force), an empty result revokes access.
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
                    .any(|cli_root| entry.canonical_path.starts_with(cli_root))
            {
                continue;
            }
            if !entry.read_only
                && self
                    .read_only_root_paths
                    .iter()
                    .any(|ro| entry.canonical_path.starts_with(ro))
            {
                entry.read_only = true;
            }
            new_entries.push(Arc::new(entry));
        }

        if new_entries.is_empty() && !allow_empty_replace {
            // Keep existing CLI roots when initial client roots list has no valid entries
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

    /// Return all currently allowed root directory paths.
    pub fn allowed_directories(&self) -> Vec<PathBuf> {
        let guard = self.roots.read().expect("roots rwlock poisoned");
        guard.iter().map(|r| r.canonical_path.clone()).collect()
    }

    /// Return snapshot of active roots.
    pub fn roots_snapshot(&self) -> Vec<Arc<RootEntry>> {
        let guard = self.roots.read().expect("roots rwlock poisoned");
        guard.clone()
    }

    /// Resolve a user-supplied path into a capability handle + strictly relative path.
    pub fn resolve(&self, raw: &str) -> FsResult<ResolvedPath> {
        if raw.contains('\0') {
            return Err(FsError::AccessDenied(
                "Path contains null byte".to_string(),
            ));
        }

        let expanded = expand_tilde(raw.trim());
        let roots = self.roots.read().expect("roots rwlock poisoned");
        if roots.is_empty() {
            return Err(FsError::AccessDenied(
                "No allowed directories configured".to_string(),
            ));
        }

        // Convert relative paths cleanly: if single root, interpret relative to that root;
        // otherwise resolve against process CWD and validate containment.
        let candidate = if expanded.is_absolute() {
            lexical_normalize(&expanded)
        } else if roots.len() == 1 {
            lexical_normalize(&roots[0].canonical_path.join(&expanded))
        } else {
            let cwd = std::env::current_dir()?;
            lexical_normalize(&cwd.join(&expanded))
        };

        // Try matching against canonical_path first, then display_path (handles /tmp -> /private/tmp on macOS).
        for root in roots.iter() {
            if let Ok(rel) = candidate.strip_prefix(&root.canonical_path) {
                return build_resolved(Arc::clone(root), rel);
            }
            if root.display_path != root.canonical_path {
                if let Ok(rel) = candidate.strip_prefix(&root.display_path) {
                    return build_resolved(Arc::clone(root), rel);
                }
            }
        }

        // Fallback: if the path exists and its canonical form lands inside an allowed root
        // (e.g., symlinked ancestor outside root pointing into a root), check canonical prefix.
        if let Ok(canon) = std::fs::canonicalize(&candidate) {
            for root in roots.iter() {
                if let Ok(rel) = canon.strip_prefix(&root.canonical_path) {
                    return build_resolved(Arc::clone(root), rel);
                }
            }
        }

        Err(FsError::AccessDenied(format!(
            "Path '{}' is outside allowed directories",
            raw
        )))
    }

    /// Resolve a path and verify that writes are allowed on the target root.
    pub fn resolve_writable(&self, raw: &str) -> FsResult<ResolvedPath> {
        if self.global_read_only {
            return Err(FsError::ReadOnly(
                "Server is running in read-only mode".to_string(),
            ));
        }
        let resolved = self.resolve(raw)?;
        if resolved.root.read_only {
            return Err(FsError::ReadOnly(format!(
                "Directory '{}' is configured as read-only",
                resolved.root.canonical_path.display()
            )));
        }
        Ok(resolved)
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
                    "Path escapes root directory".to_string(),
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

/// Expand leading `~` or `~/` to `$HOME`.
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

/// Pure lexical path normalization (resolves `.` and `..` without hitting disk).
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

/// Parse a `file://` URI into a local filesystem path.
pub fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_str = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode(path_str);
    Some(PathBuf::from(decoded))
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

/// Map `cap_std` I/O errors into cleaner `FsError` variants (detecting sandbox escapes & not-found).
pub fn map_cap_io_err(err: std::io::Error, path_hint: &str) -> FsError {
    match err.kind() {
        std::io::ErrorKind::NotFound => FsError::NotFound(format!("{}: {}", path_hint, err)),
        std::io::ErrorKind::PermissionDenied => {
            FsError::AccessDenied(format!("{}: {}", path_hint, err))
        }
        _ => {
            // cap-std may report EXDEV / symlink escape via Other or Uncategorized messages
            let msg = err.to_string();
            if msg.contains("escape") || msg.contains("symlink") || msg.contains("outside") {
                FsError::AccessDenied(format!("{}: {}", path_hint, msg))
            } else {
                FsError::Io(err)
            }
        }
    }
}

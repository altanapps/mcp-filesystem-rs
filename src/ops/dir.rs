use std::path::Path;

use cap_std::fs::Dir;
use chrono::{DateTime, Utc};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Serialize;

use crate::cancel::CancelToken;
use crate::error::{FsError, FsResult};
use crate::sandbox::{Sandbox, map_cap_io_err};

#[derive(Debug, Clone, Serialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeNode {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<TreeNode>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeOutput {
    pub entries: Vec<TreeNode>,
    pub total_entries: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    pub size: u64,
    pub created: Option<String>,
    pub modified: Option<String>,
    pub accessed: Option<String>,
    #[serde(rename = "isDirectory")]
    pub is_directory: bool,
    #[serde(rename = "isFile")]
    pub is_file: bool,
    pub permissions: String,
}

pub fn list_directory(
    sandbox: &Sandbox,
    path: &str,
    cancel: &CancelToken,
) -> FsResult<Vec<DirEntryInfo>> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let resolved = sandbox.resolve(path)?;
    let read_dir = resolved
        .root
        .dir
        .read_dir(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, path))?;

    let mut entries = Vec::new();
    for entry in read_dir {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry.file_type()?;
        let is_dir = file_type.is_dir();
        let size = if is_dir {
            0
        } else {
            entry.metadata().map(|m| m.len()).unwrap_or(0)
        };
        entries.push(DirEntryInfo { name, is_dir, size });
    }

    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

pub fn format_directory_list(entries: &[DirEntryInfo]) -> String {
    entries
        .iter()
        .map(|e| {
            if e.is_dir {
                format!("[DIR] {}", e.name)
            } else {
                format!("[FILE] {}", e.name)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_directory_list_with_sizes(entries: &[DirEntryInfo], sort_by: &str) -> String {
    let mut sorted = entries.to_vec();
    if sort_by == "size" {
        sorted.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
    } else {
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
    }

    let mut total_files = 0usize;
    let mut total_dirs = 0usize;
    let mut total_size = 0u64;

    let mut lines: Vec<String> = sorted
        .iter()
        .map(|e| {
            if e.is_dir {
                total_dirs += 1;
                format!("[DIR]  {:<30}", e.name)
            } else {
                total_files += 1;
                total_size += e.size;
                format!("[FILE] {:<30} {:>10}", e.name, format_size(e.size))
            }
        })
        .collect();

    lines.push(String::new());
    lines.push(format!(
        "Total: {} files, {} directories",
        total_files, total_dirs
    ));
    lines.push(format!("Combined size: {}", format_size(total_size)));
    lines.join("\n")
}

pub fn directory_tree(
    sandbox: &Sandbox,
    path: &str,
    exclude_patterns: &[String],
    max_depth: usize,
    max_entries: usize,
    cancel: &CancelToken,
) -> FsResult<TreeOutput> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let resolved = sandbox.resolve(path)?;
    let excludes = build_globset(exclude_patterns)?;

    let mut count = 0usize;
    let mut truncated = false;

    let entries = build_tree_recursive(
        &resolved.root.dir,
        resolved.cap_path(),
        Path::new(""),
        &excludes,
        0,
        max_depth,
        max_entries,
        &mut count,
        &mut truncated,
        cancel,
    )?;

    Ok(TreeOutput {
        entries,
        total_entries: count,
        truncated,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_tree_recursive(
    dir: &Dir,
    cap_path: &Path,
    rel_display: &Path,
    excludes: &GlobSet,
    depth: usize,
    max_depth: usize,
    max_entries: usize,
    count: &mut usize,
    truncated: &mut bool,
    cancel: &CancelToken,
) -> FsResult<Vec<TreeNode>> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }
    if depth >= max_depth {
        return Ok(Vec::new());
    }

    let read_dir = match dir.read_dir(cap_path) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(Vec::new()),
        Err(e) => return Err(map_cap_io_err(e, &cap_path.to_string_lossy())),
    };

    let mut raw_entries = Vec::new();
    for entry in read_dir {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(ft) = entry.file_type() else { continue };
        // Never traverse symlinks in tree view to stay strictly inside capability root
        if ft.is_symlink() {
            continue;
        }
        raw_entries.push((name, ft.is_dir()));
    }

    raw_entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut nodes = Vec::new();
    for (name, is_dir) in raw_entries {
        if *count >= max_entries {
            *truncated = true;
            break;
        }
        let child_rel = if rel_display.as_os_str().is_empty() {
            Path::new(&name).to_path_buf()
        } else {
            rel_display.join(&name)
        };

        if excludes.is_match(&child_rel) || excludes.is_match(&name) {
            continue;
        }

        *count += 1;

        if is_dir {
            if depth + 1 >= max_depth {
                // At the depth cutoff level, omit children array (matching official server v2.4.2)
                nodes.push(TreeNode {
                    name,
                    kind: "directory",
                    children: None,
                });
            } else {
                let child_cap = if cap_path == Path::new(".") {
                    Path::new(&name).to_path_buf()
                } else {
                    cap_path.join(&name)
                };
                let children = build_tree_recursive(
                    dir,
                    &child_cap,
                    &child_rel,
                    excludes,
                    depth + 1,
                    max_depth,
                    max_entries,
                    count,
                    truncated,
                    cancel,
                )?;
                nodes.push(TreeNode {
                    name,
                    kind: "directory",
                    children: Some(children),
                });
            }
        } else {
            nodes.push(TreeNode {
                name,
                kind: "file",
                children: None,
            });
        }
    }

    Ok(nodes)
}

pub fn get_file_info(sandbox: &Sandbox, path: &str, cancel: &CancelToken) -> FsResult<FileInfo> {
    if cancel.is_cancelled() {
        return Err(FsError::Cancelled);
    }

    let resolved = sandbox.resolve(path)?;
    let meta = resolved
        .root
        .dir
        .metadata(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, path))?;

    let created = meta.created().ok().map(format_cap_time);
    let modified = meta.modified().ok().map(format_cap_time);
    let accessed = meta.accessed().ok().map(format_cap_time);

    #[cfg(unix)]
    let permissions = {
        use cap_std::fs::PermissionsExt;
        format!("{:o}", meta.permissions().mode() & 0o777)
    };
    #[cfg(not(unix))]
    let permissions = if meta.permissions().readonly() {
        "444".to_string()
    } else {
        "644".to_string()
    };

    Ok(FileInfo {
        size: meta.len(),
        created,
        modified,
        accessed,
        is_directory: meta.is_dir(),
        is_file: meta.is_file(),
        permissions,
    })
}

fn format_cap_time(t: cap_std::time::SystemTime) -> String {
    let std_time = t.into_std();
    let dt: DateTime<Utc> = std_time.into();
    dt.to_rfc3339()
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let mut size = bytes as f64;
    let mut unit = 0usize;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.2} {}", size, UNITS[unit])
    }
}

pub fn build_globset(patterns: &[String]) -> FsResult<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let glob = Glob::new(pat)
            .map_err(|e| FsError::InvalidInput(format!("Invalid glob '{}': {}", pat, e)))?;
        builder.add(glob);
        if !pat.contains('/') && !pat.starts_with("**/") {
            let deep = format!("**/{}", pat);
            if let Ok(g) = Glob::new(&deep) {
                builder.add(g);
            }
        }
    }
    builder
        .build()
        .map_err(|e| FsError::InvalidInput(format!("Failed to compile globset: {}", e)))
}

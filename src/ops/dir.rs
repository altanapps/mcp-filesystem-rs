use std::path::Path;
use std::time::UNIX_EPOCH;

use cap_std::fs::Dir;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Serialize;

use crate::cancel::CancelToken;
use crate::error::{FsError, FsResult};
use crate::sandbox::{Sandbox, map_cap_io_err};

#[derive(Debug, Clone, Serialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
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
    #[serde(rename = "hardLinks")]
    pub hard_links: u64,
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
    let abs_display = resolved.abs_path.to_string_lossy().into_owned();
    let read_dir = resolved
        .root
        .dir
        .read_dir(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, "readdir", &abs_display))?;

    let mut entries = Vec::new();
    for entry in read_dir {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            // Only report target size if the symlink resolves inside allowed directories (#5190)
            let child_abs = resolved.abs_path.join(&name);
            let child_str = child_abs.to_string_lossy().into_owned();
            let (is_dir, size) = match sandbox.resolve(&child_str) {
                Ok(target) => match target.root.dir.symlink_metadata(target.cap_path()) {
                    Ok(m) => (m.is_dir(), if m.is_dir() { Some(0) } else { Some(m.len()) }),
                    Err(_) => (false, None),
                },
                Err(_) => (false, None),
            };
            entries.push(DirEntryInfo { name, is_dir, size });
        } else {
            let is_dir = file_type.is_dir();
            let size = if is_dir {
                Some(0)
            } else {
                entry.metadata().ok().map(|m| m.len())
            };
            entries.push(DirEntryInfo { name, is_dir, size });
        }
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
        // Known sizes descending, unknown sizes last (#5190)
        sorted.sort_by(|a, b| match (a.size, b.size) {
            (Some(sa), Some(sb)) => sb.cmp(&sa).then_with(|| a.name.cmp(&b.name)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.name.cmp(&b.name),
        });
    } else {
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
    }

    let mut total_files = 0usize;
    let mut total_dirs = 0usize;
    let mut total_size = 0u64;
    let mut unknown_files = 0usize;

    let mut lines: Vec<String> = sorted
        .iter()
        .map(|e| {
            if e.is_dir {
                total_dirs += 1;
                format!("[DIR] {:<30} ", e.name)
            } else {
                total_files += 1;
                match e.size {
                    Some(sz) => {
                        total_size += sz;
                        format!("[FILE] {:<30} {:>10}", e.name, format_size(sz))
                    }
                    None => {
                        unknown_files += 1;
                        format!("[FILE] {:<30} {:>10}", e.name, "unknown")
                    }
                }
            }
        })
        .collect();

    lines.push(String::new());
    lines.push(format!(
        "Total: {} files, {} directories",
        total_files, total_dirs
    ));
    if unknown_files > 0 {
        let noun = if unknown_files == 1 { "file" } else { "files" };
        lines.push(format!(
            "Combined size: {} (excludes {} {} of unknown size)",
            format_size(total_size),
            unknown_files,
            noun
        ));
    } else {
        lines.push(format!("Combined size: {}", format_size(total_size)));
    }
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
    let (excludes_all, excludes_dirs_only) =
        crate::ops::search::build_exclude_matchers(exclude_patterns)?;

    let mut count = 0usize;
    let mut truncated = false;

    let entries = build_tree_recursive(
        &resolved.root.dir,
        resolved.cap_path(),
        Path::new(""),
        &excludes_all,
        &excludes_dirs_only,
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
    excludes_all: &GlobSet,
    excludes_dirs_only: &GlobSet,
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
        Err(e) => return Err(map_cap_io_err(e, "readdir", &cap_path.to_string_lossy())),
    };

    let mut raw_entries = Vec::new();
    for entry in read_dir {
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled);
        }
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(ft) = entry.file_type() else { continue };
        // Symlinks (including symlinked dirs) appear as file entries without descending
        let is_dir = ft.is_dir() && !ft.is_symlink();
        raw_entries.push((name, is_dir));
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

        if excludes_all.is_match(&child_rel) || (is_dir && excludes_dirs_only.is_match(&child_rel))
        {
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
                    excludes_all,
                    excludes_dirs_only,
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
    let abs_display = resolved.abs_path.to_string_lossy().into_owned();
    let meta = resolved
        .root
        .dir
        .symlink_metadata(resolved.cap_path())
        .map_err(|e| map_cap_io_err(e, "lstat", &abs_display))?;

    let created = meta.created().ok().map(format_cap_time);
    let modified = meta.modified().ok().map(format_cap_time);
    let accessed = meta.accessed().ok().map(format_cap_time);

    #[cfg(unix)]
    let (permissions, hard_links) = {
        use cap_std::fs::MetadataExt;
        use cap_std::fs::PermissionsExt;
        (
            format!("{:o}", meta.permissions().mode() & 0o777),
            meta.nlink(),
        )
    };
    #[cfg(not(unix))]
    let (permissions, hard_links) = (
        if meta.permissions().readonly() {
            "444".to_string()
        } else {
            "644".to_string()
        },
        1u64,
    );

    Ok(FileInfo {
        size: meta.len(),
        created,
        modified,
        accessed,
        is_directory: meta.is_dir(),
        is_file: meta.is_file(),
        permissions,
        hard_links,
    })
}

pub fn format_file_info(info: &FileInfo) -> String {
    let mut lines = vec![format!("size: {}", info.size)];
    if let Some(ref c) = info.created {
        lines.push(format!("created: {}", c));
    }
    if let Some(ref m) = info.modified {
        lines.push(format!("modified: {}", m));
    }
    if let Some(ref a) = info.accessed {
        lines.push(format!("accessed: {}", a));
    }
    lines.push(format!("isDirectory: {}", info.is_directory));
    lines.push(format!("isFile: {}", info.is_file));
    lines.push(format!("permissions: {}", info.permissions));
    lines.push(format!("hardLinks: {}", info.hard_links));
    lines.join("\n")
}

fn format_cap_time(t: cap_std::time::SystemTime) -> String {
    let std_time = t.into_std();
    let secs = match std_time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    format_unix_secs_utc(secs)
}

/// Format Unix timestamp seconds as a JS `Date.toString()`-compatible UTC timestamp
/// (e.g. `Thu Jan 01 1970 00:00:00 GMT+0000`) using Howard Hinnant's civil-from-days algorithm.
fn format_unix_secs_utc(secs: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let days_since_epoch = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let dow = (days_since_epoch + 4).rem_euclid(7) as usize;

    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if month <= 2 { 1 } else { 0 };

    format!(
        "{} {} {:02} {:04} {:02}:{:02}:{:02} GMT+0000",
        DAYS[dow],
        MONTHS[(month - 1) as usize],
        day,
        year,
        hour,
        minute,
        second
    )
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
        let has_star = pat.contains('*');
        if !has_star {
            for p in [
                pat.clone(),
                format!("**/{}", pat),
                format!("{}/**", pat),
                format!("**/{}/**", pat),
            ] {
                if let Ok(g) = GlobBuilder::new(&p).literal_separator(true).build() {
                    builder.add(g);
                }
            }
        } else {
            let glob = GlobBuilder::new(pat)
                .literal_separator(true)
                .build()
                .map_err(|e| FsError::InvalidInput(format!("Invalid glob '{}': {}", pat, e)))?;
            builder.add(glob);
            if let Some(dir_prefix) = pat.strip_suffix("/**")
                && let Ok(g) = GlobBuilder::new(dir_prefix).literal_separator(true).build()
            {
                builder.add(g);
            }
        }
    }
    builder
        .build()
        .map_err(|e| FsError::InvalidInput(format!("Failed to compile globset: {}", e)))
}

#[cfg(test)]
mod tests {
    use super::format_unix_secs_utc;

    #[test]
    fn formats_utc_timestamps_accurately() {
        assert_eq!(format_unix_secs_utc(0), "Thu Jan 01 1970 00:00:00 GMT+0000");
        // 2024-02-29T23:59:59Z (leap day)
        assert_eq!(
            format_unix_secs_utc(1_709_251_199),
            "Thu Feb 29 2024 23:59:59 GMT+0000"
        );
        // 1969-12-31T23:59:59Z (pre-epoch)
        assert_eq!(
            format_unix_secs_utc(-1),
            "Wed Dec 31 1969 23:59:59 GMT+0000"
        );
    }
}

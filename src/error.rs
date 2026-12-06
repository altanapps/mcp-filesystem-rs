use std::io;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum FsError {
    #[error("{0}")]
    AccessDenied(String),

    #[error("Broken symlink: {0} points to a target that does not exist")]
    BrokenSymlink(String),

    #[error("Parent directory does not exist: {0}")]
    ParentNotFound(String),

    #[error("Destination already exists: {0}")]
    AlreadyExists(String),

    #[error("Read-only mode: {0}")]
    ReadOnly(String),

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    InvalidInput(String),

    #[error("Input validation error: {0}")]
    ValidationError(String),

    #[error("Operation cancelled")]
    Cancelled,

    #[error("Limit exceeded: {0}")]
    LimitExceeded(String),

    #[error("{0}")]
    PosixIo(String),

    #[error("{0}")]
    Io(#[from] io::Error),
}

pub type FsResult<T> = Result<T, FsError>;

/// Format a standard OS I/O error with Node/POSIX errno prefix (`ENOENT`, `EISDIR`, `ENOTDIR`, `EACCES`)
/// so MCP clients and upstream tests see familiar, actionable POSIX error codes.
pub fn format_posix_io(err: &io::Error, op: &str, path: &str) -> FsError {
    if let Some(raw) = err.raw_os_error() {
        #[cfg(unix)]
        match raw {
            2 => {
                return FsError::NotFound(format!(
                    "ENOENT: no such file or directory, {} '{}'",
                    op, path
                ));
            }
            13 => {
                return FsError::PosixIo(format!(
                    "EACCES: permission denied, {} '{}'",
                    op, path
                ));
            }
            20 => {
                return FsError::PosixIo(format!(
                    "ENOTDIR: not a directory, {} '{}'",
                    op, path
                ));
            }
            21 => {
                return FsError::PosixIo(format!(
                    "EISDIR: illegal operation on a directory, {} '{}'",
                    op, path
                ));
            }
            17 => {
                return FsError::PosixIo(format!(
                    "EEXIST: file already exists, {} '{}'",
                    op, path
                ));
            }
            _ => {}
        }
    }

    match err.kind() {
        io::ErrorKind::NotFound => FsError::NotFound(format!(
            "ENOENT: no such file or directory, {} '{}'",
            op, path
        )),
        io::ErrorKind::PermissionDenied => FsError::PosixIo(format!(
            "EACCES: permission denied, {} '{}'",
            op, path
        )),
        io::ErrorKind::NotADirectory => FsError::PosixIo(format!(
            "ENOTDIR: not a directory, {} '{}'",
            op, path
        )),
        io::ErrorKind::IsADirectory => FsError::PosixIo(format!(
            "EISDIR: illegal operation on a directory, {} '{}'",
            op, path
        )),
        io::ErrorKind::AlreadyExists => FsError::PosixIo(format!(
            "EEXIST: file already exists, {} '{}'",
            op, path
        )),
        _ => FsError::Io(io::Error::new(err.kind(), err.to_string())),
    }
}

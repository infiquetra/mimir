//! Local storage: rusqlite database plus typed repositories. No token
//! values are stored in this layer (see `repositories::TokenMetaRow`).

pub mod activity_returns;
pub mod coverage;
pub mod db;
pub mod loss_replacement;
pub mod portable_archive;
pub mod repositories;
pub mod session;
pub mod trade_reconciliation;
pub mod wealth;

use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::Path;

/// Do not treat a dangling symlink or a permission failure as a missing
/// database or secret. Check parents before creating any directories.
pub(crate) fn private_file_exists(path: &Path) -> io::Result<bool> {
    for parent in path
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
    {
        // macOS puts temporary files under /var/folders via /private/var.
        #[cfg(target_os = "macos")]
        if parent == Path::new("/var") || parent == Path::new("/tmp") {
            continue;
        }
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(io::Error::other("unsafe application data directory")),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("expected a regular application data file")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Exclusive creation sets permissions before the first byte is written.
pub(crate) fn create_private_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut dirs = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dirs.mode(0o700);
        }
        dirs.recursive(true).create(parent)?;
    }
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

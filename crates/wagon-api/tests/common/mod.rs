//! What more than one test file needs.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The directory a process killed now would leave behind.
///
/// Merges go on in the background and delete what they replace, so a copy that
/// something changed under is not any one instant's and is taken again.
pub fn crash(dir: &Path) -> tempfile::TempDir {
    loop {
        let before = listing(dir);
        let left = tempfile::tempdir().unwrap();
        let copied = wagon_ingest::fsutil::copy_dir_all(dir, left.path());
        if listing(dir) == before {
            copied.expect("copy");
            return left;
        }
    }
}

fn listing(dir: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut all = Vec::new();
    // Gone since it was listed: the next listing will differ.
    let Ok(entries) = std::fs::read_dir(dir) else {
        return all;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            all.extend(listing(&entry.path()));
        } else {
            all.push((entry.path(), meta.len(), meta.modified().unwrap()));
        }
    }
    all.sort();
    all
}

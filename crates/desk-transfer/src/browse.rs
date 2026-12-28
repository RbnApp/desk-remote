//! What a paired panel may look at on the agent PC: local drives only, never a network name.

use crate::is_safe_file_name;
use desk_protocol::FileEntry;
use std::path::PathBuf;
use windows::Win32::Storage::FileSystem::GetLogicalDrives;

/// Most rows of one listing.
pub const MAX_LIST_ENTRIES: usize = 2000;

/// The path named by the peer, only if it is a plain absolute path on a drive letter. UNC and
/// device paths are refused (opening `\\server\share` would hand that server the user's
/// credentials), as are `.`, `..`, stream names and reserved device names.
#[must_use]
pub fn check_remote_path(path: &str) -> Option<PathBuf> {
    let bytes = path.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let rest = path[2..].strip_prefix(['\\', '/'])?;
    let rest = rest.strip_suffix(['\\', '/']).unwrap_or(rest);
    if !rest.is_empty() && !rest.split(['\\', '/']).all(is_safe_file_name) {
        return None;
    }
    Some(PathBuf::from(path))
}

/// The rows of one folder, folders first. An empty `path` lists the starting places (the user's
/// folders and the drives), whose names are full paths. Errors are stable codes.
pub fn list(path: &str) -> Result<(Vec<FileEntry>, bool), &'static str> {
    if path.is_empty() {
        return Ok((places(), false));
    }
    let dir = check_remote_path(path).ok_or("bad_path")?;
    let read = std::fs::read_dir(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied => "no_access",
        _ => "read_failed",
    })?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in read.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.file_type().is_symlink() {
            continue;
        }
        if entries.len() >= MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        entries.push(FileEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
        });
    }
    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    Ok((entries, truncated))
}

fn places() -> Vec<FileEntry> {
    let folder = |name: String| FileEntry {
        name,
        is_dir: true,
        size: 0,
    };
    let mut out = Vec::new();
    if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        for name in ["Desktop", "Documents", "Downloads"] {
            let path = home.join(name);
            if path.is_dir() {
                out.push(folder(path.display().to_string()));
            }
        }
        out.push(folder(home.display().to_string()));
    }
    // SAFETY: takes no arguments and only returns a bit mask.
    let mask = unsafe { GetLogicalDrives() };
    out.extend(
        (0..26u8)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| folder(format!("{}:\\", char::from(b'A' + i)))),
    );
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_drive_paths_are_accepted() {
        for ok in [r"C:\", r"C:\Users\a\file.txt", "d:/x/y/"] {
            assert!(check_remote_path(ok).is_some(), "{ok}");
        }
        for bad in [
            "",
            "C:",
            r"C:file",
            r"\\server\share\x",
            r"\\?\C:\x",
            r"\Windows",
            r"relative\x",
            r"C:\a\..\b",
            r"C:\a\.\b",
            r"C:\a\\b",
            r"C:\a\CON",
            r"C:\a\nul.txt",
            r"C:\a\file.txt:stream",
        ] {
            assert!(check_remote_path(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_folder_lists_folders_first_and_the_start_has_drives() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"abc").unwrap();
        std::fs::create_dir(dir.path().join("z")).unwrap();
        let (entries, truncated) = list(dir.path().to_str().unwrap()).unwrap();
        assert!(!truncated);
        assert_eq!((entries[0].name.as_str(), entries[0].is_dir), ("z", true));
        assert_eq!((entries[1].name.as_str(), entries[1].size), ("a.txt", 3));
        let (start, _) = list("").unwrap();
        assert!(start.iter().any(|e| e.name.ends_with(":\\")));
        assert_eq!(list(r"\\x\y"), Err("bad_path"));
    }
}

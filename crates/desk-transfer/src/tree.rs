//! What one transfer consists of: a single file, or a folder with everything below it.

use crate::{is_safe_file_name, new_transfer_id, SendError, MB};
use std::path::{Path, PathBuf};

/// Most files, and most sub-directories, one folder transfer may hold.
pub const MAX_TREE_ENTRIES: usize = 10_000;
/// Deepest sub-directory nesting of a folder transfer.
pub const MAX_TREE_DEPTH: usize = 32;

/// One file of a [`Plan`].
#[derive(Debug, Clone)]
pub struct PlanFile {
    /// `/`-separated path below the folder; the plain file name for a single file.
    pub rel: String,
    pub path: PathBuf,
    pub size: u64,
}

/// A transfer that passed the local checks. The id stays the same across retries, which is what
/// lets the receiver continue where it stopped.
#[derive(Debug, Clone)]
pub struct Plan {
    pub transfer_id: String,
    /// Name of the file or folder.
    pub name: String,
    pub folder: bool,
    pub dirs: Vec<String>,
    pub files: Vec<PlanFile>,
    pub bytes: u64,
}

fn io(e: std::io::Error) -> SendError {
    SendError::Io(e.to_string())
}

/// Lists what `path` consists of. Junctions and symbolic links are never followed: one below a
/// folder is left out, one given directly is refused. Fails with [`SendError::TooLarge`] when
/// the total is over `max_mb` (`None`: the receiver alone decides).
pub fn plan(
    path: &Path,
    max_mb: Option<u32>,
    transfer_id: Option<String>,
) -> Result<Plan, SendError> {
    let meta = std::fs::symlink_metadata(path).map_err(io)?;
    if meta.file_type().is_symlink() {
        return Err(SendError::Failed("is_link".to_string()));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| SendError::Io("no file name".to_string()))?;
    let mut plan = Plan {
        transfer_id: transfer_id.unwrap_or_else(new_transfer_id),
        name: name.clone(),
        folder: false,
        dirs: Vec::new(),
        files: Vec::new(),
        bytes: 0,
    };
    if meta.is_dir() {
        plan.folder = true;
        walk(path, &mut plan)?;
    } else {
        plan.bytes = meta.len();
        plan.files.push(PlanFile {
            rel: name,
            path: path.to_path_buf(),
            size: meta.len(),
        });
    }
    match max_mb {
        Some(mb) if plan.bytes > u64::from(mb) * MB => Err(SendError::TooLarge),
        _ => Ok(plan),
    }
}

fn walk(root: &Path, plan: &mut Plan) -> Result<(), SendError> {
    let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            // `DirEntry::metadata` does not follow links.
            let meta = entry.metadata().map_err(io)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_safe_file_name(&name) {
                return Err(SendError::Failed("bad_name".to_string()));
            }
            let rel = format!("{prefix}{name}");
            if meta.is_dir() {
                if depth + 1 >= MAX_TREE_DEPTH || plan.dirs.len() >= MAX_TREE_ENTRIES {
                    return Err(SendError::Failed("too_many_files".to_string()));
                }
                plan.dirs.push(rel.clone());
                stack.push((entry.path(), format!("{rel}/"), depth + 1));
            } else {
                if plan.files.len() >= MAX_TREE_ENTRIES {
                    return Err(SendError::Failed("too_many_files".to_string()));
                }
                plan.bytes = plan.bytes.saturating_add(meta.len());
                plan.files.push(PlanFile {
                    rel,
                    path: entry.path(),
                    size: meta.len(),
                });
            }
        }
    }
    plan.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    plan.dirs.sort();
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// A junction needs no special right on Windows, unlike a symbolic link.
    fn junction(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(ok.status.success());
    }

    #[test]
    fn folder_is_listed_with_sub_folders_and_without_junctions() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        let root = dir.path().join("proj");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"x").unwrap();
        std::fs::write(root.join("a/b/f.txt"), b"12345").unwrap();
        junction(&root.join("out"), &outside);
        let plan = plan(&root, None, None).unwrap();
        assert_eq!((plan.name.as_str(), plan.folder), ("proj", true));
        assert_eq!(plan.dirs, ["a", "a/b", "empty"]);
        let files: Vec<&str> = plan.files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(files, ["a/b/f.txt"]);
        assert_eq!(plan.bytes, 5);
        assert_eq!(
            super::plan(&root.join("out"), None, None).map(|_| ()),
            Err(SendError::Failed("is_link".to_string()))
        );
        assert_eq!(
            super::plan(&root, Some(0), None).map(|_| ()),
            Err(SendError::TooLarge)
        );
    }
}

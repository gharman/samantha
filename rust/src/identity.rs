//! Stable project discovery.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The project root and its key. `entry` is a source file or a folder.
pub(crate) fn discover_project(entry: &Path) -> (PathBuf, String) {
    let path = resolve(entry);
    let start = if path.is_file() {
        path.parent().map(Path::to_path_buf).unwrap_or_default()
    } else {
        path.clone()
    };
    for candidate in start.ancestors() {
        if candidate.join(".git").exists() || candidate.join("Cargo.toml").exists() {
            return (candidate.to_path_buf(), project_key(candidate));
        }
    }
    let key = project_key(if path.is_file() { &path } else { &start });
    (start, key)
}

/// The first 16 hexadecimal digits of the SHA-256 of the resolved path.
pub(crate) fn project_key(path: &Path) -> String {
    let digest = Sha256::digest(resolve(path).as_os_str().as_encoded_bytes());
    hex(&digest)[..16].to_string()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The absolute path with links resolved; a path that does not exist stays as it is.
pub(crate) fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn root_is_the_nearest_folder_with_a_manifest() {
        let dir = TempDir::new();
        let source = dir.path().join("app/src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(source.join("main.rs"), "").unwrap();
        let (root, _) = discover_project(&source.join("main.rs"));
        assert_eq!(root, resolve(dir.path()), "only .git so far");
        std::fs::write(dir.path().join("app/Cargo.toml"), "").unwrap();
        let (root, key) = discover_project(&source.join("main.rs"));
        assert_eq!(root, resolve(&dir.path().join("app")));
        assert_eq!(key, project_key(&dir.path().join("app")));
        assert_eq!(key.len(), 16);
    }

    #[test]
    fn key_matches_the_python_version() {
        // hashlib.sha256(b"/").hexdigest()[:16]
        assert_eq!(project_key(Path::new("/")), "8a5edab282632443");
    }
}

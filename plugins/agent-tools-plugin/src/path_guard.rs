//! Workspace path confinement.
//!
//! Every file tool resolves its path through [`Workspace::resolve`]. Existing
//! paths are canonicalized so symlinks cannot escape the configured root; for
//! new files the nearest existing parent is canonicalized before the missing
//! suffix is appended.

use std::path::{Component, Path, PathBuf};

pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, String> {
        let root = root.as_ref();
        let root = std::fs::canonicalize(root)
            .map_err(|error| format!("workspace root '{}': {}", root.display(), error))?;
        if !root.is_dir() {
            return Err(format!(
                "workspace root '{}' is not a directory",
                root.display()
            ));
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn resolve(&self, raw: &str) -> Result<PathBuf, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("path must not be empty".to_string());
        }
        if raw.contains('\0') {
            return Err("path contains NUL".to_string());
        }

        let candidate = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.root.join(raw)
        };
        let candidate = normalize(&candidate);
        let resolved = canonicalize_allow_missing(&candidate)?;
        if !resolved.starts_with(&self.root) {
            return Err(format!("path escapes workspace: {}", resolved.display()));
        }
        Ok(resolved)
    }

    pub fn relative(&self, path: &Path) -> String {
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        let text = relative.to_string_lossy().replace('\\', "/");
        if text.is_empty() {
            ".".to_string()
        } else {
            text
        }
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_allow_missing(path: &Path) -> Result<PathBuf, String> {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return Ok(resolved);
    }

    let mut existing = path.to_path_buf();
    let mut suffix = Vec::new();
    loop {
        match std::fs::canonicalize(&existing) {
            Ok(mut resolved) => {
                for part in suffix.iter().rev() {
                    resolved.push(part);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name().map(ToOwned::to_owned) else {
                    return Err(format!("cannot resolve '{}': {}", path.display(), error));
                };
                suffix.push(name);
                if !existing.pop() {
                    return Err(format!("cannot resolve '{}': {}", path.display(), error));
                }
            }
            Err(error) => {
                return Err(format!("cannot resolve '{}': {}", path.display(), error));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "bn-agent-tools-path-{}-{}-{}",
            tag,
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn resolves_relative_and_absolute_paths_inside_root() {
        let root = temp_dir("inside");
        let workspace = Workspace::new(&root).unwrap();
        let relative = workspace.resolve("a/b.txt").unwrap();
        assert_eq!(relative, root.join("a").join("b.txt"));
        let absolute = workspace
            .resolve(&root.join("c.txt").to_string_lossy())
            .unwrap();
        assert_eq!(absolute, root.join("c.txt"));
    }

    #[test]
    fn rejects_parent_escape() {
        let root = temp_dir("escape");
        let workspace = Workspace::new(&root).unwrap();
        let error = workspace.resolve("../../outside.txt").unwrap_err();
        assert!(error.contains("escapes workspace"), "{error}");
    }

    #[test]
    fn rejects_absolute_outside_root() {
        let root = temp_dir("absolute");
        let outside = temp_dir("outside");
        let workspace = Workspace::new(&root).unwrap();
        let error = workspace
            .resolve(&outside.join("file.txt").to_string_lossy())
            .unwrap_err();
        assert!(error.contains("escapes workspace"), "{error}");
    }

    #[test]
    fn missing_paths_resolve_under_root() {
        let root = temp_dir("missing");
        let workspace = Workspace::new(&root).unwrap();
        let path = workspace.resolve("new/deep/file.txt").unwrap();
        assert_eq!(path, root.join("new").join("deep").join("file.txt"));
    }

    #[test]
    fn relative_output_uses_forward_slashes() {
        let root = temp_dir("relative");
        let workspace = Workspace::new(&root).unwrap();
        let nested = root.join("src").join("lib.rs");
        assert_eq!(workspace.relative(&nested), "src/lib.rs");
    }
}

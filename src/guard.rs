use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

/// Absolute form of `path` with its deepest existing ancestor canonicalised.
fn resolve(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut existing = abs.as_path();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => break,
        }
    }
    let mut out = existing.canonicalize()?;
    for part in rest.iter().rev() {
        out.push(part);
    }
    Ok(out)
}

/// The git work tree containing `path`, if any.
pub fn git_work_tree(path: &Path) -> Result<Option<PathBuf>> {
    let resolved = resolve(path)?;
    for dir in resolved.ancestors() {
        if dir.join(".git").exists() {
            return Ok(Some(dir.to_path_buf()));
        }
    }
    Ok(None)
}

/// Refuse a path that would put message data inside a git work tree.
pub fn refuse_git(path: &Path, what: &str) -> Result<()> {
    if let Some(tree) = git_work_tree(path)? {
        bail!(
            "refusing {what} {}: it is inside the git work tree {}. \
             Message data must never land in a repository; choose a path outside any git checkout.",
            path.display(),
            tree.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_inside_git_tree_even_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let target = dir.path().join("a/b/vault");
        let err = refuse_git(&target, "--out").unwrap_err().to_string();
        assert!(err.contains("git work tree"), "{err}");
    }

    #[test]
    fn refuses_git_file_worktree() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".git"), "gitdir: elsewhere").unwrap();
        assert!(refuse_git(&dir.path().join("x"), "--out").is_err());
    }

    #[test]
    fn allows_outside_git_tree() {
        let dir = tempfile::tempdir().unwrap();
        assert!(refuse_git(&dir.path().join("vault"), "--out").is_ok());
    }

    #[test]
    fn refuses_relative_path_through_dotdot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let sneaky = dir.path().join("sub/../out");
        assert!(refuse_git(&sneaky, "--out").is_err());
    }
}

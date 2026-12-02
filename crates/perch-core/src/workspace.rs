//! Host-owned write grants for sandboxed `none` workers. A brief is just text; only a structured
//! spawn request can grant additional write directories, and paths are validated again at each bind.
use crate::Paths;
use crate::fs_util::{read_json, write_json};
use crate::identity::workspace_roots;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_CODE_ROOTS: &[&str] = &["projects", "workflows", "work"];
pub const COMPAT_CODE_EXTRAS: &[&str] = &["tmp"];
const MAX_PATHS: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub task: PathBuf,
    pub extra: Vec<PathBuf>,
}

fn grant_file(paths: &Paths, agent: &str) -> PathBuf {
    paths.root.join("workspace-grants").join(format!("{agent}.json"))
}

fn safe_task(home: &Path, agent: &str) -> Result<PathBuf, String> {
    let host = crate::dead::hostname();
    if !crate::store::is_valid_name(agent) || !crate::store::is_valid_name(&host) {
        return Err("workspace needs a valid worker and hostname".into());
    }
    Ok(home.join("workflows").join(host).join(agent))
}

fn no_symlinks(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        && fs::canonicalize(path).is_ok_and(|p| p == path)
}

fn validate_path(paths: &Paths, home: &Path, path: &Path) -> Result<(), String> {
    let roots = workspace_roots(paths);
    let allowed = roots.iter().any(|r| {
        let root = home.join(r);
        path.strip_prefix(root).is_ok_and(|rest| {
            rest.components().count() >= if r == "workflows" { 2 } else { 1 }
        })
    });
    if !allowed || !path.is_dir() || !no_symlinks(path) {
        return Err(format!(
            "{}: write grants require an existing, non-symlink directory strictly under one of: {}",
            path.display(),
            roots.join(", ")
        ));
    }
    Ok(())
}

fn prepare_task(paths: &Paths, home: &Path, agent: &str) -> Result<PathBuf, String> {
    let task = safe_task(home, agent)?;
    // Walk below HOME one component at a time. Do not mkdir through a preexisting
    // symlink into a protected directory before validation.
    let mut dir = home.to_owned();
    for c in task.strip_prefix(home).map_err(|e| e.to_string())?.components() {
        let Component::Normal(entry) = c else { return Err("invalid workspace path".into()); };
        dir.push(entry);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
        if !dir.is_dir() || !no_symlinks(&dir) {
            return Err(format!("{}: workspace path is not a real directory", dir.display()));
        }
    }
    validate_path(paths, home, &task)?;
    Ok(task)
}

impl Workspace {
    pub fn is_scoped(&self) -> bool {
        !self.extra.is_empty()
    }

    /// Validate and persist permissions from the host-side spawn tool, never from worker text.
    pub fn authorize(paths: &Paths, home: &Path, agent: &str, raw: &[String]) -> Result<Self, String> {
        if raw.len() > MAX_PATHS {
            return Err("at most 16 workspace write grants".into());
        }
        let mut extra = Vec::new();
        for value in raw {
            let path = match value.strip_prefix("~/") {
                Some(sub) => home.join(sub),
                None => PathBuf::from(value),
            };
            validate_path(paths, home, &path)?;
            if !extra.contains(&path) {
                extra.push(path);
            }
        }
        let ws = Self { task: prepare_task(paths, home, agent)?, extra };
        write_json(&grant_file(paths, agent), &ws).map_err(|e| format!("write workspace grants: {e}"))?;
        Ok(ws)
    }

    pub fn for_launch(paths: &Paths, home: &Path, agent: &str) -> Result<Self, String> {
        let task = prepare_task(paths, home, agent)?;
        let path = grant_file(paths, agent);
        let ws = if path.exists() {
            read_json::<Self>(&path).ok_or("invalid workspace grant file")?
        } else {
            Self { task: task.clone(), extra: vec![] }
        };
        if ws.task != task || ws.extra.len() > MAX_PATHS {
            return Err("workspace grant mismatch".into());
        }
        ws.verify(paths, home, agent)?;
        Ok(ws)
    }

    pub fn verify(&self, paths: &Paths, home: &Path, agent: &str) -> Result<(), String> {
        if self.task != safe_task(home, agent)? || self.extra.len() > MAX_PATHS {
            return Err("workspace task mismatch".into());
        }
        for path in std::iter::once(&self.task).chain(self.extra.iter()) {
            validate_path(paths, home, path)?;
        }
        Ok(())
    }

    pub fn directories(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.task.as_path()).chain(self.extra.iter().map(PathBuf::as_path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn only_real_directories_below_allowed_roots_can_be_granted() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let paths = Paths::new(home.join(".perch"));
        fs::create_dir_all(home.join("projects/repo")).unwrap();
        fs::create_dir_all(home.join("private/secrets")).unwrap();
        symlink(home.join("private/secrets"), home.join("projects/shortcut")).unwrap();
        fs::create_dir_all(home.join("workflows/host")).unwrap();
        for invalid in [
            "~/projects",
            "~/workflows/host",
            "~/private/secrets",
            "~/projects/shortcut",
            "~/projects/repo/../repo",
            "projects/repo",
        ] {
            assert!(Workspace::authorize(&paths, home, "fixture", &[invalid.into()]).is_err(), "{invalid}");
        }
        let w = Workspace::authorize(&paths, home, "fixture", &["~/projects/repo".into()]).unwrap();
        assert!(w.task.is_dir());
        assert_eq!(w.extra, vec![home.join("projects/repo")]);
        let restarted = Workspace::for_launch(&paths, home, "fixture").unwrap();
        assert_eq!(restarted.extra, w.extra);
        fs::remove_dir(home.join("projects/repo")).unwrap();
        symlink(home.join("private/secrets"), home.join("projects/repo")).unwrap();
        assert!(Workspace::for_launch(&paths, home, "fixture").is_err());
    }
}

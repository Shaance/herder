use crate::{process, store::RunId};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub struct CreatedWorktree {
    pub path: PathBuf,
    pub source_repo: PathBuf,
}

/// RAII guard that removes a newly created worktree if staging or launch fails before `defuse()`.
pub struct PendingWorktree {
    worktree: Option<CreatedWorktree>,
}

impl PendingWorktree {
    pub fn new(worktree: CreatedWorktree) -> Self {
        Self { worktree: Some(worktree) }
    }

    pub fn path(&self) -> &Path {
        &self.worktree.as_ref().expect("pending worktree still owned").path
    }

    pub fn defuse(&mut self) -> CreatedWorktree {
        self.worktree.take().expect("pending worktree already defused")
    }
}

impl Drop for PendingWorktree {
    fn drop(&mut self) {
        if let Some(wt) = self.worktree.take() {
            let _ = remove(&wt.source_repo, &wt.path);
        }
    }
}

/// Resolve `--worktree` spec ("from-head" or a Git revision) to a full 40-char commit SHA.
pub fn resolve_pin(source_repo: &Path, spec: &str) -> Result<String> {
    process::checked(Command::new("git").arg("-C").arg(source_repo).args(["rev-parse", "--show-toplevel"]))
        .with_context(|| format!("--worktree requires a Git repository: {}", source_repo.display()))?;
    let rev = if spec == "from-head" { "HEAD" } else { spec };
    let sha = process::checked(Command::new("git").arg("-C").arg(source_repo).args([
        "rev-parse",
        "--verify",
        &format!("{rev}^{{commit}}"),
    ]))
    .with_context(|| format!("resolve --worktree revision {spec:?}"))?;
    Ok(sha.trim().to_owned())
}

/// Create a detached worktree at `<state_root>/worktrees/<run_id>` pinned to `commit`.
pub fn create(source_repo: &Path, state_root: &Path, run_id: &RunId, commit: &str) -> Result<PendingWorktree> {
    crate::store::require_external_state(source_repo, state_root)?;
    let worktrees_dir = state_root.join("worktrees");
    fs::create_dir_all(&worktrees_dir).with_context(|| format!("create {}", worktrees_dir.display()))?;
    let path = worktrees_dir.join(run_id.to_string());
    ensure!(!path.exists(), "worktree path already exists: {}", path.display());
    process::checked(
        Command::new("git").arg("-C").arg(source_repo).args(["worktree", "add", "--detach"]).arg(&path).arg(commit),
    )
    .with_context(|| format!("create detached worktree at {}", path.display()))?;
    let canonical = fs::canonicalize(&path).with_context(|| format!("canonicalize {}", path.display()))?;
    Ok(PendingWorktree::new(CreatedWorktree { path: canonical, source_repo: source_repo.to_owned() }))
}

/// Remove a managed worktree cleanly via `git worktree remove --force`.
pub fn remove(source_repo: &Path, worktree_path: &Path) -> Result<()> {
    let result = process::checked(
        Command::new("git").arg("-C").arg(source_repo).args(["worktree", "remove", "--force"]).arg(worktree_path),
    );
    match result {
        Ok(_) => Ok(()),
        Err(error) => {
            if !worktree_path.exists() {
                let _ = process::checked(Command::new("git").arg("-C").arg(source_repo).args(["worktree", "prune"]));
                return Ok(());
            }
            Err(error).with_context(|| format!("remove worktree {}", worktree_path.display()))
        }
    }
}

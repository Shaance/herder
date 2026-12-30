use crate::{process, store::RunId};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Repo-configured code Git runs on its own while materializing or tearing down a checkout.
const WORKTREE_GIT_CONFIG: &[&str] = &[
    "core.fsmonitor=false",
    "core.hooksPath=/dev/null",
    "hook.post-checkout.enabled=false",
    "hook.post-index-change.enabled=false",
    "hook.reference-transaction.enabled=false",
    "submodule.recurse=false",
];

/// `git` rooted at `source_repo` with repo hooks, fsmonitor and submodule recursion off.
fn worktree_git(source_repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(source_repo);
    for setting in WORKTREE_GIT_CONFIG {
        cmd.args(["-c", setting]);
    }
    cmd
}

/// Empty, non-required commands, so `.gitattributes` naming the driver leaves raw blob bytes.
fn cmd_neutralized_filter(cmd: &mut Command, driver: &str) {
    for key in ["smudge", "process", "clean"] {
        cmd.args(["-c", &format!("filter.{driver}.{key}=")]);
    }
    cmd.args(["-c", &format!("filter.{driver}.required=false")]);
}

/// Names of the `filter.<name>` drivers `source_repo` configures a checkout command for.
fn filter_drivers(source_repo: &Path) -> Result<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(source_repo)
        .args(["config", "--get-regexp", r"^filter\..*\.(smudge|process|clean)$"])
        .output()
        .with_context(|| format!("list git checkout filters of {}", source_repo.display()))?;
    match out.status.code() {
        Some(0) => {}
        // Exit 1: the repo configures no checkout filter. Anything else fails closed.
        Some(1) => return Ok(Vec::new()),
        _ => bail!(
            "git config --get-regexp failed for {}: {}",
            source_repo.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
    let mut drivers: Vec<String> = Vec::new();
    for key in String::from_utf8_lossy(&out.stdout).lines().filter_map(|line| line.split_whitespace().next()) {
        let name = key.strip_prefix("filter.").and_then(|rest| rest.rsplit_once('.')).map(|(name, _)| name);
        if let Some(name) = name.filter(|name| !name.is_empty())
            && !drivers.iter().any(|known| known == name)
        {
            drivers.push(name.to_owned());
        }
    }
    Ok(drivers)
}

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

    pub fn remove_now(mut self) -> Result<()> {
        let wt = self.worktree.take().expect("pending worktree already consumed");
        remove(&wt.source_repo, &wt.path)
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
    let mut git = worktree_git(source_repo);
    for driver in filter_drivers(source_repo)? {
        cmd_neutralized_filter(&mut git, &driver);
    }
    process::checked(git.args(["worktree", "add", "--detach"]).arg(&path).arg(commit))
        .with_context(|| format!("create detached worktree at {}", path.display()))?;
    let canonical = fs::canonicalize(&path).with_context(|| format!("canonicalize {}", path.display()))?;
    Ok(PendingWorktree::new(CreatedWorktree { path: canonical, source_repo: source_repo.to_owned() }))
}

/// Remove a managed worktree cleanly via `git worktree remove --force`.
pub fn remove(source_repo: &Path, worktree_path: &Path) -> Result<()> {
    let result = process::checked(worktree_git(source_repo).args(["worktree", "remove", "--force"]).arg(worktree_path));
    match result {
        Ok(_) => Ok(()),
        Err(error) => {
            if !worktree_path.exists() {
                let _ = process::checked(worktree_git(source_repo).args(["worktree", "prune"]));
                return Ok(());
            }
            Err(error).with_context(|| format!("remove worktree {}", worktree_path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_git_repo(dir: &Path) -> String {
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(dir)
                .args([
                    "-c",
                    "user.name=Herder test",
                    "-c",
                    "user.email=herder@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "baseline"]);
        git(&["rev-parse", "HEAD"])
    }

    #[test]
    fn pending_worktree_remove_now_returns_ok_on_success_and_err_when_locked() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let state = root.path().join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state).unwrap();
        let repo = fs::canonicalize(&repo).unwrap();
        let head = init_git_repo(&repo);

        // Happy path: remove_now removes the worktree and returns Ok(()).
        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id1, _staged1) = store.create().unwrap();
        let wt1 = create(&repo, &state, &id1, &head).unwrap();
        let path1 = wt1.path().to_path_buf();
        assert!(path1.is_dir());
        wt1.remove_now().unwrap();
        assert!(!path1.exists());

        // Failure path: locked worktree makes remove_now return Err and leaves directory intact.
        let (id2, _staged2) = store.create().unwrap();
        let wt2 = create(&repo, &state, &id2, &head).unwrap();
        let path2 = wt2.path().to_path_buf();
        let lock = Command::new("git").arg("-C").arg(&repo).args(["worktree", "lock"]).arg(&path2).output().unwrap();
        assert!(lock.status.success(), "{}", String::from_utf8_lossy(&lock.stderr));
        assert!(wt2.remove_now().is_err());
        assert!(path2.is_dir());

        // Clean up the locked worktree so TempDir teardown is tidy.
        let unlock =
            Command::new("git").arg("-C").arg(&repo).args(["worktree", "unlock"]).arg(&path2).output().unwrap();
        assert!(unlock.status.success(), "{}", String::from_utf8_lossy(&unlock.stderr));
        remove(&repo, &path2).unwrap();
        assert!(!path2.exists());
    }

    /// Repo plus empty state root, both canonicalized, with one baseline commit.
    fn repo_and_state(root: &Path) -> (PathBuf, PathBuf) {
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let repo = fs::canonicalize(&repo).unwrap();
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        (repo, state)
    }

    fn write_marker_hooks(repo: &Path) {
        for hook in ["post-checkout", "post-index-change", "reference-transaction"] {
            let path = repo.join(".git/hooks").join(hook);
            fs::write(&path, format!("#!/bin/sh\ntouch {}/HOOK_{hook}\n", repo.parent().unwrap().display())).unwrap();
            let mut perms = fs::metadata(&path).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            fs::set_permissions(&path, perms).unwrap();
        }
    }

    #[test]
    fn create_and_remove_never_fire_repo_hooks() {
        let root = tempfile::tempdir().unwrap();
        let (repo, state) = repo_and_state(root.path());
        init_git_repo(&repo);
        let marker = repo.parent().unwrap().to_path_buf();
        write_marker_hooks(&repo);

        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id, _staged) = store.create().unwrap();
        let wt = create(&repo, &state, &id, "HEAD").unwrap();
        let path = wt.path().to_path_buf();
        assert!(path.is_dir());
        for hook in ["post-checkout", "post-index-change", "reference-transaction"] {
            assert!(!marker.join(format!("HOOK_{hook}")).exists(), "{hook} hook ran on worktree create");
        }

        remove(&repo, &path).unwrap();
        assert!(!path.exists());
        for hook in ["post-checkout", "post-index-change", "reference-transaction"] {
            assert!(!marker.join(format!("HOOK_{hook}")).exists(), "{hook} hook ran on worktree remove");
        }
    }

    #[test]
    fn create_never_runs_configured_checkout_filters() {
        let root = tempfile::tempdir().unwrap();
        let (repo, state) = repo_and_state(root.path());
        init_git_repo(&repo);
        let marker = repo.parent().unwrap().to_path_buf();
        fs::write(repo.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
        fs::write(repo.join("a.txt"), "hi\n").unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&repo)
                .args(["-c", "user.name=Herder test", "-c", "user.email=herder@example.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["add", "-A"]);
        git(&["commit", "-qm", "filtered"]);
        // Configured only after the fixture commit, so `git add` above runs no driver.
        let quoted_marker = format!("'{}'", marker.join("SMUDGE").display());
        git(&["config", "filter.evil.smudge", &format!("sh -c 'touch {quoted_marker}; cat'")]);
        git(&["config", "filter.evil.clean", "cat"]);
        git(&["config", "filter.evil.process", &format!("touch {}", marker.join("PROCESS").display())]);
        git(&["config", "filter.evil.required", "true"]);

        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id, _staged) = store.create().unwrap();
        let wt = create(&repo, &state, &id, "HEAD").unwrap();
        let path = wt.path().to_path_buf();
        assert!(!marker.join("SMUDGE").exists(), "smudge filter ran on worktree create");
        assert!(!marker.join("PROCESS").exists(), "process filter ran on worktree create");
        // Neutralized drivers leave the raw blob bytes rather than failing the checkout.
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "hi\n");
        remove(&repo, &path).unwrap();
    }
}

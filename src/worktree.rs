use crate::{process, store::RunId};
use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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

/// Config keys [`neutralize_filters`] writes per driver.
const NEUTRALIZED_KEYS_PER_DRIVER: usize = 4;

/// `git` rooted at `source_repo`, with the hygiene every managed `git` here shares: the caller's
/// `GIT_CONFIG_*` overrides dropped, no stdin, and `OSC7577_TOKEN` unset.
fn git_at(source_repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_remove(process::OSC7577_TOKEN).stdin(Stdio::null()).arg("-C").arg(source_repo);
    scrub_git_config_env(&mut cmd);
    cmd
}

/// `git` that additionally keeps repo hooks, fsmonitor and submodule recursion off.
fn worktree_git(source_repo: &Path) -> Command {
    let mut cmd = git_at(source_repo);
    for setting in WORKTREE_GIT_CONFIG {
        cmd.args(["-c", setting]);
    }
    cmd
}

/// Drop inherited `GIT_CONFIG_*` overrides so only the pins set here reach Git.
///
/// `GIT_CONFIG` goes with them: `git config --list` honors it while `git worktree add`/`checkout`
/// ignore it, so an inherited one would hide a repo's real filter drivers from discovery while the
/// checkout still ran them. `GIT_CONFIG_GLOBAL` and `GIT_CONFIG_NOSYSTEM` stay, so a repo's own
/// global/system config (and the isolation tests that point at it) still reads the same.
fn scrub_git_config_env(cmd: &mut Command) {
    cmd.env_remove("GIT_CONFIG");
    for (name, _) in env::vars_os() {
        let bytes = name.as_encoded_bytes();
        let inherited_override = (bytes == b"GIT_CONFIG_COUNT" || bytes == b"GIT_CONFIG_PARAMETERS")
            || bytes.starts_with(b"GIT_CONFIG_KEY_")
            || bytes.starts_with(b"GIT_CONFIG_VALUE_");
        if inherited_override {
            cmd.env_remove(name);
        }
    }
}

/// Replace each driver with empty, non-required commands, so `.gitattributes` naming it leaves raw
/// blob bytes.
///
/// Passed through `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_*`/`GIT_CONFIG_VALUE_*` rather than `-c`:
/// Git splits a `-c` argument on its first `=`, so a driver named `a=b` would be written as
/// `filter.a=b.smudge=` and leave the repository's real `filter.a=b.smudge` driver running.
fn neutralize_filters(cmd: &mut Command, drivers: &[String]) {
    if drivers.is_empty() {
        return;
    }
    cmd.env("GIT_CONFIG_COUNT", (drivers.len() * NEUTRALIZED_KEYS_PER_DRIVER).to_string());
    let mut index = 0;
    for driver in drivers {
        for (key, value) in [("smudge", ""), ("process", ""), ("clean", ""), ("required", "false")] {
            cmd.env(format!("GIT_CONFIG_KEY_{index}"), format!("filter.{driver}.{key}"));
            cmd.env(format!("GIT_CONFIG_VALUE_{index}"), value);
            index += 1;
        }
    }
}

/// Names of the `filter.<name>` drivers `repo` configures a checkout command for.
///
/// Queried from the checkout that is about to run, so `includeIf` rules that only apply to that
/// checkout — one scoped to `.git/worktrees/` or to the worktree path — are expanded too.
/// Lists NUL-delimited key names only: a filter value may span lines, and a continuation line
/// that looks like `filter.decoy.smudge` is value text, never a configured driver. `--list` rather
/// than `--get-regexp` because the latter silently drops a key name that is not valid UTF-8.
fn filter_drivers(repo: &Path) -> Result<Vec<String>> {
    let out = git_at(repo)
        .args(["config", "--list", "--name-only", "-z"])
        .output()
        .with_context(|| format!("list git checkout filters of {}", repo.display()))?;
    ensure!(
        out.status.success(),
        "git config --list failed for {}: {}",
        repo.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let mut drivers: Vec<String> = Vec::new();
    for key in out.stdout.split(|byte| *byte == 0).filter(|key| !key.is_empty()) {
        // Only `filter.*` keys reach the parse: a repo's other config keys are not this module's
        // business, and a non-filter key may hold bytes Rust cannot represent.
        if !key.starts_with(b"filter.") {
            continue;
        }
        // A driver Git can run under a name Rust cannot hold has to fail closed: skipping it
        // would report no driver and leave a real filter in place.
        let key = std::str::from_utf8(key).map_err(|_| {
            anyhow::anyhow!(
                "herder cannot represent the Git filter driver {:?} configured in {}: invalid UTF-8",
                String::from_utf8_lossy(key),
                repo.display()
            )
        })?;
        let rest = &key["filter.".len()..];
        // A driver name may hold `.`, `=` or spaces: take everything between `filter.` and the
        // LAST `.`, which is the key's own `smudge`/`process`/`clean` suffix.
        let Some((name, suffix)) = rest.rsplit_once('.') else { continue };
        if name.is_empty() || !matches!(suffix, "smudge" | "process" | "clean") {
            continue;
        }
        if !drivers.iter().any(|known| known == name) {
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
///
/// Two steps, because the drivers that must be neutralized are only knowable from the linked
/// worktree: an `includeIf` rule scoped to `.git/worktrees/` (or to the destination path) adds
/// filters that `source_repo` never reports. `--no-checkout` writes no working-tree file and runs
/// no filter or hook, so the worktree exists — and is owned by [`PendingWorktree`] — before any
/// driver runs, and the checkout that follows is the one that materializes it.
pub fn create(source_repo: &Path, state_root: &Path, run_id: &RunId, commit: &str) -> Result<PendingWorktree> {
    crate::store::require_external_state(source_repo, state_root)?;
    let worktrees_dir = state_root.join("worktrees");
    fs::create_dir_all(&worktrees_dir).with_context(|| format!("create {}", worktrees_dir.display()))?;
    let path = worktrees_dir.join(run_id.to_string());
    ensure!(!path.exists(), "worktree path already exists: {}", path.display());
    let mut add = worktree_git(source_repo);
    process::checked(add.args(["worktree", "add", "--detach", "--no-checkout"]).arg(&path).arg(commit))
        .with_context(|| format!("create detached worktree at {}", path.display()))?;
    let canonical = fs::canonicalize(&path).with_context(|| format!("canonicalize {}", path.display()))?;
    // Ownership moves to the guard before discovery: a failed listing or checkout is rolled back.
    let pending = PendingWorktree::new(CreatedWorktree { path: canonical, source_repo: source_repo.to_owned() });
    let drivers = filter_drivers(pending.path())?;
    let mut checkout = worktree_git(pending.path());
    neutralize_filters(&mut checkout, &drivers);
    process::checked(checkout.args(["checkout", "--force", "HEAD"]))
        .with_context(|| format!("check out worktree at {}", path.display()))?;
    Ok(pending)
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

    /// `git <args>` in `dir`, with the identity flags every fixture commit needs.
    fn fixture_git(dir: &Path) -> impl Fn(&[&str]) -> String + '_ {
        move |args: &[&str]| {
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
        }
    }

    fn init_git_repo(dir: &Path) -> String {
        let git = fixture_git(dir);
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
        fs::write(repo.join(".gitattributes"), "*.txt filter=evil -text\n*.dat filter=a=b -text\n").unwrap();
        fs::write(repo.join("a.txt"), "hi\n").unwrap();
        fs::write(repo.join("b.dat"), "raw\n").unwrap();
        let git = fixture_git(&repo);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "filtered"]);
        // Configured only after the fixture commit, so `git add` above runs no driver.
        let quoted_marker = format!("'{}'", marker.join("SMUDGE").display());
        git(&["config", "filter.evil.smudge", &format!("sh -c 'touch {quoted_marker}; cat'")]);
        git(&["config", "filter.evil.clean", "cat"]);
        git(&["config", "filter.evil.process", &format!("touch {}", marker.join("PROCESS").display())]);
        git(&["config", "filter.evil.required", "true"]);
        // A driver name holding `=`, which `-c filter.<driver>.<key>=` cannot express: Git splits
        // that argument at its first `=`, so the real driver stayed configured.
        git(&["config", "filter.a=b.smudge", &format!("sh -c 'touch {}; cat'", marker.join("SMUDGE_AB").display())]);
        git(&["config", "filter.a=b.required", "true"]);
        // A value whose continuation line looks like another driver's key: only key names may be read.
        git(&[
            "config",
            "filter.multi.line.smudge",
            &format!("sh -c 'cat'; :\nfilter.decoy.smudge touch {}", marker.join("DECOY").display()),
        ]);
        git(&["config", "filter.multi.line.required", "true"]);

        let drivers = filter_drivers(&repo).unwrap();
        // Membership, not an exact set: `--list` also reads the host's global `filter.*` config,
        // which is not this fixture's business and must not decide whether the test passes.
        for expected in ["a=b", "evil", "multi.line"] {
            assert!(drivers.iter().any(|d| d == expected), "missing driver {expected}: {drivers:?}");
        }
        assert!(
            !drivers.iter().any(|d| d == "decoy"),
            "only configured key names name a driver: a value's continuation line must not: {drivers:?}"
        );

        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id, _staged) = store.create().unwrap();
        let wt = create(&repo, &state, &id, "HEAD").unwrap();
        let path = wt.path().to_path_buf();
        assert!(!marker.join("SMUDGE").exists(), "smudge filter ran on worktree create");
        assert!(!marker.join("PROCESS").exists(), "process filter ran on worktree create");
        assert!(!marker.join("SMUDGE_AB").exists(), "filter named `a=b` ran on worktree create");
        // Neutralized drivers leave the raw blob bytes rather than failing the checkout.
        assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "hi\n");
        assert_eq!(fs::read(path.join("b.dat")).unwrap(), b"raw\n");
        remove(&repo, &path).unwrap();
    }

    /// A driver name herder cannot hold has to fail the create, never quietly leave a real
    /// filter driver in place.
    #[test]
    fn filter_discovery_fails_closed_on_a_non_utf8_driver_name() {
        let root = tempfile::tempdir().unwrap();
        let (repo, _state) = repo_and_state(root.path());
        init_git_repo(&repo);
        let mut config = fs::read(repo.join(".git/config")).unwrap();
        config.extend_from_slice(b"[filter \"\xff\xfebad\"]\n\tsmudge = /bin/cat\n");
        fs::write(repo.join(".git/config"), config).unwrap();

        let error = filter_drivers(&repo).unwrap_err().to_string();
        assert!(error.contains("invalid UTF-8"), "{error}");
        assert!(error.contains("filter driver"), "{error}");
    }

    /// A driver an `includeIf` rule configures only for linked worktrees is invisible from the
    /// source repo, so it has to be discovered from the destination checkout and neutralized there.
    #[test]
    fn create_neutralizes_a_filter_only_an_include_if_rule_configures_for_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let (repo, state) = repo_and_state(root.path());
        init_git_repo(&repo);
        let marker = repo.parent().unwrap().to_path_buf();
        fs::write(repo.join(".gitattributes"), "*.dat filter=wt -text\n").unwrap();
        fs::write(repo.join("b.dat"), "raw\n").unwrap();
        let git = fixture_git(&repo);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "filtered"]);
        // Both directions: an empty smudge would make the checkout write transformed bytes, and an
        // empty clean would fail every later `git status` of the checked-out file. Written through
        // `git config --file` so the `;` in each value is quoted as a command, not read as a comment.
        let touch = |name: &str| format!("sh -c 'touch {}; cat'", marker.join(name).display());
        let extra = root.path().join("worktree-filters.gitconfig");
        let extra_file = extra.to_string_lossy().into_owned();
        for (key, value) in [("smudge", touch("SMUDGE")), ("clean", touch("CLEAN")), ("required", "true".into())] {
            git(&["config", "--file", &extra_file, &format!("filter.wt.{key}"), &value]);
        }
        git(&["config", "includeIf.gitdir:.git/worktrees/.path", &extra_file]);

        // The premise: the source repo does not name this driver, a linked worktree does. Without
        // it the test would also pass against a discovery that never left the source repo.
        assert!(
            !filter_drivers(&repo).unwrap().iter().any(|d| d == "wt"),
            "the driver must be invisible from the source repo"
        );
        let probe = root.path().join("probe-worktree");
        git(&["worktree", "add", "--detach", "--no-checkout", &probe.to_string_lossy(), "HEAD"]);
        assert!(
            filter_drivers(&probe).unwrap().iter().any(|d| d == "wt"),
            "the driver must be visible from a linked worktree"
        );
        remove(&repo, &probe).unwrap();

        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id, _staged) = store.create().unwrap();
        let wt = create(&repo, &state, &id, "HEAD").unwrap();
        let path = wt.path().to_path_buf();
        assert!(!marker.join("SMUDGE").exists(), "smudge filter ran on worktree create");
        assert_eq!(fs::read(path.join("b.dat")).unwrap(), b"raw\n");
        let status = Command::new("git").arg("-C").arg(&path).args(["status", "--porcelain"]).output().unwrap();
        assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
        assert_eq!(String::from_utf8_lossy(&status.stdout), "", "worktree is not clean");
        remove(&repo, &path).unwrap();
    }

    /// Once the linked worktree exists, ownership is the guard's: a discovery or checkout failure
    /// after that point has to remove both the directory and its `.git/worktrees/` registration.
    /// A non-UTF-8 driver the rule adds only for linked worktrees fails discovery, not pre-flight.
    #[test]
    fn failed_checkout_rolls_back_the_linked_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (repo, state) = repo_and_state(root.path());
        init_git_repo(&repo);
        let extra = root.path().join("bad-filters.gitconfig");
        fs::write(&extra, b"[filter \"\xff\xfebad\"]\n\tsmudge = /bin/cat\n").unwrap();
        fixture_git(&repo)(&["config", "includeIf.gitdir:.git/worktrees/.path", &extra.to_string_lossy()]);

        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id, _staged) = store.create().unwrap();
        let error = create(&repo, &state, &id, "HEAD").map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("invalid UTF-8"), "{error}");
        let path = state.join("worktrees").join(id.to_string());
        assert!(!path.exists(), "the linked worktree outlived the failed create: {}", path.display());
        let registered =
            Command::new("git").arg("-C").arg(&repo).args(["worktree", "list", "--porcelain"]).output().unwrap();
        let registered = String::from_utf8_lossy(&registered.stdout);
        assert!(
            !registered.contains(path.file_name().unwrap().to_str().unwrap()),
            "a stale registration survived in .git/worktrees: {registered}"
        );
    }

    /// A parent process can export `GIT_CONFIG_PARAMETERS`/`GIT_CONFIG_COUNT`, which Git applies to
    /// every checkout and which outranks the filters neutralized here. Only the scrub keeps them
    /// out; `GIT_CONFIG_GLOBAL` stays so a repo's global config still reads.
    #[test]
    fn worktree_git_drops_inherited_git_config_overrides() {
        const CHILD: &str = "HERDER_WORKTREE_ENV_CHILD";
        if env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "worktree::tests::worktree_git_drops_inherited_git_config_overrides", "--nocapture"])
                .env(CHILD, "1")
                .env("GIT_CONFIG_PARAMETERS", "'filter.envdrv.smudge'='touch /tmp/PWNED'")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "filter.envdrv.smudge")
                .env("GIT_CONFIG_VALUE_0", "touch /tmp/PWNED")
                .env("GIT_CONFIG_GLOBAL", root.path().join("gitconfig"))
                .output()
                .unwrap();
            let transcript = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && transcript.contains("1 passed"),
                "{transcript}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let cmd = worktree_git(Path::new("/nonexistent/repo"));
        let explicit: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .filter_map(|(name, value)| {
                let name = name.to_str()?.to_owned();
                Some((name, value.map(|value| value.to_str().unwrap_or_default().to_owned())))
            })
            .collect();
        for dropped in
            ["GIT_CONFIG", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0"]
        {
            assert!(
                explicit.contains(&(dropped.to_owned(), None)),
                "inherited {dropped} was not dropped: {explicit:?}"
            );
        }
        assert!(
            explicit.iter().all(|(name, _)| name != "GIT_CONFIG_GLOBAL"),
            "the scrub must leave GIT_CONFIG_GLOBAL alone: {explicit:?}"
        );

        // The neutralized filters then own the count slot, so no later inherited entry can win.
        let mut cmd = worktree_git(Path::new("/nonexistent/repo"));
        neutralize_filters(&mut cmd, &["envdrv".to_owned()]);
        let set: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .filter_map(|(name, value)| {
                let name = name.to_str()?.to_owned();
                Some((name, value.map(|value| value.to_str().unwrap_or_default().to_owned())))
            })
            .filter(|(name, _)| name.starts_with("GIT_CONFIG"))
            .collect();
        assert!(set.contains(&("GIT_CONFIG_COUNT".to_owned(), Some("4".to_owned()))), "{set:?}");
        assert!(set.contains(&("GIT_CONFIG_KEY_0".to_owned(), Some("filter.envdrv.smudge".to_owned()))), "{set:?}");
        assert!(set.contains(&("GIT_CONFIG_VALUE_0".to_owned(), Some(String::new()))), "{set:?}");
        assert!(set.contains(&("GIT_CONFIG_KEY_3".to_owned(), Some("filter.envdrv.required".to_owned()))), "{set:?}");
        assert!(set.contains(&("GIT_CONFIG_VALUE_3".to_owned(), Some("false".to_owned()))), "{set:?}");
    }

    /// `git config --list` reads `GIT_CONFIG` while `git worktree add`/`checkout` ignore it, so an
    /// inherited one would empty the driver list and leave the repo's real, required filters
    /// running. Re-exec'd, like the other inherited-environment case here: `GIT_CONFIG` has to be
    /// in the process environment before `create` runs.
    #[test]
    fn inherited_git_config_does_not_hide_repo_filters_from_create() {
        const CHILD: &str = "HERDER_WORKTREE_GIT_CONFIG_CHILD";
        if env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let (repo, _state) = repo_and_state(root.path());
            init_git_repo(&repo);
            let marker = repo.parent().unwrap().to_path_buf();
            fs::write(repo.join(".gitattributes"), "*.txt filter=evil -text\n").unwrap();
            fs::write(repo.join("a.txt"), "hi\n").unwrap();
            let git = fixture_git(&repo);
            git(&["add", "-A"]);
            git(&["commit", "-qm", "filtered"]);
            let sh = |name: &str| format!("sh -c 'touch {}; cat'", marker.join(name).display());
            git(&["config", "filter.evil.smudge", &sh("SMUDGE")]);
            git(&["config", "filter.evil.clean", &sh("CLEAN")]);
            git(&["config", "filter.evil.required", "true"]);

            // The premise, checked in this process where `GIT_CONFIG` is not set: the repo really
            // does have a required driver the child must still see.
            let drivers = filter_drivers(&repo).unwrap();
            assert!(drivers.iter().any(|d| d == "evil"), "premise: the repo configures the driver: {drivers:?}");

            // A config whose only `filter.*` entry is a decoy for another name: with `GIT_CONFIG`
            // read, discovery reports that and leaves the real driver running.
            let shadow = root.path().join("shadow.gitconfig");
            git(&["config", "--file", &shadow.to_string_lossy(), "filter.shadow.smudge", "cat"]);
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "worktree::tests::inherited_git_config_does_not_hide_repo_filters_from_create",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HERDER_WORKTREE_CHILD_ROOT", root.path())
                .env("GIT_CONFIG", &shadow)
                .output()
                .unwrap();
            let transcript = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && transcript.contains("1 passed"),
                "{transcript}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!marker.join("SMUDGE").exists(), "smudge filter ran on worktree create");
            return;
        }
        let root = PathBuf::from(env::var_os("HERDER_WORKTREE_CHILD_ROOT").unwrap());
        let repo = fs::canonicalize(root.join("repo")).unwrap();
        // The premise, read by a bare `git` that inherits this environment: `GIT_CONFIG` is what
        // `git config` lists, while the repo's own required driver is invisible. Anything that
        // reads config without scrubbing first sees only the decoy.
        let bare = Command::new("git").arg("-C").arg(&repo).args(["config", "--list", "--name-only"]).output().unwrap();
        let listed = String::from_utf8_lossy(&bare.stdout).into_owned();
        assert!(listed.contains("filter.shadow.smudge"), "GIT_CONFIG is not read here: {listed}");
        assert!(!listed.contains("filter.evil"), "GIT_CONFIG does not hide the repo driver here: {listed}");

        let state = root.join("state");
        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id, _staged) = store.create().unwrap();
        let wt = create(&repo, &state, &id, "HEAD").unwrap();
        let path = wt.path().to_path_buf();
        assert!(!root.join("SMUDGE").exists(), "smudge filter ran on worktree create");
        assert_eq!(fs::read(path.join("a.txt")).unwrap(), b"hi\n");
        remove(&repo, &path).unwrap();
    }
}

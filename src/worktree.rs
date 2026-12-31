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

/// `git` rooted at `source_repo`, with the hygiene every managed `git` here shares: inherited
/// `GIT_*` overrides dropped, no stdin, and `OSC7577_TOKEN` unset.
fn git_at(source_repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_remove(process::OSC7577_TOKEN).stdin(Stdio::null()).arg("-C").arg(source_repo);
    scrub_git_env(&mut cmd);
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

/// Inherited Git repository, worktree, index and config-override selectors that must not redirect
/// a managed worktree command or inject filter drivers. Policy and transport variables such as
/// `GIT_NO_LAZY_FETCH`, `GIT_ALLOW_PROTOCOL`, `GIT_NO_REPLACE_OBJECTS`, `GIT_CONFIG_GLOBAL`, and
/// `GIT_CONFIG_NOSYSTEM` stay intact so host restrictions and pin resolution agree with checkout.
const WORKTREE_GIT_ENV_OVERRIDES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_SUPER_PREFIX",
    "GIT_PREFIX",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

fn scrub_git_env(cmd: &mut Command) {
    for var in WORKTREE_GIT_ENV_OVERRIDES {
        cmd.env_remove(var);
    }
    for (name, _) in env::vars_os() {
        let bytes = name.as_encoded_bytes();
        if bytes.starts_with(b"GIT_CONFIG_KEY_") || bytes.starts_with(b"GIT_CONFIG_VALUE_") {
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
/// The same list owns the empty-drivers decision: no driver means no config block, and no
/// `GIT_CONFIG_COUNT` probe when a checkout has nothing to neutralize.
fn neutralize_filters(cmd: &mut Command, repo: &Path, drivers: &[String]) -> Result<()> {
    if drivers.is_empty() {
        return Ok(());
    }
    ensure_git_config_count(repo)?;
    cmd.env("GIT_CONFIG_COUNT", (drivers.len() * NEUTRALIZED_KEYS_PER_DRIVER).to_string());
    let mut index = 0;
    for driver in drivers {
        for (key, value) in [("smudge", ""), ("process", ""), ("clean", ""), ("required", "false")] {
            cmd.env(format!("GIT_CONFIG_KEY_{index}"), format!("filter.{driver}.{key}"));
            cmd.env(format!("GIT_CONFIG_VALUE_{index}"), value);
            index += 1;
        }
    }
    Ok(())
}

/// Fail closed unless the installed `git` honors `GIT_CONFIG_COUNT`, which is what
/// [`neutralize_filters`] passes the neutralized drivers through (Git >= 2.31). An older `git`
/// ignores the block and runs the repository's real `filter.<name>.smudge`, so the checkout must
/// not start without proof that it reads it. `--show-scope` requires the value to come from
/// `command` scope so a repository config setting `herder.configcountprobe = ok` cannot spoof it.
/// Nothing runs when the repository has no driver.
fn ensure_git_config_count(repo: &Path) -> Result<()> {
    let out = git_at(repo)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "herder.configcountprobe")
        .env("GIT_CONFIG_VALUE_0", "ok")
        .args(["config", "--show-scope", "--get", "herder.configcountprobe"])
        .output()
        .with_context(|| format!("probe GIT_CONFIG_COUNT support of the git binary at {}", repo.display()))?;
    ensure!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "command\tok",
        "git does not support GIT_CONFIG_COUNT (Git >= 2.31 required to safely neutralize configured filter drivers)"
    );
    Ok(())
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
        // LAST `.`, which is the key's own `smudge`/`process`/`clean`/`required` suffix. The name
        // may also be empty — `[filter ""]` is `filter..smudge`, reachable from `*.ext filter=` —
        // and skipping it would leave that driver running.
        let Some((name, suffix)) = rest.rsplit_once('.') else { continue };
        if !matches!(suffix, "smudge" | "process" | "clean" | "required") {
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

/// Owns a newly created worktree until the launch outcome decides its fate: dropping one
/// removes it, [`PendingWorktree::defuse`] keeps it, and [`PendingWorktree::remove_now`]
/// removes it and reports the result. Both consuming methods end the guard, so a consumed
/// worktree is no longer a representable state.
pub struct PendingWorktree {
    worktree: CreatedWorktree,
}

impl PendingWorktree {
    pub fn new(worktree: CreatedWorktree) -> Self {
        Self { worktree }
    }

    pub fn path(&self) -> &Path {
        &self.worktree.path
    }

    /// Keep the worktree; the run's `worktree` record now owns it.
    pub fn defuse(self) {
        drop(self.into_inner());
    }

    /// Remove the worktree now and report whether removal succeeded. A failure leaves the
    /// managed record active so `herder clean` retries later.
    pub fn remove_now(self) -> Result<()> {
        let wt = self.into_inner();
        remove(&wt.source_repo, &wt.path)
    }

    /// Move the worktree out, so this guard's `Drop` no longer removes it.
    fn into_inner(self) -> CreatedWorktree {
        let guard = std::mem::ManuallyDrop::new(self);
        // SAFETY: `guard` suppresses `PendingWorktree::drop`, so the removal never runs and the
        // worktree is moved out exactly once, becoming the returned value's owner.
        unsafe { std::ptr::read(&guard.worktree) }
    }
}

impl Drop for PendingWorktree {
    fn drop(&mut self) {
        let _ = remove(&self.worktree.source_repo, &self.worktree.path);
    }
}

/// Resolve `--worktree` spec ("from-head" or a Git revision) to a full 40-char commit SHA.
///
/// Deliberately runs plain `git` with the inherited environment: `dispatch` resolves the repo root
/// and `--expected-head` through the same admission, and a scrubbed read here would answer for a
/// different repository than the one admission checked.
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
    neutralize_filters(&mut checkout, pending.path(), &drivers)?;
    // `--detach <commit>` rather than `HEAD`: a branch literally named `HEAD` would otherwise
    // decide what the checkout writes.
    process::checked(checkout.args(["checkout", "--detach", "--force", commit]))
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

    /// `git <args>` in `dir`, with the identity flags every fixture commit needs and the same
    /// `GIT_*` scrub the managed operations use, so a `cargo test` run under inherited `GIT_*`
    /// cannot write a fixture change into some other repository.
    fn fixture_git(dir: &Path) -> impl Fn(&[&str]) -> String + '_ {
        move |args: &[&str]| {
            let mut cmd = Command::new("git");
            scrub_git_env(&mut cmd);
            let out = cmd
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

    /// A bare `git -C dir` for assertions and fixture plumbing, scrubbed like the managed
    /// operations so an inherited `GIT_DIR`/`GIT_CONFIG` cannot point it at another repository.
    fn scrubbed_git(dir: &Path) -> Command {
        let mut cmd = Command::new("git");
        scrub_git_env(&mut cmd);
        cmd.arg("-C").arg(dir);
        cmd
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
        let lock = scrubbed_git(&repo).args(["worktree", "lock"]).arg(&path2).output().unwrap();
        assert!(lock.status.success(), "{}", String::from_utf8_lossy(&lock.stderr));
        assert!(wt2.remove_now().is_err());
        assert!(path2.is_dir());

        // Clean up the locked worktree so TempDir teardown is tidy.
        let unlock = scrubbed_git(&repo).args(["worktree", "unlock"]).arg(&path2).output().unwrap();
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
        fs::write(
            repo.join(".gitattributes"),
            "*.txt filter=evil -text\n*.dat filter=a=b -text\n*.empty filter= -text\n",
        )
        .unwrap();
        fs::write(repo.join("a.txt"), "hi\n").unwrap();
        fs::write(repo.join("b.dat"), "raw\n").unwrap();
        fs::write(repo.join("c.empty"), "raw\n").unwrap();
        let git = fixture_git(&repo);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "filtered"]);
        // Configured only after the fixture commit, so `git add` above runs no driver.
        let quoted_marker = format!("'{}'", marker.join("SMUDGE").display());
        git(&["config", "filter.evil.smudge", &format!("sh -c 'touch {quoted_marker}; cat'")]);
        git(&["config", "filter.evil.clean", "cat"]);
        git(&["config", "filter.evil.process", &format!("touch {}", marker.join("PROCESS").display())]);
        git(&["config", "filter.evil.required", "true"]);
        // `filter= ` names the empty driver (`[filter ""]`, listed as `filter..smudge`).
        git(&["config", "filter..smudge", &format!("sh -c 'touch {quoted_marker}; cat'")]);
        git(&["config", "filter..required", "true"]);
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
        for expected in ["", "a=b", "evil", "multi.line"] {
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
        assert_eq!(fs::read(path.join("c.empty")).unwrap(), b"raw\n");
        remove(&repo, &path).unwrap();
    }

    /// `GIT_CONFIG_COUNT` is the channel the neutralized drivers travel on, so a `git` that ignores
    /// it would run the repository's real filters and still exit 0. The create has to refuse it.
    /// Re-exec'd so the fake `git` reaches the probe through `PATH` alone.
    #[test]
    fn create_fails_closed_when_git_ignores_git_config_count() {
        const CHILD: &str = "HERDER_WORKTREE_CONFIG_COUNT_CHILD";
        if env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let (repo, _state) = repo_and_state(root.path());
            init_git_repo(&repo);
            fs::write(repo.join(".gitattributes"), "*.dat filter=evil -text\n").unwrap();
            fs::write(repo.join("x.dat"), "raw\n").unwrap();
            fixture_git(&repo)(&["add", ".gitattributes", "x.dat"]);
            fixture_git(&repo)(&["commit", "-m", "filtered"]);
            let marker = repo.parent().unwrap().to_path_buf();
            // Even if the repo tries to spoof the probe key in local config,
            // command scope is required.
            fixture_git(&repo)(&["config", "herder.configcountprobe", "ok"]);
            fixture_git(&repo)(&[
                "config",
                "filter.evil.smudge",
                &format!("touch {}", marker.join("SMUDGE").display()),
            ]);
            // A `git` that drops the config-count block, as a binary older than 2.31 does.
            let fake_bin = root.path().join("bin");
            fs::create_dir_all(&fake_bin).unwrap();
            let real = Command::new("sh").args(["-c", "command -v git"]).output().unwrap();
            assert!(real.status.success());
            let script = format!(
                "#!/bin/sh\nunset GIT_CONFIG_COUNT GIT_CONFIG_KEY_0 GIT_CONFIG_VALUE_0\nexec {} \"$@\"\n",
                String::from_utf8_lossy(&real.stdout).trim()
            );
            let fake = fake_bin.join("git");
            fs::write(&fake, script).unwrap();
            let mut perms = fs::metadata(&fake).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            fs::set_permissions(&fake, perms).unwrap();

            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "worktree::tests::create_fails_closed_when_git_ignores_git_config_count",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HERDER_WORKTREE_CHILD_ROOT", root.path())
                .env("PATH", format!("{}:{}", fake_bin.display(), env::var("PATH").unwrap()))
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
        let root = PathBuf::from(env::var_os("HERDER_WORKTREE_CHILD_ROOT").unwrap());
        let repo = fs::canonicalize(root.join("repo")).unwrap();
        let state = root.join("state");
        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id, _staged) = store.create().unwrap();
        let error = create(&repo, &state, &id, "HEAD").map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("does not support GIT_CONFIG_COUNT"), "{error}");
        assert!(!root.join("SMUDGE").exists(), "smudge filter ran on the refused create");
        let path = state.join("worktrees").join(id.to_string());
        assert!(!path.exists(), "the linked worktree outlived the failed create: {}", path.display());
        let registered = scrubbed_git(&repo).args(["worktree", "list", "--porcelain"]).output().unwrap();
        assert!(registered.status.success(), "{}", String::from_utf8_lossy(&registered.stderr));
        let registered = String::from_utf8_lossy(&registered.stdout);
        assert!(
            !registered.contains(path.file_name().unwrap().to_str().unwrap()),
            "a stale registration survived in .git/worktrees: {registered}"
        );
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
        let status = scrubbed_git(&path).args(["status", "--porcelain"]).output().unwrap();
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
        let registered = scrubbed_git(&repo).args(["worktree", "list", "--porcelain"]).output().unwrap();
        assert!(registered.status.success(), "{}", String::from_utf8_lossy(&registered.stderr));
        let registered = String::from_utf8_lossy(&registered.stdout);
        assert!(
            !registered.contains(path.file_name().unwrap().to_str().unwrap()),
            "a stale registration survived in .git/worktrees: {registered}"
        );
    }

    /// The `GIT_*` a parent process leaves behind reach `create`. `GIT_CONFIG` is read by
    /// `git config --list` while `git worktree add`/`checkout` ignore it, so an inherited one would
    /// empty the driver list and leave the repo's real, required filters running; the
    /// `GIT_CONFIG_COUNT`/`GIT_CONFIG_PARAMETERS` pins outrank the neutralized filters; and the
    /// `GIT_DIR`-family Git exports into hooks would point the checkout at the source repository's
    /// own index and working tree, clobbering its uncommitted tracked edit and leaving the new
    /// worktree empty. Re-exec'd, because these have to be in the process environment before
    /// `create` runs.
    #[test]
    fn inherited_git_env_does_not_defeat_a_managed_create() {
        const CHILD: &str = "HERDER_WORKTREE_GIT_CONFIG_CHILD";
        if env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let (repo, _state) = repo_and_state(root.path());
            init_git_repo(&repo);
            let marker = repo.parent().unwrap().to_path_buf();
            fs::write(repo.join(".gitattributes"), "*.txt filter=evil -text\n").unwrap();
            fs::write(repo.join("a.txt"), "hi\n").unwrap();
            fs::write(repo.join("tracked.txt"), "committed\n").unwrap();
            let git = fixture_git(&repo);
            git(&["add", "-A"]);
            git(&["commit", "-qm", "filtered"]);
            let sh = |name: &str| format!("sh -c 'touch {}; cat'", marker.join(name).display());
            git(&["config", "filter.evil.smudge", &sh("SMUDGE")]);
            git(&["config", "filter.evil.clean", &sh("CLEAN")]);
            git(&["config", "filter.evil.required", "true"]);
            // Uncommitted work in the source repository, which a redirected checkout overwrites.
            fs::write(repo.join("tracked.txt"), "dirty\n").unwrap();

            // The premise, checked in this process where `GIT_CONFIG` is not set: the repo really
            // does have a required driver the child must still see.
            let drivers = filter_drivers(&repo).unwrap();
            assert!(drivers.iter().any(|d| d == "evil"), "premise: the repo configures the driver: {drivers:?}");

            // A config whose only `filter.*` entry is a decoy for another name: with `GIT_CONFIG`
            // read, discovery reports that and leaves the real driver running.
            let shadow = root.path().join("shadow.gitconfig");
            git(&["config", "--file", &shadow.to_string_lossy(), "filter.shadow.smudge", "cat"]);
            // Host config the child must still read, so the scrub is checked to stop at the
            // `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_NOSYSTEM` pair rather than drop them too.
            let global = root.path().join("global.gitconfig");
            git(&["config", "--file", &global.to_string_lossy(), "filter.host.smudge", "cat"]);
            let git_dir = repo.join(".git");
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "worktree::tests::inherited_git_env_does_not_defeat_a_managed_create", "--nocapture"])
                .env(CHILD, "1")
                .env("HERDER_WORKTREE_CHILD_ROOT", root.path())
                .env("GIT_CONFIG", &shadow)
                .env("GIT_CONFIG_GLOBAL", &global)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_DIR", &git_dir)
                .env("GIT_WORK_TREE", &repo)
                .env("GIT_INDEX_FILE", git_dir.join("index"))
                .env("GIT_COMMON_DIR", &git_dir)
                .env("GIT_CONFIG_PARAMETERS", "'filter.envdrv.smudge'='touch /tmp/PWNED'")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "filter.envdrv.smudge")
                .env("GIT_CONFIG_VALUE_0", "cat")
                .env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_NO_REPLACE_OBJECTS", "1")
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

        // Discovery from the child: the inherited count/parameter pins are gone (a pin would list
        // its own driver, and outrank the neutralized one at checkout), while
        // `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_NOSYSTEM` stayed, so a host `filter.*` is read here as it
        // is at checkout.
        let drivers = filter_drivers(&repo).unwrap();
        assert!(drivers.iter().any(|d| d == "host"), "host config is read here: {drivers:?}");
        assert!(!drivers.iter().any(|d| d == "envdrv"), "an inherited config pin survived: {drivers:?}");
        let probed = git_at(&repo);
        for preserved in ["GIT_NO_LAZY_FETCH", "GIT_NO_REPLACE_OBJECTS"] {
            assert!(
                !probed.get_envs().any(|(k, v)| k == preserved && v.is_none()),
                "scrub_git_env must preserve {preserved}"
            );
        }

        let state = root.join("state");
        let store = crate::store::Store::at(state.clone()).unwrap();
        let (id, _staged) = store.create().unwrap();
        let wt = create(&repo, &state, &id, "HEAD").unwrap();
        let path = wt.path().to_path_buf();
        assert!(!root.join("SMUDGE").exists(), "smudge filter ran on worktree create");
        assert_eq!(fs::read(path.join("a.txt")).unwrap(), b"hi\n");
        assert_eq!(fs::read_to_string(path.join("tracked.txt")).unwrap(), "committed\n");
        assert_eq!(
            fs::read_to_string(repo.join("tracked.txt")).unwrap(),
            "dirty\n",
            "the source repository's uncommitted work was overwritten"
        );
        remove(&repo, &path).unwrap();
    }
}

//! Fail-closed Claude Code trust inheritance for Herder-managed worktrees.
//!
//! Claude Code 2.1.352 keeps per-project trust in `.claude.json`: at
//! `$HOME/.claude.json` for the default profile, at `<profile>/.claude.json`
//! whenever a profile directory is set (even `$HOME/.claude`). Herder seeds
//! only `{"hasTrustDialogAccepted": true}` for a managed worktree whose
//! canonical source repo is already trusted in the same profile, preserves
//! every other key and the file mode, and revokes exactly that flag on
//! `herder clean`. The advisory `claude-trust.lock` is always taken last,
//! after `claude-worker.lock`, `run.lock` and `claude-launch.lock`.

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::{
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub enum SeedOutcome {
    Seeded(PathBuf),
    AlreadyTrusted,
    NotEligible(String),
}

/// The profile's trust store: `$HOME/.claude.json`, or `<profile>/.claude.json`.
pub fn store_path(profile: Option<&Path>) -> PathBuf {
    match profile {
        None => crate::process::home().join(".claude.json"),
        Some(dir) => dir.join(".claude.json"),
    }
}

/// (ino, mtime, mtime_nsec) identifying the exact file content that was read.
type Stamp = (u64, i64, i64);

fn stamp(meta: &fs::Metadata) -> Stamp {
    (meta.ino(), meta.mtime(), meta.mtime_nsec())
}

// Fixed lock order: claude-worker.lock -> run.lock -> claude-launch.lock -> claude-trust.lock.
fn lock_store(store_root: &Path) -> Result<fs::File> {
    let path = store_root.join("claude-trust.lock");
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    lock.lock().with_context(|| format!("lock {}", path.display()))?;
    Ok(lock)
}

/// Ok(None) when the store does not exist; Err when it is unreadable or malformed.
/// The stamp comes from the same open handle the bytes are read from, so it always
/// describes the exact content that was read.
fn read_store(path: &Path) -> Result<Option<(Map<String, Value>, Stamp)>> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let meta = file.metadata().with_context(|| format!("stat {}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).with_context(|| format!("read {}", path.display()))?;
    let map: Map<String, Value> =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some((map, stamp(&meta))))
}

/// Atomically persist `map`, preserving the existing file mode; Ok(false) when a live
/// Claude daemon changed the file since it was read, so the caller can retry.
fn write_store(path: &Path, map: &Map<String, Value>, read: Stamp) -> Result<bool> {
    let parent = path.parent().context("trust store has no parent directory")?;
    let mode = fs::metadata(path).map(|m| m.permissions().mode() & 0o7777).unwrap_or(0o600);
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.as_file().set_permissions(fs::Permissions::from_mode(mode))?;
    serde_json::to_writer(temp.as_file_mut(), map)?;
    temp.as_file().sync_all()?;
    if !fs::metadata(path).is_ok_and(|m| stamp(&m) == read) {
        return Ok(false);
    }
    temp.persist(path)?;
    // The mutation is committed once persist succeeds; a parent-dir sync failure after
    // that is logged, not returned, so callers never drop ownership of committed trust.
    if let Err(error) = fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        eprintln!("herder: sync {}: {error} (trust mutation already committed)", parent.display());
    }
    Ok(true)
}

fn key(path: &Path) -> Result<String, String> {
    path.to_str().map(str::to_owned).ok_or_else(|| format!("non-UTF-8 path {}", path.display()))
}

/// Seed `{"hasTrustDialogAccepted": true}` for `worktree` when its canonical source
/// repo is trusted in the same profile. Never creates a store, never copies any other
/// project field, and never overrides an explicit refusal.
pub fn seed_for_managed_worktree(
    store_root: &Path,
    profile: Option<&Path>,
    source_repo: &Path,
    worktree: &Path,
) -> Result<SeedOutcome> {
    let no = |reason: String| Ok(SeedOutcome::NotEligible(reason));
    let worktrees = match fs::canonicalize(store_root.join("worktrees")) {
        Ok(dir) => dir,
        Err(error) => return no(format!("canonicalize managed worktrees: {error}")),
    };
    let worktree = match fs::canonicalize(worktree) {
        Ok(dir) => dir,
        Err(error) => return no(format!("canonicalize worktree: {error}")),
    };
    if worktree == worktrees || !worktree.starts_with(&worktrees) {
        return no(format!("worktree {} is outside managed worktrees {}", worktree.display(), worktrees.display()));
    }
    let source_repo = match fs::canonicalize(source_repo) {
        Ok(dir) => dir,
        Err(error) => return no(format!("canonicalize source repo: {error}")),
    };
    let source_key = match key(&source_repo) {
        Ok(key) => key,
        Err(reason) => return no(reason),
    };
    let worktree_key = match key(&worktree) {
        Ok(key) => key,
        Err(reason) => return no(reason),
    };
    let trust_file = store_path(profile);
    let _lock = lock_store(store_root)?;
    for _ in 0..3 {
        let (mut map, read) = match read_store(&trust_file) {
            Ok(Some(read)) => read,
            Ok(None) => return no(format!("{} does not exist", trust_file.display())),
            Err(error) => return no(format!("{error:#}")),
        };
        let Some(projects) = map.get_mut("projects").and_then(Value::as_object_mut) else {
            return no(format!("{} has no projects object", trust_file.display()));
        };
        let source_trusted = projects
            .get(&source_key)
            .and_then(|project| project.get("hasTrustDialogAccepted"))
            .and_then(Value::as_bool)
            == Some(true);
        if !source_trusted {
            return no(format!("source repo {source_key} is not trusted in this profile"));
        }
        match projects.get(&worktree_key).and_then(|project| project.get("hasTrustDialogAccepted")) {
            Some(Value::Bool(true)) => return Ok(SeedOutcome::AlreadyTrusted),
            Some(Value::Bool(false)) => return no(format!("worktree {worktree_key} explicitly refused trust")),
            Some(_) => return no(format!("worktree {worktree_key} has a malformed trust flag")),
            None => {}
        }
        match projects.get_mut(&worktree_key) {
            Some(project) => match project.as_object_mut() {
                Some(entry) => {
                    entry.insert("hasTrustDialogAccepted".into(), Value::Bool(true));
                }
                None => return no(format!("worktree {worktree_key} has a malformed project entry")),
            },
            None => {
                projects.insert(worktree_key.clone(), serde_json::json!({ "hasTrustDialogAccepted": true }));
            }
        }
        if write_store(&trust_file, &map, read)? {
            return Ok(SeedOutcome::Seeded(trust_file));
        }
    }
    no(format!("{} kept changing; rerun the dispatch", trust_file.display()))
}

/// Remove only the seeded `hasTrustDialogAccepted` flag from `projects[<worktree>]`,
/// dropping the project key only when the flag was its last key; idempotent when the
/// store, key, or flag is already absent. Never touches other keys or projects, and
/// never deletes a subsequent explicit `false` refusal.
pub fn revoke_seeded(store_root: &Path, trust_file: &Path, worktree: &Path) -> Result<()> {
    // run.repo was recorded canonical at worktree creation; revoke by that exact key
    // and never re-canonicalize a path that may since have been removed or replaced.
    let Ok(worktree_key) = key(worktree) else { return Ok(()) };
    let _lock = lock_store(store_root)?;
    for _ in 0..3 {
        let Some((mut map, read)) = read_store(trust_file)? else { return Ok(()) };
        let Some(projects) = map.get_mut("projects").and_then(Value::as_object_mut) else { return Ok(()) };
        let drop_key = match projects.get_mut(&worktree_key).and_then(Value::as_object_mut) {
            Some(project) => {
                // Only the seeded `true` is ours to remove; a later `false` is the user's.
                if project.get("hasTrustDialogAccepted") != Some(&Value::Bool(true)) {
                    return Ok(());
                }
                project.remove("hasTrustDialogAccepted");
                project.is_empty()
            }
            None => return Ok(()),
        };
        if drop_key {
            projects.remove(&worktree_key);
        }
        if write_store(trust_file, &map, read)? {
            return Ok(());
        }
    }
    anyhow::bail!("{} kept changing; rerun herder clean", trust_file.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        store: PathBuf,
        profile: PathBuf,
        source: PathBuf,
        worktree: PathBuf,
        trust_file: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let store = root.join("state");
            let profile = root.join("profile");
            let source = root.join("repo");
            let worktree = store.join("worktrees").join("wt1");
            for dir in [&store, &profile, &source, &worktree] {
                fs::create_dir_all(dir).unwrap();
            }
            let trust_file = profile.join(".claude.json");
            Self { _temp: temp, root, store, profile, source, worktree, trust_file }
        }

        fn source_key(&self) -> String {
            self.source.to_str().unwrap().to_owned()
        }

        fn worktree_key(&self) -> String {
            self.worktree.to_str().unwrap().to_owned()
        }

        fn write_store(&self, projects: Value) {
            let mut store = Map::new();
            store.insert("projects".into(), projects);
            store.insert("unknownTop".into(), json!({ "keep": [1, 2] }));
            fs::write(&self.trust_file, Value::Object(store).to_string()).unwrap();
            fs::set_permissions(&self.trust_file, fs::Permissions::from_mode(0o600)).unwrap();
        }

        fn trusted_source(&self) -> Value {
            let mut projects = Map::new();
            projects.insert(self.source_key(), json!({ "hasTrustDialogAccepted": true, "allowedTools": ["Bash"] }));
            Value::Object(projects)
        }

        fn read(&self) -> Value {
            serde_json::from_slice(&fs::read(&self.trust_file).unwrap()).unwrap()
        }

        fn seed(&self) -> Result<SeedOutcome> {
            seed_for_managed_worktree(&self.store, Some(&self.profile), &self.source, &self.worktree)
        }

        fn mode(&self) -> u32 {
            fs::metadata(&self.trust_file).unwrap().permissions().mode() & 0o777
        }
    }

    #[test]
    fn store_path_places_default_profile_at_home_and_custom_profile_in_its_dir() {
        const MARKER: &str = "HERDER_TRUST_TEST_HOME";
        if let Some(home) = std::env::var_os(MARKER) {
            assert_eq!(store_path(None), PathBuf::from(home).join(".claude.json"));
            return;
        }
        assert_eq!(store_path(Some(Path::new("/tmp/prof"))), PathBuf::from("/tmp/prof/.claude.json"));
        let home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "claude::trust::tests::store_path_places_default_profile_at_home_and_custom_profile_in_its_dir",
                "--nocapture",
            ])
            .env(MARKER, home.path())
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn seed_inherits_only_the_trust_flag_and_preserves_everything_else() {
        let f = Fixture::new();
        let mut projects = Map::new();
        projects.insert(f.source_key(), json!({ "hasTrustDialogAccepted": true, "allowedTools": ["Bash"] }));
        projects.insert("other".into(), json!({ "hasTrustDialogAccepted": false }));
        f.write_store(Value::Object(projects));

        let Ok(SeedOutcome::Seeded(path)) = f.seed() else { panic!("expected Seeded") };
        assert_eq!(path, f.trust_file);
        let stored = f.read();
        assert_eq!(stored["projects"][f.worktree_key()], json!({ "hasTrustDialogAccepted": true }));
        assert_eq!(stored["projects"][f.source_key()]["allowedTools"], json!(["Bash"]));
        assert_eq!(stored["projects"]["other"], json!({ "hasTrustDialogAccepted": false }));
        assert_eq!(stored["unknownTop"], json!({ "keep": [1, 2] }));
        assert_eq!(f.mode(), 0o600);
    }

    #[test]
    fn seed_adds_the_flag_to_an_existing_project_entry_without_dropping_its_keys() {
        let f = Fixture::new();
        let mut projects = Map::new();
        projects.insert(f.source_key(), json!({ "hasTrustDialogAccepted": true }));
        projects.insert(f.worktree_key(), json!({ "allowedTools": ["Read"] }));
        f.write_store(Value::Object(projects));

        assert!(matches!(f.seed(), Ok(SeedOutcome::Seeded(_))));
        assert_eq!(
            f.read()["projects"][f.worktree_key()],
            json!({ "allowedTools": ["Read"], "hasTrustDialogAccepted": true })
        );
    }

    #[test]
    fn seed_preserves_an_existing_nondefault_file_mode() {
        let f = Fixture::new();
        f.write_store(f.trusted_source());
        fs::set_permissions(&f.trust_file, fs::Permissions::from_mode(0o640)).unwrap();

        assert!(matches!(f.seed(), Ok(SeedOutcome::Seeded(_))));
        assert_eq!(f.mode(), 0o640);
    }

    #[test]
    fn seed_fails_closed_for_untrusted_missing_or_malformed_stores() {
        // Source present but explicitly untrusted.
        let f = Fixture::new();
        let mut projects = Map::new();
        projects.insert(f.source_key(), json!({ "hasTrustDialogAccepted": false }));
        f.write_store(Value::Object(projects));
        let before = fs::read(&f.trust_file).unwrap();
        let Ok(SeedOutcome::NotEligible(reason)) = f.seed() else { panic!("expected NotEligible") };
        assert!(reason.contains("not trusted"), "{reason}");
        assert_eq!(fs::read(&f.trust_file).unwrap(), before);

        // Source absent from the store.
        let f = Fixture::new();
        f.write_store(Value::Object(Map::new()));
        let before = fs::read(&f.trust_file).unwrap();
        assert!(matches!(f.seed(), Ok(SeedOutcome::NotEligible(_))));
        assert_eq!(fs::read(&f.trust_file).unwrap(), before);

        // No projects object at all.
        let f = Fixture::new();
        fs::write(&f.trust_file, json!({ "unknownTop": true }).to_string()).unwrap();
        assert!(matches!(f.seed(), Ok(SeedOutcome::NotEligible(_))));

        // Malformed JSON.
        let f = Fixture::new();
        fs::write(&f.trust_file, "not json").unwrap();
        assert!(matches!(f.seed(), Ok(SeedOutcome::NotEligible(_))));
        assert_eq!(fs::read(&f.trust_file).unwrap(), b"not json");

        // Missing store: never created.
        let f = Fixture::new();
        assert!(matches!(f.seed(), Ok(SeedOutcome::NotEligible(_))));
        assert!(!f.trust_file.exists());
    }

    #[test]
    fn seed_never_overrides_an_explicit_refusal_and_ignores_preexisting_trust() {
        let f = Fixture::new();
        let mut projects = Map::new();
        projects.insert(f.source_key(), json!({ "hasTrustDialogAccepted": true }));
        projects.insert(f.worktree_key(), json!({ "hasTrustDialogAccepted": false }));
        f.write_store(Value::Object(projects));
        let before = fs::read(&f.trust_file).unwrap();
        let Ok(SeedOutcome::NotEligible(reason)) = f.seed() else { panic!("expected NotEligible") };
        assert!(reason.contains("refused"), "{reason}");
        assert_eq!(fs::read(&f.trust_file).unwrap(), before);

        // Already trusted: reported, not re-owned, file untouched.
        let f = Fixture::new();
        let mut projects = Map::new();
        projects.insert(f.source_key(), json!({ "hasTrustDialogAccepted": true }));
        projects.insert(f.worktree_key(), json!({ "hasTrustDialogAccepted": true, "allowedTools": ["Bash"] }));
        f.write_store(Value::Object(projects));
        let before = fs::read(&f.trust_file).unwrap();
        assert!(matches!(f.seed(), Ok(SeedOutcome::AlreadyTrusted)));
        assert_eq!(fs::read(&f.trust_file).unwrap(), before);
    }

    #[test]
    fn seed_rejects_worktrees_outside_the_managed_directory() {
        let f = Fixture::new();
        f.write_store(f.trusted_source());
        let outside = f.root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let before = fs::read(&f.trust_file).unwrap();

        let outcome = seed_for_managed_worktree(&f.store, Some(&f.profile), &f.source, &outside).unwrap();
        let SeedOutcome::NotEligible(reason) = outcome else { panic!("expected NotEligible") };
        assert!(reason.contains("outside managed worktrees"), "{reason}");
        assert_eq!(fs::read(&f.trust_file).unwrap(), before);
    }

    #[test]
    fn revoke_removes_only_the_worktree_key_and_is_idempotent() {
        let f = Fixture::new();
        f.write_store(f.trusted_source());
        assert!(matches!(f.seed(), Ok(SeedOutcome::Seeded(_))));

        revoke_seeded(&f.store, &f.trust_file, &f.worktree).unwrap();
        let stored = f.read();
        assert!(stored["projects"].get(f.worktree_key()).is_none(), "{stored}");
        assert_eq!(stored["projects"][f.source_key()]["hasTrustDialogAccepted"], json!(true));
        assert_eq!(stored["projects"][f.source_key()]["allowedTools"], json!(["Bash"]));
        assert_eq!(stored["unknownTop"], json!({ "keep": [1, 2] }));
        assert_eq!(f.mode(), 0o600);

        // Idempotent: absent key, deleted worktree, and absent store are all no-ops.
        let before = fs::read(&f.trust_file).unwrap();
        revoke_seeded(&f.store, &f.trust_file, &f.worktree).unwrap();
        assert_eq!(fs::read(&f.trust_file).unwrap(), before);
        fs::remove_dir_all(&f.worktree).unwrap();
        revoke_seeded(&f.store, &f.trust_file, &f.worktree).unwrap();
        assert_eq!(fs::read(&f.trust_file).unwrap(), before);
        fs::remove_file(&f.trust_file).unwrap();
        revoke_seeded(&f.store, &f.trust_file, &f.worktree).unwrap();
        assert!(!f.trust_file.exists());
    }

    #[test]
    fn seed_retains_ownership_when_the_postpersist_directory_sync_fails() {
        let f = Fixture::new();
        f.write_store(f.trusted_source());
        // Writable and searchable but not readable: the atomic rename still commits,
        // while opening the directory for the post-persist sync fails with EACCES.
        fs::set_permissions(&f.profile, fs::Permissions::from_mode(0o300)).unwrap();
        let outcome = f.seed();
        fs::set_permissions(&f.profile, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(outcome, Ok(SeedOutcome::Seeded(_))), "expected Seeded");
        assert_eq!(f.read()["projects"][f.worktree_key()], json!({ "hasTrustDialogAccepted": true }));
    }

    #[test]
    fn revoke_removes_only_the_seeded_flag_and_preserves_other_project_keys() {
        let f = Fixture::new();
        let mut projects = Map::new();
        projects.insert(f.source_key(), json!({ "hasTrustDialogAccepted": true }));
        projects.insert(f.worktree_key(), json!({ "allowedTools": ["Read"] }));
        f.write_store(Value::Object(projects));
        assert!(matches!(f.seed(), Ok(SeedOutcome::Seeded(_))));

        revoke_seeded(&f.store, &f.trust_file, &f.worktree).unwrap();
        let stored = f.read();
        assert_eq!(stored["projects"][f.worktree_key()], json!({ "allowedTools": ["Read"] }));
        assert_eq!(stored["projects"][f.source_key()]["hasTrustDialogAccepted"], json!(true));
        assert_eq!(stored["unknownTop"], json!({ "keep": [1, 2] }));
    }

    #[test]
    fn revoke_preserves_a_subsequent_explicit_refusal() {
        let f = Fixture::new();
        f.write_store(f.trusted_source());
        assert!(matches!(f.seed(), Ok(SeedOutcome::Seeded(_))));
        let mut stored = f.read();
        stored["projects"][f.worktree_key()]["hasTrustDialogAccepted"] = json!(false);
        fs::write(&f.trust_file, stored.to_string()).unwrap();
        let before = fs::read(&f.trust_file).unwrap();

        revoke_seeded(&f.store, &f.trust_file, &f.worktree).unwrap();
        assert_eq!(fs::read(&f.trust_file).unwrap(), before, "an explicit false must survive revocation");
        assert_eq!(f.read()["projects"][f.worktree_key()]["hasTrustDialogAccepted"], json!(false));
    }

    #[test]
    fn revoke_drops_a_herder_created_project_key_once_its_only_flag_is_removed() {
        let f = Fixture::new();
        f.write_store(f.trusted_source());
        assert!(matches!(f.seed(), Ok(SeedOutcome::Seeded(_))));
        assert_eq!(f.read()["projects"][f.worktree_key()], json!({ "hasTrustDialogAccepted": true }));

        revoke_seeded(&f.store, &f.trust_file, &f.worktree).unwrap();
        let stored = f.read();
        assert!(stored["projects"].get(f.worktree_key()).is_none(), "{stored}");
        assert_eq!(stored["projects"][f.source_key()]["hasTrustDialogAccepted"], json!(true));
    }

    #[test]
    fn revoke_uses_the_recorded_key_even_when_the_path_now_resolves_elsewhere() {
        let f = Fixture::new();
        f.write_store(f.trusted_source());
        assert!(matches!(f.seed(), Ok(SeedOutcome::Seeded(_))));
        // The worktree is gone and a symlink at the same path now resolves elsewhere;
        // revocation must still remove the exact recorded key, not the new resolution.
        fs::remove_dir_all(&f.worktree).unwrap();
        let elsewhere = f.root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &f.worktree).unwrap();

        revoke_seeded(&f.store, &f.trust_file, &f.worktree).unwrap();
        let stored = f.read();
        assert!(stored["projects"].get(f.worktree_key()).is_none(), "{stored}");
        assert_eq!(stored["projects"][f.source_key()]["hasTrustDialogAccepted"], json!(true));
    }
}

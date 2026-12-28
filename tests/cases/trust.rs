use super::*;
use serde_json::Map;
use std::os::unix::fs::PermissionsExt;

/// A Claude stub whose `agents` listing takes the worker cwd from the published
/// run.json, so managed-worktree launches confirm identity against the worktree.
fn claude_worktree_stub(f: &Fixture) {
    f.executable(
        &f.bin.join("claude"),
        r#"case "$1" in
--bg)
  if test -f "$HERDER_SKILLS_DIR/trust"; then echo 'Workspace not trusted. Accept trust.'; exit 1; fi
  echo 'backgrounded · abc123 · worker';;
agents)
  set -- "$HERDER_STATE_DIR"/runs/*/run.json
  repo=$(perl -MJSON::PP -0777 -ne 'print decode_json($_)->{repo}' "$1")
  if test -f "$HERDER_SKILLS_DIR/settled"; then
    printf '[{"id":"abc123","kind":"background","sessionId":"native-session","cwd":"%s","status":"idle","state":"done"}]\n' "$repo"
  else
    printf '[{"id":"abc123","kind":"background","sessionId":"native-session","cwd":"%s","status":"busy","state":"working"}]\n' "$repo"
  fi;;
stop) exit 0;;
*) exit 90;;
esac"#,
    );
}

fn trust_file(f: &Fixture, profile: Option<&Path>) -> PathBuf {
    match profile {
        Some(dir) => dir.join(".claude.json"),
        None => f.root.join("fixture-home").join(".claude.json"),
    }
}

fn write_trust(f: &Fixture, profile: Option<&Path>, projects: Value) -> PathBuf {
    let file = trust_file(f, profile);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut store = Map::new();
    store.insert("projects".into(), projects);
    store.insert("unknownTop".into(), json!({ "keep": [1, 2] }));
    fs::write(&file, Value::Object(store).to_string()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    file
}

fn trusted_source(f: &Fixture) -> Value {
    let mut projects = Map::new();
    let repo = fs::canonicalize(&f.repo).unwrap();
    projects.insert(repo.to_str().unwrap().into(), json!({ "hasTrustDialogAccepted": true, "allowedTools": ["Bash"] }));
    Value::Object(projects)
}

fn read_trust(file: &Path) -> Value {
    serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
}

fn worktree_key(record: &Value) -> String {
    let worktree = PathBuf::from(record["repo"].as_str().unwrap());
    fs::canonicalize(&worktree).unwrap().to_str().unwrap().to_owned()
}

#[test]
fn claude_worktree_inherits_trust_from_trusted_source_repo() {
    let f = Fixture::new();
    claude_worktree_stub(&f);
    let file = write_trust(&f, None, trusted_source(&f));
    let before = fs::read(&file).unwrap();

    let dispatched = f.dispatch("claude", &["--worktree"], 0);
    let id = dispatched["data"]["run_id"].as_str().unwrap();
    let record = f.record(id);
    let worktree = PathBuf::from(record["repo"].as_str().unwrap());
    assert!(worktree.starts_with(f.state.join("worktrees")), "{}", worktree.display());
    assert_eq!(record["claude_trust_file"], json!(file));
    assert_eq!(record["source_repo"], json!(f.repo));
    assert_eq!(record["worktree_managed"], json!(true));

    let stored = read_trust(&file);
    assert_eq!(stored["projects"][worktree_key(&record)], json!({ "hasTrustDialogAccepted": true }));
    let repo = fs::canonicalize(&f.repo).unwrap();
    assert_eq!(stored["projects"][repo.to_str().unwrap()]["allowedTools"], json!(["Bash"]));
    assert_eq!(stored["unknownTop"], json!({ "keep": [1, 2] }));
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_ne!(fs::read(&file).unwrap(), before);
}

#[test]
fn claude_worktree_inherits_trust_under_a_custom_profile() {
    let f = Fixture::new();
    claude_worktree_stub(&f);
    let profile = f.root.join("profile");
    let file = write_trust(&f, Some(&profile), trusted_source(&f));

    let dispatched = f.dispatch("claude", &["--worktree", "--profile", profile.to_str().unwrap()], 0);
    let id = dispatched["data"]["run_id"].as_str().unwrap();
    let record = f.record(id);
    assert_eq!(record["claude_trust_file"], json!(file));
    assert_eq!(read_trust(&file)["projects"][worktree_key(&record)], json!({ "hasTrustDialogAccepted": true }));
    // The default-profile store is untouched.
    assert!(!trust_file(&f, None).exists());
}

#[test]
fn herder_clean_revokes_seeded_trust_without_touching_the_source_repo() {
    let f = Fixture::new();
    claude_worktree_stub(&f);
    let file = write_trust(&f, None, trusted_source(&f));
    let dispatched = f.dispatch("claude", &["--worktree"], 0);
    let id = dispatched["data"]["run_id"].as_str().unwrap().to_owned();
    let record = f.record(&id);
    let worktree = PathBuf::from(record["repo"].as_str().unwrap());
    let worktree_key = worktree_key(&record);
    let repo = fs::canonicalize(&f.repo).unwrap();
    let repo_key = repo.to_str().unwrap();

    // Clean refuses while the worker runs.
    let active = f.call(&["clean", &id], 2);
    assert!(active["data"]["message"].as_str().unwrap().contains("cannot clean worktree"), "{active}");
    assert!(read_trust(&file)["projects"].get(&worktree_key).is_some());

    fs::write(f.skills.join("settled"), "").unwrap();
    let cleaned = f.call(&["clean", &id], 0);
    assert_eq!(cleaned["data"]["run"]["worktree_managed"], json!(false));
    assert!(!worktree.exists());
    let stored = read_trust(&file);
    assert!(stored["projects"].get(&worktree_key).is_none(), "{stored}");
    assert_eq!(stored["projects"][repo_key]["hasTrustDialogAccepted"], json!(true));
    assert_eq!(stored["projects"][repo_key]["allowedTools"], json!(["Bash"]));
    assert_eq!(stored["unknownTop"], json!({ "keep": [1, 2] }));
    assert!(f.record(&id).get("claude_trust_file").is_none());

    // A second clean is idempotent and changes nothing.
    let before = fs::read(&file).unwrap();
    f.call(&["clean", &id], 0);
    assert_eq!(fs::read(&file).unwrap(), before);
}

#[test]
fn launch_failure_revokes_seeded_trust_and_remediation_names_the_source_repo() {
    let f = Fixture::new();
    claude_worktree_stub(&f);
    let file = write_trust(&f, None, trusted_source(&f));
    fs::write(f.skills.join("trust"), "").unwrap();

    let dispatched = f.dispatch("claude", &["--worktree"], 1);
    let id = dispatched["data"]["run_id"].as_str().unwrap();
    let record = f.record(id);
    assert_eq!(record["launch"]["state"], json!("failed"));
    let remediation = record["launch"]["error"]["remediation"].as_str().unwrap();
    assert!(remediation.contains(f.repo.to_str().unwrap()), "{remediation}");
    assert!(!remediation.contains("worktrees"), "{remediation}");
    assert_eq!(record["worktree_managed"], json!(false));
    assert!(record.get("claude_trust_file").is_none());
    assert!(!f.state.join("worktrees").join(id).exists());

    // The rollback revoked exactly the seeded key; the source entry survives.
    let stored = read_trust(&file);
    assert_eq!(stored["projects"].as_object().unwrap().len(), 1, "{stored}");
    let repo = fs::canonicalize(&f.repo).unwrap();
    assert_eq!(stored["projects"][repo.to_str().unwrap()]["hasTrustDialogAccepted"], json!(true));
}

#[test]
fn untrusted_source_repo_fails_closed_and_remediation_names_the_source_repo() {
    for launch_fails in [false, true] {
        let f = Fixture::new();
        claude_worktree_stub(&f);
        let mut projects = Map::new();
        let repo = fs::canonicalize(&f.repo).unwrap();
        projects.insert(repo.to_str().unwrap().into(), json!({ "hasTrustDialogAccepted": false }));
        let file = write_trust(&f, None, Value::Object(projects));
        let before = fs::read(&file).unwrap();
        if launch_fails {
            fs::write(f.skills.join("trust"), "").unwrap();
        }

        let dispatched = f.dispatch("claude", &["--worktree"], if launch_fails { 1 } else { 0 });
        let id = dispatched["data"]["run_id"].as_str().unwrap();
        let record = f.record(id);
        assert!(record.get("claude_trust_file").is_none(), "{record}");
        assert_eq!(fs::read(&file).unwrap(), before, "fail-closed seeding must not touch the store");
        if launch_fails {
            assert_eq!(record["launch"]["state"], json!("failed"));
            let remediation = record["launch"]["error"]["remediation"].as_str().unwrap();
            assert!(remediation.contains(f.repo.to_str().unwrap()), "{remediation}");
            assert!(!remediation.contains("worktrees"), "{remediation}");
        }
    }
}

#[test]
fn no_inherit_trust_skips_seeding_and_validates_cleanly() {
    let f = Fixture::new();
    claude_worktree_stub(&f);
    let file = write_trust(&f, None, trusted_source(&f));
    let before = fs::read(&file).unwrap();

    let dispatched = f.dispatch("claude", &["--worktree", "--no-inherit-trust"], 0);
    let id = dispatched["data"]["run_id"].as_str().unwrap();
    let record = f.record(id);
    assert!(record.get("claude_trust_file").is_none(), "{record}");
    assert_eq!(fs::read(&file).unwrap(), before, "--no-inherit-trust must not seed");

    // The flag requires --worktree and a Claude arm.
    let rejected = f.dispatch("claude", &["--no-inherit-trust"], 2);
    assert!(rejected["error"].as_str().unwrap().contains("--worktree"), "{rejected}");
    let rejected = f.dispatch("codex", &["--worktree", "--no-inherit-trust"], 2);
    assert_eq!(rejected["data"]["message"], json!("--no-inherit-trust applies only to Claude"));
}

#[test]
fn clean_retries_a_failed_revocation_and_never_reports_it_as_done() {
    let f = Fixture::new();
    claude_worktree_stub(&f);
    let file = write_trust(&f, None, trusted_source(&f));
    let dispatched = f.dispatch("claude", &["--worktree"], 0);
    let id = dispatched["data"]["run_id"].as_str().unwrap().to_owned();
    let record = f.record(&id);
    let worktree_key = worktree_key(&record);
    let repo_key = fs::canonicalize(&f.repo).unwrap().to_str().unwrap().to_owned();
    fs::write(f.skills.join("settled"), "").unwrap();

    // A malformed store makes revocation fail after the worktree removal committed.
    fs::write(&file, "not json").unwrap();
    let failed = f.call(&["clean", &id], 1);
    assert!(failed["error"].as_str().unwrap().contains("parse"), "{failed}");
    let record = f.record(&id);
    assert_eq!(record["worktree_managed"], json!(false));
    assert_eq!(record["claude_trust_file"], json!(file));
    assert!(!PathBuf::from(record["repo"].as_str().unwrap()).exists());

    // Restoring the store lets a second clean retry the revocation to completion.
    let mut projects = trusted_source(&f);
    projects.as_object_mut().unwrap().insert(worktree_key.clone(), json!({ "hasTrustDialogAccepted": true }));
    write_trust(&f, None, projects);
    let cleaned = f.call(&["clean", &id], 0);
    assert_eq!(cleaned["data"]["run"]["worktree_managed"], json!(false));
    let stored = read_trust(&file);
    assert!(stored["projects"].get(&worktree_key).is_none(), "{stored}");
    assert_eq!(stored["projects"][repo_key.as_str()]["hasTrustDialogAccepted"], json!(true));
    assert_eq!(stored["projects"][repo_key.as_str()]["allowedTools"], json!(["Bash"]));
    assert_eq!(stored["unknownTop"], json!({ "keep": [1, 2] }));
    assert!(f.record(&id).get("claude_trust_file").is_none());

    // A third clean is a no-op again.
    let before = fs::read(&file).unwrap();
    f.call(&["clean", &id], 0);
    assert_eq!(fs::read(&file).unwrap(), before);
}

use crate::{
    domain::{Check, FreshVerification, Run, StagedState, Verdict, Verification},
    process::{self, Script},
    store::{RunId, Store, timestamp},
};
use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::Metadata,
    io::ErrorKind,
    os::unix::fs::{DirEntryExt, MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

const SCOPE_CHECK: &str = "baseline scope";
const EVIDENCE_CHECK: &str = "collect_evidence.sh";
const SYMLINK_PREFIX: &str = "symlink:";

fn path_listing(output: &[u8]) -> Result<&str> {
    std::str::from_utf8(output).map_err(|_| {
        let path = output.split(|&byte| byte == 0).find(|field| std::str::from_utf8(field).is_err()).unwrap_or(output);
        anyhow::anyhow!("herder cannot represent Git path {:?}: invalid UTF-8", String::from_utf8_lossy(path))
    })
}

/// The user commands of a stored verification, by position: the writer stores the scope row,
/// then the collector, then user commands. Older records can omit the collector, and the first
/// format had no scope row, so each built-in row is recognized only in its own position. In a
/// record without a collector, a user command named like the collector in the second row is
/// indistinguishable from it and is treated as built-in.
fn user_checks(verification: &Verification) -> &[Check] {
    let after_scope = match verification.checks.as_slice() {
        [scope, rest @ ..] if scope.command == SCOPE_CHECK => rest,
        all => all,
    };
    match after_scope {
        [collector, user_checks @ ..] if collector.command == EVIDENCE_CHECK => user_checks,
        _ => after_scope,
    }
}

pub fn run(
    run: &mut Run,
    paths: Vec<String>,
    mut commands: Vec<String>,
    baseline: Option<String>,
    store: &Store,
    id: &RunId,
    deadline: Option<Instant>,
) -> Result<FreshVerification> {
    let mut reused_from = None;
    if deadline.is_none() && commands.is_empty() {
        if let Some(previous) = run.verifications.iter().rfind(|v| !user_checks(v).is_empty()) {
            commands.extend(user_checks(previous).iter().map(|check| check.command.clone()));
            reused_from = Some(run.id.clone());
        } else if let Some(goal) = &run.goal
            && let Some((source, previous)) = store
                .runs()?
                .into_iter()
                .flatten()
                .filter_map(|id| store.load(&id).ok())
                .filter(|other| other.id != run.id && other.goal.as_ref() == Some(goal) && other.repo == run.repo)
                .filter_map(|other| {
                    other.verifications.into_iter().rfind(|v| !user_checks(v).is_empty()).map(|v| (other.id, v))
                })
                .max_by(|(a_id, a), (b_id, b)| (&a.timestamp, a_id).cmp(&(&b.timestamp, b_id)))
        {
            commands.extend(user_checks(&previous).iter().map(|check| check.command.clone()));
            reused_from = Some(source);
        }
    }
    let transition = baseline
        .as_ref()
        .map(|new| format!("baseline {} -> {new}\n", run.baseline_commit.as_deref().unwrap_or("none")))
        .unwrap_or_default();
    let paths = if paths.is_empty() { &run.authorized_paths } else { &paths };
    let mut evidence = process::script(Script::CollectEvidence);
    evidence.arg(store.dir(id)).arg(&run.repo);
    let jobs = std::iter::once((EVIDENCE_CHECK.into(), evidence)).chain(commands.into_iter().map(|text| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &text]);
        (text, cmd)
    }));
    let mut scope = scope_check(run, paths, baseline.as_deref(), deadline);
    scope.output = transition + &scope.output;
    let mut commands = Vec::new();
    for (command, mut cmd) in jobs {
        cmd.current_dir(&run.repo);
        let result = if let Some(deadline) = deadline {
            ensure!(
                store.load(id)?.launch_attempt() == run.attempt,
                "worker attempt changed before verification ended"
            );
            process::bounded_output(&mut cmd, deadline).map(|(status, stdout, stderr)| match status {
                Some(status) => (status.code(), stdout + &stderr),
                None => (None, "command timed out".into()),
            })
        } else {
            process::output(&mut cmd)
        };
        let (exit_code, output) = result.unwrap_or_else(|e| (None, format!("{e:#}")));
        commands.push(Check { command, exit_code, output });
    }
    let checks = std::iter::once(&scope).chain(&commands);
    let verdict = if checks.clone().all(|c| c.exit_code == Some(0)) { Verdict::Pass } else { Verdict::Fail };
    let attempt = run.attempt;
    let verification = Verification { verdict, checks: checks.cloned().collect(), timestamp: timestamp(), attempt };
    let locked = store.lock_until(id, deadline)?;
    let mut current = locked.load()?;
    if let Some(deadline) = deadline {
        ensure!(current.launch_attempt() == attempt, "worker attempt changed before verification ended");
        ensure!(matches!(verdict, Verdict::Fail) || Instant::now() < deadline, "verification deadline elapsed");
    }
    if baseline.is_some() {
        current.baseline_commit = baseline;
    }
    current.verifications.push(verification);
    locked.save(&current)?;
    *run = current;
    Ok(FreshVerification { verdict, scope, commands, attempt, reused_from })
}

pub fn scope_check(run: &Run, paths: &[String], baseline: Option<&str>, deadline: Option<Instant>) -> Check {
    let scope = (|| -> Result<String> {
        let baseline = baseline
            .or(run.baseline_commit.as_deref())
            .ok_or_else(|| anyhow::anyhow!("no dispatch baseline; scope cannot be verified"))?;
        let mut dirty = dirty_paths(&run.repo, deadline)?;
        let listing = process::checked_bytes_until(
            Command::new("git").current_dir(&run.repo).args([
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                baseline,
                "HEAD",
                "--",
            ]),
            deadline,
        )?;
        // Committing or staging a draft changes the checkout even if its bytes still match.
        let mut changed: BTreeSet<_> = path_listing(&listing)?.split_terminator('\0').map(str::to_owned).collect();
        if let Some(snapshot) = &run.dispatch_staged {
            for (path, state) in staged_states(&run.repo, "HEAD", snapshot.keys(), deadline)? {
                if snapshot.get(&path) != Some(&state) {
                    changed.insert(path);
                }
            }
        }
        // A restored edit or a deleted untracked file disappears from Git's current listings.
        let links = RecordedLinks::new(run);
        let mut pre_existing = Vec::new();
        for (path, hash) in &run.dispatch_dirty {
            if changed.contains(path) {
                continue;
            }
            // Older snapshots also hashed files reached through a recorded parent link.
            // Like the current checkout, the saved checkout ends at that link.
            let hash = hash.as_ref().filter(|_| !links.contains_parent(path));
            let unchanged = match checkout_entry(&run.repo, path, deadline)? {
                CheckoutEntry::Missing => hash.is_none(),
                CheckoutEntry::File(current) => hash == Some(&current),
                CheckoutEntry::Unsupported(_) => false,
            };
            if unchanged && run.dispatch_staged.as_ref().is_none_or(|staged| staged.contains_key(path)) {
                dirty.remove(path);
                pre_existing.push(path);
            } else {
                changed.insert(path.clone());
            }
        }
        changed.extend(dirty);
        let violations: Vec<_> = changed.iter().filter(|f| !paths.iter().any(|p| under_prefix(f, p))).collect();
        let allowed = if paths.is_empty() {
            "none".to_owned()
        } else {
            paths.iter().map(|path| path.escape_debug().to_string()).collect::<Vec<_>>().join(", ")
        };
        let listed = changed.iter().map(|path| path.escape_debug().to_string()).collect::<Vec<_>>().join(", ");
        let unchanged = pre_existing.iter().map(|path| path.escape_debug().to_string()).collect::<Vec<_>>().join(", ");
        let short_baseline: String = baseline.chars().take(7).collect();
        let details = format!(
            "Changed files: {}.\nPre-existing and unchanged: {}.",
            if listed.is_empty() { "none" } else { &listed },
            if unchanged.is_empty() { "none" } else { &unchanged }
        );
        anyhow::ensure!(
            violations.is_empty(),
            "{} changed outside allowed paths ({allowed}) since {short_baseline}.\n{details}",
            violations.iter().map(|path| path.escape_debug().to_string()).collect::<Vec<_>>().join(", ")
        );
        ensure!(
            paths.is_empty() || !changed.is_empty(),
            "no new changes under allowed paths ({allowed}) since {short_baseline}.\n{details}"
        );
        Ok(format!("Allowed paths: {allowed}. Baseline: {short_baseline}.\n{details}"))
    })();
    let (exit_code, output) = match scope {
        Ok(output) => (0, output),
        Err(error) => (1, format!("{error:#}")),
    };
    Check { command: SCOPE_CHECK.into(), exit_code: Some(exit_code), output }
}

pub fn under_prefix(path: &str, prefix: &str) -> bool {
    let prefix = Path::new(prefix);
    Path::new(path).starts_with(prefix.strip_prefix(".").unwrap_or(prefix))
}

pub fn dirty_paths(repo: &Path, deadline: Option<Instant>) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    for args in [
        vec!["diff", "--name-only", "--no-renames", "-z", "HEAD", "--"],
        vec!["diff", "--cached", "--name-only", "--no-renames", "-z", "HEAD", "--"],
        vec!["ls-files", "--others", "--exclude-standard", "-z"],
    ] {
        let listing = process::checked_bytes_until(Command::new("git").current_dir(repo).args(args), deadline)?;
        files.extend(path_listing(&listing)?.split('\0').filter(|s| !s.is_empty()).map(str::to_owned));
    }
    Ok(files)
}

struct RecordedLinks<'a> {
    repo: &'a Path,
    paths: BTreeSet<&'a Path>,
    entries: BTreeSet<ParentIdentity>,
}

impl<'a> RecordedLinks<'a> {
    fn new(run: &'a Run) -> Self {
        let mut links = Self { repo: &run.repo, paths: BTreeSet::new(), entries: BTreeSet::new() };
        for (path, hash) in &run.dispatch_dirty {
            if hash.as_deref().is_some_and(|h| h.starts_with(SYMLINK_PREFIX)) {
                links.paths.insert(Path::new(path));
                links.entries.extend(parent_identity(&run.repo, Path::new(path)));
            }
        }
        links
    }

    fn contains_parent(&self, path: &str) -> bool {
        Path::new(path).ancestors().skip(1).any(|parent| {
            self.paths.contains(parent)
                || (!self.entries.is_empty()
                    && parent_identity(self.repo, parent).is_some_and(|id| self.entries.contains(&id)))
        })
    }
}

// Git can spell a tracked parent and an untracked link differently. Compare
// the directory entry itself, even when a directory has replaced the link.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ParentIdentity {
    Inode(u64, u64),
    DirectoryEntry(PathBuf),
}

fn parent_identity(repo: &Path, path: &Path) -> Option<ParentIdentity> {
    let meta = checkout_metadata(repo, path).ok()??;
    if meta.is_dir() || (meta.is_symlink() && meta.nlink() == 1) {
        return Some(ParentIdentity::Inode(meta.dev(), meta.ino()));
    }
    if !meta.is_symlink() {
        return None;
    }

    // Hard links share an inode. Resolve the name within this directory
    // without following the link. Ambiguous aliases cannot prove a match.
    let dir = repo.join(path.parent()?).canonicalize().ok()?;
    let name = path.file_name()?;
    let mut candidates = Vec::new();
    for entry in dir.read_dir().ok()? {
        let entry = entry.ok()?;
        if entry.ino() == meta.ino() {
            let candidate = entry.file_name();
            if candidate == name {
                return Some(ParentIdentity::DirectoryEntry(entry.path()));
            }
            candidates.push(candidate);
        }
    }
    if candidates.len() > 1 {
        // Filesystems can normalize Unicode independently of case. Without
        // an exact spelling, ASCII folding is conclusive only for ASCII names.
        if !name.is_ascii() || candidates.iter().any(|candidate| !candidate.is_ascii()) {
            return None;
        }
        candidates.retain(|candidate| candidate.eq_ignore_ascii_case(name));
    }
    match candidates.as_slice() {
        [only] => Some(ParentIdentity::DirectoryEntry(dir.join(only))),
        _ => None,
    }
}

pub fn content_hash(repo: &Path, path: &str, deadline: Option<Instant>) -> Result<Option<String>> {
    match checkout_entry(repo, path, deadline)? {
        CheckoutEntry::Missing => Ok(None),
        CheckoutEntry::File(hash) => Ok(Some(hash)),
        CheckoutEntry::Unsupported(reason) => Err(reason),
    }
}

enum CheckoutEntry {
    Missing,
    File(String),
    // Dispatch cannot save this entry, so it cannot equal any saved snapshot.
    Unsupported(anyhow::Error),
}

fn checkout_metadata(repo: &Path, path: &Path) -> Result<Option<Metadata>> {
    // Git records a symlink itself, never files reached through it.
    let mut entry = repo.to_path_buf();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        entry.push(part);
        let meta = match entry.symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if parts.peek().is_none() {
            return Ok(Some(meta));
        }
        if !meta.is_dir() {
            return Ok(None);
        }
    }
    Ok(None)
}

fn checkout_entry(repo: &Path, path: &str, deadline: Option<Instant>) -> Result<CheckoutEntry> {
    let Some(meta) = checkout_metadata(repo, Path::new(path))? else {
        return Ok(CheckoutEntry::Missing);
    };
    if meta.is_symlink() {
        let target = std::fs::read_link(repo.join(path))?;
        let Some(target) = target.to_str() else {
            return Ok(CheckoutEntry::Unsupported(anyhow::anyhow!(
                "herder cannot represent symlink target {:?} for {path:?}: invalid UTF-8",
                target.to_string_lossy()
            )));
        };
        return Ok(CheckoutEntry::File(format!("{SYMLINK_PREFIX}{target}")));
    } else if meta.is_file() {
        let hash = process::checked_until(
            Command::new("git").current_dir(repo).args(["hash-object", "--no-filters", "--", path]),
            deadline,
        )?;
        return Ok(CheckoutEntry::File(hash.trim().to_owned()));
    }
    Ok(CheckoutEntry::Unsupported(anyhow::anyhow!("cannot snapshot {path:?}: expected a file or symlink")))
}

pub fn staged_states<'a>(
    repo: &Path,
    head: &str,
    paths: impl Iterator<Item = &'a String>,
    deadline: Option<Instant>,
) -> Result<BTreeMap<String, StagedState>> {
    let mut states: BTreeMap<_, _> = paths.map(|path| (path.clone(), StagedState::MatchesHead)).collect();
    if states.is_empty() {
        return Ok(states);
    }
    let changed = process::checked_bytes_until(
        Command::new("git").current_dir(repo).args([
            "diff-index",
            "--cached",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "--ignore-submodules=none",
            "--ita-invisible-in-index",
            "-z",
            head,
            "--",
        ]),
        deadline,
    )?;
    let mut fields = path_listing(&changed)?.split_terminator('\0');
    let mut unmerged = BTreeMap::new();
    for (header, path) in std::iter::from_fn(|| fields.next().zip(fields.next())) {
        let Some(state) = states.get_mut(path) else { continue };
        // Raw headers list the old and new modes, the old and new object IDs, then the status.
        let mut columns = header.split_ascii_whitespace();
        let (Some(mode), Some(object), Some(status)) = (columns.nth(1), columns.nth(1), columns.next()) else {
            anyhow::bail!("invalid raw diff-index header: {header:?}");
        };
        match status {
            "U" => {
                unmerged.insert(path, Vec::new());
            }
            "D" => *state = StagedState::IndexEntries(Vec::new()),
            _ => *state = StagedState::IndexEntries(vec![format!("{mode} {object} 0")]),
        }
    }
    if !unmerged.is_empty() {
        let entries = process::checked_bytes_until(
            Command::new("git").current_dir(repo).args(["ls-files", "--unmerged", "-z"]),
            deadline,
        )?;
        for record in entries.split(|&byte| byte == 0) {
            let mut fields = record.splitn(2, |&byte| byte == b'\t');
            let (Some(entry), Some(path)) = (fields.next(), fields.next()) else { continue };
            let path = path_listing(path)?;
            if let Some(entries) = unmerged.get_mut(path) {
                entries.push(String::from_utf8_lossy(entry).into_owned());
            }
        }
    }
    for (path, entries) in unmerged {
        states.insert(path.to_owned(), StagedState::IndexEntries(entries));
    }
    Ok(states)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{ffi::OsStrExt, fs::symlink};

    #[test]
    fn path_listing_rejects_invalid_utf8() {
        let error = path_listing(b"valid.txt\0bad-\xff.txt\0").unwrap_err();
        assert_eq!(error.to_string(), "herder cannot represent Git path \"bad-�.txt\": invalid UTF-8");
    }

    #[test]
    fn path_listing_rejects_names_that_collide_under_lossy_decoding() {
        let listing = b"bad-\xff.txt\0bad-\xfe.txt\0";
        assert_eq!(String::from_utf8_lossy(listing), "bad-�.txt\0bad-�.txt\0");
        assert!(path_listing(listing).is_err());
    }

    #[test]
    fn path_listing_preserves_literal_replacement_character() {
        let listing = "valid.txt\0local-�.txt\0";
        assert_eq!(path_listing(listing.as_bytes()).unwrap(), listing);
    }

    #[test]
    fn content_hash_rejects_invalid_utf8_symlink_target() {
        let repo = tempfile::tempdir().unwrap();
        symlink(std::ffi::OsStr::from_bytes(b"target-\xff"), repo.path().join("link")).unwrap();
        let error = content_hash(repo.path(), "link", None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "herder cannot represent symlink target \"target-�\" for \"link\": invalid UTF-8"
        );
    }
}

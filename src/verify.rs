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

pub const DEFAULT_IGNORE_GLOBS: &[&str] =
    &["**/__pycache__/**", "__pycache__/**", "**/.pytest_cache/**", ".pytest_cache/**", "**/.DS_Store", ".DS_Store"];

#[derive(Clone, Debug, Default)]
pub struct ScopeIgnores {
    patterns: Vec<String>,
}

impl ScopeIgnores {
    pub fn none() -> Self {
        Self { patterns: Vec::new() }
    }

    pub fn new(extra: &[String], no_default_ignores: bool) -> std::result::Result<Self, String> {
        for pattern in extra {
            validate_ignore_glob(pattern)?;
        }
        let mut patterns = Vec::new();
        if !no_default_ignores {
            patterns.extend(DEFAULT_IGNORE_GLOBS.iter().map(|s| (*s).to_owned()));
        }
        patterns.extend(extra.iter().cloned());
        Ok(Self { patterns })
    }

    pub fn matches(&self, path: &str) -> bool {
        self.patterns.iter().any(|pattern| glob_match(pattern, path))
    }
}

pub fn validate_ignore_glob(pattern: &str) -> std::result::Result<(), String> {
    if pattern.is_empty() {
        return Err("--ignore-glob cannot be empty".into());
    }
    if pattern.contains('\0') {
        return Err("--ignore-glob cannot contain NUL bytes".into());
    }
    if pattern.split('/').any(|segment| segment == ".git") {
        return Err("--ignore-glob cannot target .git".into());
    }
    Ok(())
}

pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    let (p_len, s_len) = (pat.len(), segs.len());
    let mut dp = vec![vec![false; s_len + 1]; p_len + 1];
    dp[p_len][s_len] = true;
    for pi in (0..p_len).rev() {
        if pat[pi] == "**" {
            let is_trailing = pi + 1 == p_len;
            for si in (0..=s_len).rev() {
                let zero = !is_trailing && dp[pi + 1][si];
                let more = si < s_len && (dp[pi][si + 1] || dp[pi + 1][si + 1]);
                dp[pi][si] = zero || more;
            }
        } else {
            for si in 0..s_len {
                if match_segment(pat[pi], segs[si]) {
                    dp[pi][si] = dp[pi + 1][si + 1];
                }
            }
        }
    }
    dp[0][0]
}

fn match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub struct DirtyPaths {
    pub tracked: BTreeSet<String>,
    pub untracked: BTreeSet<String>,
}

impl DirtyPaths {
    pub fn all(&self) -> BTreeSet<String> {
        self.tracked.union(&self.untracked).cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tracked.is_empty() && self.untracked.is_empty()
    }
}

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

#[allow(clippy::too_many_arguments)]
pub fn run(
    run: &mut Run,
    paths: Vec<String>,
    mut commands: Vec<String>,
    baseline: Option<String>,
    ignores: &ScopeIgnores,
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
                .filter(|other| {
                    other.id != run.id
                        && other.goal.as_ref() == Some(goal)
                        && (other.repo == run.repo
                            || (run.worktree.source_repo().is_some()
                                && other.worktree.source_repo() == run.worktree.source_repo()))
                })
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
        cmd.env("PYTHONDONTWRITEBYTECODE", "1").args(["-c", &text]);
        (text, cmd)
    }));
    let mut scope = scope_check(run, paths, baseline.as_deref(), deadline, ignores);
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

pub fn scope_check(
    run: &Run,
    paths: &[String],
    baseline: Option<&str>,
    deadline: Option<Instant>,
    ignores: &ScopeIgnores,
) -> Check {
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
                dirty.tracked.remove(path);
                dirty.untracked.remove(path);
                pre_existing.push(path);
            } else {
                changed.insert(path.clone());
            }
        }
        // Security invariant: ignore globs apply ONLY to untracked files, never tracked or committed diffs.
        changed.extend(dirty.tracked);
        let mut ignored_artifacts = Vec::new();
        for path in dirty.untracked {
            if !changed.contains(&path) && ignores.matches(&path) {
                ignored_artifacts.push(path);
            } else {
                changed.insert(path);
            }
        }
        let violations: Vec<_> = changed.iter().filter(|f| !paths.iter().any(|p| under_prefix(f, p))).collect();
        let allowed = if paths.is_empty() {
            "none".to_owned()
        } else {
            paths.iter().map(|path| path.escape_debug().to_string()).collect::<Vec<_>>().join(", ")
        };
        let listed = changed.iter().map(|path| path.escape_debug().to_string()).collect::<Vec<_>>().join(", ");
        let unchanged = pre_existing.iter().map(|path| path.escape_debug().to_string()).collect::<Vec<_>>().join(", ");
        let short_baseline: String = baseline.chars().take(7).collect();
        let mut details = format!(
            "Changed files: {}.\nPre-existing and unchanged: {}.",
            if listed.is_empty() { "none" } else { &listed },
            if unchanged.is_empty() { "none" } else { &unchanged }
        );
        if !ignored_artifacts.is_empty() {
            let ignored =
                ignored_artifacts.iter().map(|path| path.escape_debug().to_string()).collect::<Vec<_>>().join(", ");
            details.push_str(&format!("\nIgnored untracked artifacts: {ignored}."));
        }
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

pub fn dirty_paths(repo: &Path, deadline: Option<Instant>) -> Result<DirtyPaths> {
    let mut tracked = BTreeSet::new();
    for args in [
        vec!["diff", "--name-only", "--no-renames", "-z", "HEAD", "--"],
        vec!["diff", "--cached", "--name-only", "--no-renames", "-z", "HEAD", "--"],
    ] {
        let listing = process::checked_bytes_until(Command::new("git").current_dir(repo).args(args), deadline)?;
        tracked.extend(path_listing(&listing)?.split('\0').filter(|s| !s.is_empty()).map(str::to_owned));
    }
    let listing = process::checked_bytes_until(
        Command::new("git").current_dir(repo).args(["ls-files", "--others", "--exclude-standard", "-z"]),
        deadline,
    )?;
    let untracked = path_listing(&listing)?.split('\0').filter(|s| !s.is_empty()).map(str::to_owned).collect();
    Ok(DirtyPaths { tracked, untracked })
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

    #[test]
    fn glob_match_handles_double_star_single_star_and_question_mark() {
        assert!(glob_match("**/__pycache__/**", "a/b/__pycache__/x.pyc"));
        assert!(glob_match("**/__pycache__/**", "__pycache__/x.pyc"));
        assert!(glob_match("**/__pycache__/**", "a/__pycache__/nested/y.pyc"));
        assert!(!glob_match("__pycache__/**", "__pycache__"));
        assert!(glob_match("__pycache__/**", "__pycache__/x.pyc"));
        assert!(glob_match("**/.DS_Store", ".DS_Store"));
        assert!(glob_match("**/.DS_Store", "sub/dir/.DS_Store"));
        assert!(!glob_match("**/.DS_Store", "sub/.DS_Store.bak"));
        assert!(glob_match("*.tmp", "scratch.tmp"));
        assert!(!glob_match("*.tmp", "dir/scratch.tmp"));
        assert!(glob_match("a/**/b", "a/b"));
        assert!(glob_match("a/**/b", "a/x/y/b"));
        assert!(glob_match("file?.txt", "file1.txt"));
        assert!(!glob_match("file?.txt", "file12.txt"));
        assert!(glob_match("**", "any/path/here.txt"));
    }

    #[test]
    fn validate_ignore_glob_rejects_empty_nul_and_git_patterns() {
        assert!(validate_ignore_glob("").is_err());
        assert!(validate_ignore_glob("foo\0bar").is_err());
        assert!(validate_ignore_glob(".git").is_err());
        assert!(validate_ignore_glob(".git/**").is_err());
        assert!(validate_ignore_glob("**/.git/**").is_err());
        assert!(validate_ignore_glob("sub/.git/config").is_err());
        assert!(validate_ignore_glob("*.tmp").is_ok());
        assert!(validate_ignore_glob("**/.gitignore").is_ok());
    }

    fn init_git_repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(dir.path())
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
        std::fs::write(dir.path().join(".DS_Store"), "tracked ds store\n").unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "baseline"]);
        let head = git(&["rev-parse", "HEAD"]);
        (dir, head)
    }

    fn test_run(repo: &Path, baseline: &str) -> Run {
        serde_json::from_value(serde_json::json!({
            "id": "20261216-000000-0001",
            "mode": "direct",
            "name": "worker",
            "repo": repo,
            "baseline_commit": baseline,
            "brief": repo.join("brief.md"),
            "launch": {"state": "starting", "target": {"executor": "codex"}},
            "attempt": 1,
            "authorized_paths": ["src/"],
            "verifications": [],
            "created_at": "2026-12-16T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn scope_check_ignores_untracked_pycache_by_default_and_reports_them() {
        let (dir, head) = init_git_repo();
        let run = test_run(dir.path(), &head);
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn a() { 1; }\n").unwrap();
        std::fs::create_dir_all(dir.path().join("pkg/__pycache__")).unwrap();
        std::fs::write(dir.path().join("pkg/__pycache__/mod.cpython-312.pyc"), b"pyc").unwrap();
        std::fs::create_dir_all(dir.path().join(".pytest_cache/v/cache")).unwrap();
        std::fs::write(dir.path().join(".pytest_cache/v/cache/nodeids"), b"[]").unwrap();

        let default_ignores = ScopeIgnores::new(&[], false).unwrap();
        let check = scope_check(&run, &["src/".into()], None, None, &default_ignores);
        assert_eq!(check.exit_code, Some(0), "{}", check.output);
        assert!(check.output.contains("Ignored untracked artifacts:"), "{}", check.output);
        assert!(check.output.contains("pkg/__pycache__/mod.cpython-312.pyc"), "{}", check.output);
        assert!(check.output.contains(".pytest_cache/v/cache/nodeids"), "{}", check.output);
    }

    #[test]
    fn scope_check_no_default_ignores_flags_untracked_pycache() {
        let (dir, head) = init_git_repo();
        let run = test_run(dir.path(), &head);
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn a() { 1; }\n").unwrap();
        std::fs::create_dir_all(dir.path().join("pkg/__pycache__")).unwrap();
        std::fs::write(dir.path().join("pkg/__pycache__/mod.cpython-312.pyc"), b"pyc").unwrap();

        let no_ignores = ScopeIgnores::new(&[], true).unwrap();
        let check = scope_check(&run, &["src/".into()], None, None, &no_ignores);
        assert_eq!(check.exit_code, Some(1), "{}", check.output);
        assert!(check.output.contains("pkg/__pycache__/mod.cpython-312.pyc changed outside allowed paths"));
    }

    #[test]
    fn scope_check_never_ignores_tracked_file_matching_ignore_glob() {
        let (dir, head) = init_git_repo();
        let run = test_run(dir.path(), &head);
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn a() { 1; }\n").unwrap();
        // Modify tracked .DS_Store (which matches the default **/.DS_Store and .DS_Store globs).
        std::fs::write(dir.path().join(".DS_Store"), "tampered\n").unwrap();

        let ignores = ScopeIgnores::new(&["**/*.rs".into()], false).unwrap();
        let check = scope_check(&run, &["src/".into()], None, None, &ignores);
        assert_eq!(check.exit_code, Some(1), "{}", check.output);
        assert!(check.output.contains(".DS_Store changed outside allowed paths"), "{}", check.output);
        assert!(!check.output.contains("Ignored untracked artifacts:"), "{}", check.output);

        // Even if untrack-staged (`git rm --cached .DS_Store`) while keeping the file on disk,
        // the tracked deletion MUST still fail scope check.
        let out =
            Command::new("git").current_dir(dir.path()).args(["rm", "--cached", "-q", ".DS_Store"]).output().unwrap();
        assert!(out.status.success());
        let check = scope_check(&run, &["src/".into()], None, None, &ignores);
        assert_eq!(check.exit_code, Some(1), "{}", check.output);
        assert!(check.output.contains(".DS_Store changed outside allowed paths"), "{}", check.output);
        assert!(!check.output.contains("Ignored untracked artifacts:"), "{}", check.output);
    }
}

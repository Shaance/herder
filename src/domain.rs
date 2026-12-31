use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
};

pub const EFFORT_LEVELS: &[&str] = &["off", "low", "medium", "high", "xhigh", "max", "ultra"];
pub const RESUME_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

pub fn validate_request_id(id: &str) -> Result<(), &'static str> {
    if !id.is_empty() && id.len() <= 200 && !id.chars().any(char::is_control) {
        Ok(())
    } else {
        Err("request id must be 1-200 bytes without control characters")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedWorktree {
    pub source_repo: PathBuf,
    pub active: bool,
    /// Trust store holding this worktree's Herder-seeded Claude trust entry; optional
    /// on the wire (old run.json files decode identically) via `WorktreeRecord`'s impls.
    pub claude_trust_file: Option<PathBuf>,
}

/// Flattened `run.json` worktree metadata preserving flat `source_repo` / `worktree_managed` keys
/// while rejecting half-populated or mistyped records instead of silently dropping them to `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeRecord(pub Option<ManagedWorktree>);

impl WorktreeRecord {
    pub fn managed(source_repo: PathBuf) -> Self {
        Self(Some(ManagedWorktree { source_repo, active: true, claude_trust_file: None }))
    }

    pub fn as_ref(&self) -> Option<&ManagedWorktree> {
        self.0.as_ref()
    }

    pub fn source_repo(&self) -> Option<&Path> {
        self.0.as_ref().map(|wt| wt.source_repo.as_path())
    }

    pub fn claude_trust_file(&self) -> Option<&Path> {
        self.0.as_ref()?.claude_trust_file.as_deref()
    }

    pub fn set_claude_trust_file(&mut self, file: Option<PathBuf>) {
        if let Some(wt) = &mut self.0 {
            wt.claude_trust_file = file;
        }
    }

    pub fn mark_removed(&mut self) {
        if let Some(wt) = &mut self.0 {
            wt.active = false;
        }
    }
}

impl Serialize for WorktreeRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match &self.0 {
            None => serializer.serialize_map(Some(0))?.end(),
            Some(wt) => {
                let mut map = serializer.serialize_map(Some(2 + usize::from(wt.claude_trust_file.is_some())))?;
                map.serialize_entry("source_repo", &wt.source_repo)?;
                map.serialize_entry("worktree_managed", &wt.active)?;
                if let Some(file) = &wt.claude_trust_file {
                    map.serialize_entry("claude_trust_file", file)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for WorktreeRecord {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            source_repo: Option<PathBuf>,
            #[serde(default)]
            worktree_managed: Option<bool>,
            #[serde(default)]
            claude_trust_file: Option<PathBuf>,
        }
        let raw = Raw::deserialize(deserializer)?;
        match (raw.source_repo, raw.worktree_managed, raw.claude_trust_file) {
            (None, None, None) => Ok(Self(None)),
            (Some(source_repo), Some(active), claude_trust_file) => {
                Ok(Self(Some(ManagedWorktree { source_repo, active, claude_trust_file })))
            }
            _ => Err(serde::de::Error::custom(
                "run.json worktree metadata must provide both source_repo and worktree_managed",
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Executor {
    Claude,
    Vibe,
    Codex,
    Agy,
}
impl Executor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Vibe => "vibe",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    /// Validate a requested `--effort` level for this executor and reject conflicts with native extra flags.
    pub fn validate_effort(self, level: &str, extra: &[String]) -> Result<(), String> {
        let conflict = match self {
            Self::Vibe => {
                if level == "ultra" {
                    return Err(
                        "Vibe does not support --effort ultra; choose one of off, low, medium, high, xhigh, max".into(),
                    );
                }
                if extra.iter().any(|arg| arg == "--thinking" || arg.starts_with("--thinking=")) {
                    return Err("--effort conflicts with native --thinking arguments after --".into());
                }
                false
            }
            Self::Agy => {
                return Err(
                    "agy has no per-run --effort; choose an effort in the --model slug, such as gemini-4-neon-high"
                        .into(),
                );
            }
            Self::Codex => {
                if level == "off" {
                    return Err(
                        "Codex does not support --effort off; choose one of low, medium, high, xhigh, max, ultra"
                            .into(),
                    );
                }
                codex_config_assignments(extra).any(|(key, _)| key == "model_reasoning_effort")
            }
            Self::Claude => {
                if level == "off" {
                    return Err(
                        "Claude does not support --effort off; choose one of low, medium, high, xhigh, max, ultra"
                            .into(),
                    );
                }
                extra.iter().any(|arg| arg == "--effort" || arg.starts_with("--effort="))
            }
        };
        if conflict {
            return Err("--effort conflicts with native effort arguments after --".into());
        }
        Ok(())
    }
}

pub fn codex_config_assignments(extra: &[String]) -> impl Iterator<Item = (&str, &str)> {
    let mut args = extra.iter().map(String::as_str);
    std::iter::from_fn(move || {
        while let Some(arg) = args.next() {
            let assignment = match arg {
                "--" => break,
                "-c" | "--config" => args.next(),
                _ => arg
                    .strip_prefix("--config=")
                    .or_else(|| arg.strip_prefix("-c").map(|value| value.strip_prefix('=').unwrap_or(value))),
            };
            if let Some((key, value)) = assignment.and_then(|value| value.split_once('=')) {
                return Some((key.trim(), value.trim()));
            }
        }
        None
    })
}

pub fn validate_codex_review_extra(extra: &mut Vec<String>) -> Result<(), String> {
    if codex_config_assignments(extra)
        .any(|(key, value)| key == "sandbox_mode" && !matches!(value, "read-only" | r#""read-only""# | "'read-only'"))
    {
        return Err("Codex review requires sandbox_mode to be read-only".into());
    }
    let mut sandbox_specified = false;
    let mut args = extra.iter_mut();
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "--" => return Err("Codex review extras cannot include a second -- separator".into()),
            "--dangerously-bypass-approvals-and-sandbox"
            | "--yolo"
            | "--full-auto"
            | "--approve-for-me"
            | "--not-so-yolo" => {
                return Err(format!("Codex review requires a read-only sandbox and cannot use {arg}"));
            }
            "--sandbox" | "-s" => args.next().map(|value| value.as_str()),
            flag if flag.starts_with("--sandbox=") => flag.strip_prefix("--sandbox="),
            flag if flag.starts_with("-s") => {
                flag.strip_prefix("-s").map(|value| value.strip_prefix('=').unwrap_or(value))
            }
            _ => continue,
        };
        if sandbox_specified {
            return Err("Codex review accepts only one explicit sandbox flag".into());
        }
        if value != Some("read-only") {
            return Err("Codex review requires --sandbox read-only".into());
        }
        if arg.starts_with("-s") && arg != "-s" {
            // The launchers only recognize the split short flag or the long flag.
            *arg = "--sandbox=read-only".into();
        }
        sandbox_specified = true;
    }
    if !sandbox_specified {
        extra.extend(["--sandbox".into(), "read-only".into()]);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmSpec {
    pub executor: Executor,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ArmSpec {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let Some((exec_str, rest)) = raw.split_once(':') else {
            return Err(format!("invalid --arm {raw:?}: expected <executor>:<model>[@<effort>]"));
        };
        let executor = <Executor as clap::ValueEnum>::from_str(exec_str, true)
            .map_err(|_| format!("invalid --arm {raw:?}: unknown executor {exec_str:?}"))?;
        if rest.is_empty() {
            return Err(format!("arm requires a model or @effort after '{exec_str}:'"));
        }
        let (model_part, effort) = match rest.rsplit_once('@') {
            Some((model_part, effort_part)) => {
                if effort_part.is_empty() {
                    return Err(format!("invalid --arm {raw:?}: missing effort after '@'"));
                }
                if !EFFORT_LEVELS.contains(&effort_part) {
                    return Err(format!(
                        "invalid --arm {raw:?}: invalid effort {effort_part:?} (expected one of: {})",
                        EFFORT_LEVELS.join(", ")
                    ));
                }
                (model_part, Some(effort_part.to_owned()))
            }
            None => (rest, None),
        };
        if model_part.chars().any(char::is_control) {
            return Err(format!("invalid --arm {raw:?}: model name contains control characters"));
        }
        let model = if model_part.trim().is_empty() {
            if effort.is_none() {
                return Err(format!("arm requires a model or @effort after '{exec_str}:'"));
            }
            None
        } else {
            Some(model_part.to_owned())
        };
        Ok(Self { executor, model, effort })
    }

    pub fn display_slug(&self) -> String {
        let sanitize = |s: &str| -> String {
            s.chars().map(|c| if matches!(c, '/' | ':' | '\\') || c.is_whitespace() { '-' } else { c }).collect()
        };
        let mut slug = self.executor.as_str().to_owned();
        if let Some(model) = &self.model {
            slug.push('-');
            slug.push_str(&sanitize(model));
        }
        if let Some(effort) = &self.effort {
            slug.push('@');
            slug.push_str(effort);
        }
        slug
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum DispatchMode {
    Direct,
    Review,
}
impl DispatchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Review => "review",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "executor", rename_all = "snake_case")]
pub enum Target {
    Claude { profile: Option<PathBuf> },
    Vibe,
    Codex,
    Agy,
}
impl Target {
    pub fn executor(&self) -> Executor {
        match self {
            Self::Claude { .. } => Executor::Claude,
            Self::Vibe => Executor::Vibe,
            Self::Codex => Executor::Codex,
            Self::Agy => Executor::Agy,
        }
    }
    pub fn profile(&self) -> Option<&Path> {
        match self {
            Self::Claude { profile } => profile.as_deref(),
            Self::Vibe | Self::Codex | Self::Agy => None,
        }
    }
}
// The persisted shape of `Native`; run.json and stdout keep this flat form.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "executor", rename_all = "snake_case")]
enum NativeRecord {
    Claude { id: String, session_id: String, profile: Option<PathBuf> },
    Vibe { session_id: String, pid: NonZeroU32 },
    Codex { thread_id: String, pid: NonZeroU32 },
    Agy { conversation_id: String, pid: NonZeroU32 },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "NativeRecord", into = "NativeRecord")]
pub enum Native {
    Claude(ClaudeNative),
    Script(ScriptNative),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeNative {
    pub id: String,
    pub session_id: String,
    pub profile: Option<PathBuf>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptNative {
    Vibe { session_id: String, pid: NonZeroU32 },
    Codex { thread_id: String, pid: NonZeroU32 },
    Agy { conversation_id: String, pid: NonZeroU32 },
}
impl From<NativeRecord> for Native {
    fn from(record: NativeRecord) -> Self {
        match record {
            NativeRecord::Claude { id, session_id, profile } => Self::Claude(ClaudeNative { id, session_id, profile }),
            NativeRecord::Vibe { session_id, pid } => Self::Script(ScriptNative::Vibe { session_id, pid }),
            NativeRecord::Codex { thread_id, pid } => Self::Script(ScriptNative::Codex { thread_id, pid }),
            NativeRecord::Agy { conversation_id, pid } => Self::Script(ScriptNative::Agy { conversation_id, pid }),
        }
    }
}
impl From<Native> for NativeRecord {
    fn from(native: Native) -> Self {
        match native {
            Native::Claude(ClaudeNative { id, session_id, profile }) => Self::Claude { id, session_id, profile },
            Native::Script(ScriptNative::Vibe { session_id, pid }) => Self::Vibe { session_id, pid },
            Native::Script(ScriptNative::Codex { thread_id, pid }) => Self::Codex { thread_id, pid },
            Native::Script(ScriptNative::Agy { conversation_id, pid }) => Self::Agy { conversation_id, pid },
        }
    }
}
impl Native {
    pub fn target(&self) -> Target {
        match self {
            Self::Claude(native) => Target::Claude { profile: native.profile.clone() },
            Self::Script(ScriptNative::Vibe { .. }) => Target::Vibe,
            Self::Script(ScriptNative::Codex { .. }) => Target::Codex,
            Self::Script(ScriptNative::Agy { .. }) => Target::Agy,
        }
    }
}
impl ScriptNative {
    pub fn process(&self) -> (NonZeroU32, &str) {
        match self {
            Self::Vibe { session_id, pid } => (*pid, session_id),
            Self::Codex { thread_id, pid } => (*pid, thread_id),
            Self::Agy { conversation_id, pid } => (*pid, conversation_id),
        }
    }
}
pub enum LaunchPhase<'a, N = Native> {
    Initial,
    Resume { previous: &'a N, delta: &'a std::path::Path },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LaunchError {
    pub message: String,
    pub remediation: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: i32,
    pub lstart: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Intent {
    #[serde(alias = "starting")]
    Running,
    Unconfirmed {
        error: LaunchError,
    },
    Stopped,
    StopSent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worker: Option<ProcessIdentity>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        descendants: Vec<ProcessIdentity>,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Launch {
    Starting { target: Target },
    PendingResume { previous: Native, attempt: NonZeroU32, error: Option<LaunchError> },
    Accepted { id: String, profile: Option<PathBuf>, error: Option<LaunchError> },
    Failed { target: Target, error: LaunchError },
    Launched { native: Native, intent: Intent },
}
impl Launch {
    pub fn target(&self) -> Target {
        match self {
            Self::Starting { target } | Self::Failed { target, .. } => target.clone(),
            Self::Accepted { profile, .. } => Target::Claude { profile: profile.clone() },
            Self::PendingResume { previous, .. } => previous.target(),
            Self::Launched { native, .. } => native.target(),
        }
    }
    pub fn native(&self) -> Option<&Native> {
        match self {
            Self::Launched { native, .. } => Some(native),
            Self::Starting { .. } | Self::PendingResume { .. } | Self::Accepted { .. } | Self::Failed { .. } => None,
        }
    }
    /// The launch error a still-live acceptance already recorded, if any. A pending resume with a
    /// recorded error is retryable; one without is still awaiting its identity.
    pub fn pending_error(&self) -> Option<&LaunchError> {
        match self {
            Self::Accepted { error, .. } | Self::PendingResume { error, .. } => error.as_ref(),
            Self::Starting { .. } | Self::Failed { .. } | Self::Launched { .. } => None,
        }
    }
    /// A live acceptance keeps its identity and gains the error; an attempt that has no identity
    /// yet becomes `Failed` with the target the caller resolved.
    pub fn record_launch_error(&mut self, error: LaunchError) {
        match self {
            Self::Accepted { error: recorded, .. } | Self::PendingResume { error: recorded, .. } => {
                *recorded = Some(error)
            }
            Self::Launched { intent, .. } => *intent = Intent::Unconfirmed { error },
            Self::Starting { target } | Self::Failed { target, .. } => {
                let target = target.clone();
                *self = Self::Failed { target, error };
            }
        }
    }
    pub fn state(&self) -> State {
        match self {
            Self::Starting { .. } => State::Starting,
            Self::Failed { .. } => State::Failed,
            Self::Launched { intent: Intent::Stopped, .. } => State::Stopped,
            Self::Accepted { .. } | Self::PendingResume { .. } => State::Unknown,
            Self::Launched { .. } => State::Running,
        }
    }
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Starting,
    Running,
    Blocked,
    Finished,
    Failed,
    Stopped,
    Unknown,
}
impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
}
impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Check {
    pub command: String,
    pub exit_code: Option<i32>,
    pub output: String,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Verification {
    pub verdict: Verdict,
    pub checks: Vec<Check>,
    pub timestamp: String,
    #[serde(default = "first_attempt")]
    pub attempt: NonZeroU32,
}
pub struct FreshVerification {
    pub verdict: Verdict,
    pub scope: Check,
    pub commands: Vec<Check>,
    pub attempt: NonZeroU32,
    pub reused_from: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProtectedVerification {
    pub attempt: NonZeroU32,
    pub timestamp: String,
    pub scope: Check,
    pub host_check: Option<Check>,
    pub verdict: Verdict,
}

#[derive(Serialize)]
pub struct ObservedVerification {
    pub kind: &'static str,
    pub verdict: Option<Verdict>,
}

impl ObservedVerification {
    pub fn label(&self) -> &'static str {
        self.verdict.map(|v| v.as_str()).unwrap_or("unchecked")
    }
}

fn first_attempt() -> NonZeroU32 {
    NonZeroU32::MIN
}

/// The attempt number's file-name suffix. Attempt 1 keeps the unsuffixed legacy names, so every
/// attempt-derived artifact name is derived from this one rule.
pub fn attempt_suffix(attempt: NonZeroU32) -> String {
    if attempt == NonZeroU32::MIN { String::new() } else { attempt.to_string() }
}

fn no_staged_paths(staged: &Option<std::collections::BTreeMap<String, StagedState>>) -> bool {
    staged.as_ref().is_none_or(|staged| staged.is_empty())
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StagedState {
    MatchesHead,
    // Mode, object ID, and stage for each index entry. Empty for a staged deletion.
    IndexEntries(Vec<String>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_limit_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Vec<String>>,
}

impl AttemptOverrides {
    pub fn is_empty(&self) -> bool {
        self.effort.is_none() && self.time_limit_seconds.is_none() && self.extra.is_none()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<DispatchMode>,
    pub model: Option<String>,
    #[serde(default)]
    pub requested_effort: Option<String>,
    #[serde(default)]
    pub extra: Vec<String>,
    /// The gateway this run's Claude launches are pinned to on an isolated checkout,
    /// recorded at admission; absent means unpinned (a run launched before pins
    /// existed, or on a checkout the config does not isolate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_gateway: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_limit_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub attempt_overrides: std::collections::BTreeMap<NonZeroU32, AttemptOverrides>,
    pub repo: PathBuf,
    #[serde(flatten)]
    pub worktree: WorktreeRecord,
    pub baseline_commit: Option<String>,
    #[serde(default)]
    pub dispatch_dirty: std::collections::BTreeMap<String, Option<String>>,
    /// Staged state relative to HEAD for each `dispatch_dirty` path; absent in older records.
    /// Empty is omitted: with no dirty paths there is nothing to exempt either way.
    #[serde(default, skip_serializing_if = "no_staged_paths")]
    pub dispatch_staged: Option<std::collections::BTreeMap<String, StagedState>>,
    pub brief: PathBuf,
    pub goal: Option<String>,
    pub name: String,
    pub launch: Launch,
    pub attempt: NonZeroU32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_worker_dir: Option<PathBuf>,
    #[serde(default)]
    pub request_attempts: std::collections::BTreeMap<String, NonZeroU32>,
    pub authorized_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_with: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_verification: Option<ProtectedVerification>,
    pub verifications: Vec<Verification>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempt_usage: Vec<AttemptUsage>,
}
impl Run {
    pub fn source_root(&self) -> &Path {
        self.worktree.source_repo().unwrap_or(self.repo.as_path())
    }
    pub fn matches_repo(&self, scope: &Path) -> bool {
        self.repo == scope || self.worktree.source_repo() == Some(scope)
    }
    pub fn effective_effort(&self) -> Option<&str> {
        self.attempt_overrides
            .get(&self.launch_attempt())
            .and_then(|o| o.effort.as_deref())
            .or(self.requested_effort.as_deref())
    }
    pub fn effective_extra(&self) -> &[String] {
        self.attempt_overrides.get(&self.launch_attempt()).and_then(|o| o.extra.as_deref()).unwrap_or(&self.extra)
    }
    pub fn effective_time_limit(&self) -> Option<u64> {
        self.attempt_overrides
            .get(&self.launch_attempt())
            .and_then(|o| o.time_limit_seconds)
            .or(self.time_limit_seconds)
    }
    pub fn ordinary_verdict(&self, attempt: NonZeroU32) -> Option<Verdict> {
        self.verifications.iter().rfind(|v| v.attempt == attempt).map(|v| v.verdict)
    }
    pub fn observed_acceptance(&self) -> Option<&ProtectedVerification> {
        self.protected_verification.as_ref().filter(|v| v.attempt == self.launch_attempt())
    }
    pub fn observed_verification(&self) -> ObservedVerification {
        if self.accept_with.is_some() {
            ObservedVerification { kind: "protected", verdict: self.observed_acceptance().map(|v| v.verdict) }
        } else {
            ObservedVerification { kind: "ordinary", verdict: self.ordinary_verdict(self.launch_attempt()) }
        }
    }
    pub fn launch_attempt(&self) -> NonZeroU32 {
        match self.launch {
            Launch::PendingResume { attempt, .. } => attempt,
            _ => self.attempt,
        }
    }
    pub fn confirm_identity(&mut self, native: Native) {
        self.attempt = self.launch_attempt();
        // A Claude acceptance carries its launch error into the confirmed intent; an earlier
        // pending-resume error is superseded by the identity that confirms it.
        let intent = match &mut self.launch {
            Launch::Accepted { error, .. } => {
                error.take().map_or(Intent::Running, |error| Intent::Unconfirmed { error })
            }
            Launch::Starting { .. }
            | Launch::PendingResume { .. }
            | Launch::Failed { .. }
            | Launch::Launched { .. } => Intent::Running,
        };
        self.launch = Launch::Launched { native, intent };
    }
    pub fn suffix(&self) -> String {
        attempt_suffix(self.attempt)
    }
    pub fn launch_events_name(&self) -> String {
        format!("events{}.jsonl", attempt_suffix(self.launch_attempt()))
    }
    pub fn launch_report_name(&self) -> String {
        match self.launch {
            Launch::PendingResume { attempt, .. } => format!("final{}.md", attempt_suffix(attempt)),
            _ => self.report_name(),
        }
    }
    pub fn report_name(&self) -> String {
        format!("final{}.md", self.suffix())
    }
    pub fn attempt_usage(&self, attempt: NonZeroU32) -> Option<&AttemptUsage> {
        self.attempt_usage.iter().find(|usage| usage.attempt == attempt)
    }
    pub fn upsert_attempt_usage(&mut self, usage: AttemptUsage) {
        match self.attempt_usage.iter_mut().find(|existing| existing.attempt == usage.attempt) {
            Some(existing) => *existing = usage,
            None => {
                let at = self
                    .attempt_usage
                    .iter()
                    .position(|existing| existing.attempt > usage.attempt)
                    .unwrap_or(self.attempt_usage.len());
                self.attempt_usage.insert(at, usage);
            }
        }
    }
}

/// Per-attempt token usage and the model that actually served the attempt, extracted from the
/// executor's own artifacts once the attempt settles. `input_tokens` is always TOTAL input tokens
/// (inclusive of `cache_read_tokens` and `cache_write_tokens`), so every executor shares one
/// invariant: `cache_read + cache_write <= input` and `total = input + output`. `effective_model`
/// is only ever an empirically observed model id, never the requested `run.model`. A non-`None`
/// `unknown_reason` means usage is missing or partial, so downstream budgets fail closed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptUsage {
    pub attempt: NonZeroU32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<String>,
}
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownCause {
    QueryFailed,
    IdentityMismatch,
    RecordDisagrees,
    UnrecognizedStatus,
    Unconfirmed,
}
impl UnknownCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QueryFailed => "query_failed",
            Self::IdentityMismatch => "identity_mismatch",
            Self::RecordDisagrees => "record_disagrees",
            Self::UnrecognizedStatus => "unrecognized_status",
            Self::Unconfirmed => "unconfirmed",
        }
    }
}
#[derive(Debug)]
pub struct UnknownError(pub UnknownCause, pub String);
impl std::fmt::Display for UnknownError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for UnknownError {}

/// Closed failure taxonomy for a terminal `failed`/`stopped` observation. `RateLimited` and a
/// retryable `ProviderError` are the only classes any caller should retry with backoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    RateLimited,
    ProviderError,
    Timeout,
    Terminated,
    UsageError,
    ProcessDied,
    LaunchFailed,
    Unknown,
}
impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::ProviderError => "provider_error",
            Self::Timeout => "timeout",
            Self::Terminated => "terminated",
            Self::UsageError => "usage_error",
            Self::ProcessDied => "process_died",
            Self::LaunchFailed => "launch_failed",
            Self::Unknown => "unknown",
        }
    }
}

/// Typed failure evidence read from the current attempt's own artifacts (bounded reads only).
/// `summary` is a single-line, ANSI/control-free, whitespace-collapsed synopsis capped at 200 chars.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureDetail {
    pub class: FailureClass,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
    pub summary: String,
}

#[derive(Debug, Serialize)]
pub struct Observation {
    state: State,
    evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<UnknownCause>,
    /// Derived from `failure`: `Some(true)` only for `FailureClass::RateLimited`. Omitted otherwise
    /// so non-failed output stays byte-identical and the two fields can never disagree.
    #[serde(skip_serializing_if = "Option::is_none")]
    rate_limited: Option<bool>,
    /// Derived from `failure`: the bounded wait hint parsed from rate-limit evidence, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_seconds: Option<u64>,
    /// Populated only for terminal `failed`/`stopped` observations, never for other states.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<FailureDetail>,
}
impl Observation {
    pub fn known(state: State, evidence: String) -> Self {
        assert_ne!(state, State::Unknown);
        Self { state, evidence, cause: None, rate_limited: None, retry_after_seconds: None, failure: None }
    }
    pub fn unknown(cause: UnknownCause, evidence: String) -> Self {
        Self {
            state: State::Unknown,
            evidence,
            cause: Some(cause),
            rate_limited: None,
            retry_after_seconds: None,
            failure: None,
        }
    }
    pub fn rate_limited(&self) -> Option<bool> {
        self.rate_limited
    }
    pub fn retry_after_seconds(&self) -> Option<u64> {
        self.retry_after_seconds
    }
    pub fn failure(&self) -> Option<&FailureDetail> {
        self.failure.as_ref()
    }
    /// Record classified failure evidence and derive the compatibility rate-limit fields from it.
    /// Only terminal `failed`/`stopped` observations may carry a failure.
    pub fn record_failure(&mut self, detail: FailureDetail) {
        assert!(matches!(self.state, State::Failed | State::Stopped), "failure requires a failed or stopped state");
        self.rate_limited = (detail.class == FailureClass::RateLimited).then_some(true);
        self.retry_after_seconds =
            (detail.class == FailureClass::RateLimited).then_some(detail.retry_after_seconds).flatten();
        self.failure = Some(detail);
    }
    pub fn evidence(&self) -> &str {
        &self.evidence
    }
    pub fn prefix_evidence(&mut self, prefix: &str) {
        self.evidence.insert_str(0, prefix);
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn cause(&self) -> Option<UnknownCause> {
        self.cause
    }
}
impl std::fmt::Display for Observation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "state {:?}\n{}", self.state, self.evidence.trim_end())
    }
}
pub fn reconcile(recorded: State, observed: Observation) -> Observation {
    match recorded {
        State::Running => observed,
        State::Stopped if matches!(observed.state, State::Finished | State::Failed) => {
            Observation::known(State::Stopped, observed.evidence)
        }
        _ if recorded == observed.state => observed,
        _ => Observation::unknown(
            if recorded == State::Starting { UnknownCause::Unconfirmed } else { UnknownCause::RecordDisagrees },
            format!("recorded={recorded:?}; executor={:?}: {}", observed.state, observed.evidence),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // This check owns only the heading and link conventions in the two guides.
    fn guide_section<'a>(doc: &'a str, heading: &str) -> Result<Vec<&'a str>, String> {
        let mut fence: Option<(char, usize)> = None;
        let lines: Vec<_> = doc
            .lines()
            .filter(|line| {
                let line = line.trim_start_matches(' ');
                if let Some((marker, width)) = fence {
                    let rest = line.trim_start_matches(marker);
                    if line.len() - rest.len() >= width && rest.trim().is_empty() {
                        fence = None;
                    }
                    return false;
                }
                if let Some(marker) = line.chars().next().filter(|c| matches!(c, '`' | '~')) {
                    let width = line.len() - line.trim_start_matches(marker).len();
                    if width >= 3 {
                        fence = Some((marker, width));
                        return false;
                    }
                }
                true
            })
            .collect();
        let matches: Vec<_> = lines.iter().enumerate().filter(|(_, line)| **line == heading).collect();
        let [(start, _)] = matches.as_slice() else {
            return Err(format!("expected one {heading} heading, found {}", matches.len()));
        };
        let start = start + 1;
        Ok(lines[start..].iter().copied().take_while(|line| !line.starts_with("## ")).collect())
    }

    fn check_executor_docs(readme: &str, reference: &str) -> Result<(), String> {
        use clap::ValueEnum as _;

        let quick_start = guide_section(readme, "## Quick start").map_err(|e| format!("README.md: {e}"))?;
        let link = "[Set up your executor](docs/reference.md#set-up-your-executor)";
        if !quick_start.contains(&link) {
            return Err(format!("README.md Quick start: add {link}"));
        }

        let guide =
            guide_section(reference, "## Set up your executor").map_err(|e| format!("docs/reference.md: {e}"))?;
        let ids: Vec<_> = guide.iter().filter_map(|line| line.strip_prefix("### Executor ")).collect();
        let expected: Vec<_> = Executor::value_variants().iter().filter_map(Executor::to_possible_value).collect();
        for value in &expected {
            let id = value.get_name();
            let count = ids.iter().filter(|&&actual| actual == id).count();
            if count != 1 {
                return Err(format!(
                    "docs/reference.md: expected one '### Executor {id}' heading in Set up your executor, found {count}"
                ));
            }
        }
        for id in ids {
            if !expected.iter().any(|value| value.get_name() == id) {
                return Err(format!(
                    "docs/reference.md: remove or rename '### Executor {id}'; no such --executor value"
                ));
            }
        }
        Ok(())
    }

    const README: &str = include_str!("../README.md");
    const REFERENCE: &str = include_str!("../docs/reference.md");

    #[test]
    fn every_cli_executor_has_a_discoverable_setup_section() {
        check_executor_docs(README, REFERENCE).unwrap_or_else(|error| panic!("{error}"));
    }

    #[test]
    fn executor_docs_check_rejects_missing_duplicate_stale_and_misdirected_entries() {
        let agy = "### Executor agy";
        for (replacement, diagnostic) in [
            ("### Antigravity CLI", "found 0"),
            ("````md\n```\n### Executor agy\n````", "found 0"),
            ("### Executor agy\n### Executor agy", "found 2"),
            ("### Executor agy\n### Executor gemini", "no such --executor value"),
        ] {
            let reference = REFERENCE.replacen(agy, replacement, 1);
            assert_ne!(reference, REFERENCE, "mutation must change the reference");
            let error = check_executor_docs(README, &reference).unwrap_err();
            assert!(error.contains(diagnostic), "{error}");
        }
        let reference = REFERENCE.replacen("## Set up your executor", "## Executor setup", 1);
        assert!(check_executor_docs(README, &reference).unwrap_err().contains("expected one ## Set up your executor"));
        let readme = README.replacen("docs/reference.md#set-up-your-executor", "docs/reference.md#executor-codex", 1);
        assert!(check_executor_docs(&readme, REFERENCE).unwrap_err().starts_with("README.md Quick start:"));
    }

    #[test]
    fn attempt_usage_is_additive_ordered_and_backward_compatible() {
        // A v0.14.0 record has no attempt_usage key; it must decode and re-serialize without one.
        let v0140 = serde_json::json!({
            "id": "20261226-203100-b9f1", "name": "worker-1", "repo": "/repo", "brief": "/repo/input.md",
            "model": "claude-opus-5-5-custom", "goal": null,
            "launch": {"state": "launched", "native": {"executor": "vibe", "session_id": "s-1", "pid": 41}, "intent": {"state": "running"}},
            "attempt": 1, "authorized_paths": ["src/"], "verifications": [], "created_at": "2026-12-26T20:31:00Z"
        });
        let run: Run = serde_json::from_value(v0140).unwrap();
        assert!(run.attempt_usage.is_empty());
        let serialized = serde_json::to_value(&run).unwrap();
        assert!(serialized.get("attempt_usage").is_none(), "{serialized}");
        // Entries round-trip, stay unique per attempt, and keep attempt order on upsert.
        let mut run = run;
        let entry = |attempt: u32, model: &str| AttemptUsage {
            attempt: NonZeroU32::new(attempt).unwrap(),
            effective_model: Some(model.into()),
            input_tokens: Some(10),
            output_tokens: Some(5),
            cache_read_tokens: None,
            cache_write_tokens: None,
            cost_usd: Some(0.5),
            source: "vibe_export".into(),
            unknown_reason: None,
        };
        run.upsert_attempt_usage(entry(2, "b"));
        run.upsert_attempt_usage(entry(1, "a"));
        run.upsert_attempt_usage(entry(2, "b2"));
        assert_eq!(run.attempt_usage.len(), 2);
        assert_eq!(run.attempt_usage[0].attempt.get(), 1);
        assert_eq!(run.attempt_usage[1].effective_model.as_deref(), Some("b2"));
        assert_eq!(run.attempt_usage(NonZeroU32::new(2).unwrap()).unwrap().effective_model.as_deref(), Some("b2"));
        assert!(run.attempt_usage(NonZeroU32::new(3).unwrap()).is_none());
        let roundtrip: Run = serde_json::from_value(serde_json::to_value(&run).unwrap()).unwrap();
        assert_eq!(roundtrip.attempt_usage, run.attempt_usage);
        let serialized = serde_json::to_value(&run).unwrap();
        assert_eq!(serialized["attempt_usage"][0]["source"], "vibe_export");
        assert!(serialized["attempt_usage"][0].get("cache_read_tokens").is_none());
    }

    #[test]
    fn native_keeps_the_flat_run_json_shape() {
        let cases = [
            (r#"{"executor":"claude","id":"a1b2","session_id":"s-1","profile":"/p"}"#, true),
            (r#"{"executor":"claude","id":"a1b2","session_id":"s-1","profile":null}"#, true),
            (r#"{"executor":"vibe","session_id":"s-2","pid":41}"#, false),
            (r#"{"executor":"codex","thread_id":"t-3","pid":42}"#, false),
            (r#"{"executor":"agy","conversation_id":"c-4","pid":43}"#, false),
        ];
        for (native, claude) in cases {
            let launch = format!(r#"{{"state":"launched","native":{native},"intent":{{"state":"running"}}}}"#);
            let parsed: Launch = serde_json::from_str(&launch).unwrap();
            let Launch::Launched { native: parsed_native, .. } = &parsed else { panic!("{launch}") };
            assert_eq!(matches!(parsed_native, Native::Claude(_)), claude, "{native}");
            assert_eq!(serde_json::to_string(&parsed).unwrap(), launch);
        }
    }

    #[test]
    fn worktree_record_preserves_flat_json_and_rejects_partial_or_mistyped_records() {
        #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
        struct Wrapper {
            repo: PathBuf,
            #[serde(flatten)]
            worktree: WorktreeRecord,
        }
        let plain: Wrapper = serde_json::from_str(r#"{"repo":"/r"}"#).unwrap();
        assert_eq!(plain.worktree, WorktreeRecord(None));
        assert_eq!(serde_json::to_string(&plain).unwrap(), r#"{"repo":"/r"}"#);

        let nulls: Wrapper =
            serde_json::from_str(r#"{"repo":"/r","source_repo":null,"worktree_managed":null}"#).unwrap();
        assert_eq!(nulls.worktree, WorktreeRecord(None));
        assert_eq!(serde_json::to_string(&nulls).unwrap(), r#"{"repo":"/r"}"#);

        let managed: Wrapper =
            serde_json::from_str(r#"{"repo":"/wt","source_repo":"/src","worktree_managed":true}"#).unwrap();
        assert_eq!(managed.worktree, WorktreeRecord::managed(PathBuf::from("/src")));
        assert_eq!(
            serde_json::to_string(&managed).unwrap(),
            r#"{"repo":"/wt","source_repo":"/src","worktree_managed":true}"#
        );

        let cleaned: Wrapper =
            serde_json::from_str(r#"{"repo":"/wt","source_repo":"/src","worktree_managed":false}"#).unwrap();
        assert_eq!(
            cleaned.worktree,
            WorktreeRecord(Some(ManagedWorktree {
                source_repo: PathBuf::from("/src"),
                active: false,
                claude_trust_file: None,
            }))
        );
        assert_eq!(
            serde_json::to_string(&cleaned).unwrap(),
            r#"{"repo":"/wt","source_repo":"/src","worktree_managed":false}"#
        );

        // The seeded trust store round-trips; old records without it decode identically.
        let seeded: Wrapper = serde_json::from_str(
            r#"{"repo":"/wt","source_repo":"/src","worktree_managed":true,"claude_trust_file":"/home/.claude.json"}"#,
        )
        .unwrap();
        assert_eq!(seeded.worktree.claude_trust_file(), Some(Path::new("/home/.claude.json")));
        assert_eq!(
            serde_json::to_string(&seeded).unwrap(),
            r#"{"repo":"/wt","source_repo":"/src","worktree_managed":true,"claude_trust_file":"/home/.claude.json"}"#
        );

        for invalid in [
            r#"{"repo":"/wt","source_repo":"/src"}"#,
            r#"{"repo":"/wt","worktree_managed":true}"#,
            r#"{"repo":"/wt","claude_trust_file":"/home/.claude.json"}"#,
            r#"{"repo":"/wt","source_repo":"/src","worktree_managed":"yes"}"#,
            r#"{"repo":"/wt","source_repo":123,"worktree_managed":true}"#,
        ] {
            assert!(serde_json::from_str::<Wrapper>(invalid).is_err(), "expected error for {invalid}");
        }
    }
}

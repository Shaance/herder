use crate::{
    domain::Executor,
    guard::{DispatchDenied, IsolatedCause},
    process,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const GIT_ENV_OVERRIDES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// One arm's admission inputs: its executor and native extra arguments.
pub struct Arm<'a> {
    pub executor: Executor,
    pub extra: &'a [String],
}

/// How a `claude` arm's gateway is designated on an isolated checkout.
pub enum Gateway<'a> {
    /// Dispatch, handoff and matrix: the process env `ANTHROPIC_BASE_URL` when set,
    /// otherwise the profile settings' `env.ANTHROPIC_BASE_URL` string. Carries the
    /// resolved profile directory.
    Designate(Option<&'a Path>),
    /// Resume: the run's recorded pin, which must still be listed. `None` is a run
    /// launched before pins existed, or on a checkout that was not isolated then.
    Recorded(Option<&'a str>),
}

/// What isolation asks of a plan's arms, decided before any config read.
enum Gated {
    /// The first arm, in plan order, that no gateway admits, and the executor it named.
    Refused { executor: Executor, cause: IsolatedCause },
    /// A `claude` arm whose gateway decides; the only path that designates.
    Claude,
}

fn gate(arms: &[Arm<'_>]) -> Option<Gated> {
    arms.iter()
        .find_map(|arm| match arm.executor {
            Executor::Agy => Some(Gated::Refused { executor: Executor::Agy, cause: IsolatedCause::Agy }),
            Executor::Claude if !arm.extra.is_empty() => {
                Some(Gated::Refused { executor: Executor::Claude, cause: IsolatedCause::Extras })
            }
            _ => None,
        })
        .or_else(|| arms.iter().any(|arm| arm.executor == Executor::Claude).then_some(Gated::Claude))
}

/// Refuse plans whose executors must not run on an isolated checkout.
///
/// The isolation predicate comes from the agent-report config (`REPORT_CONFIG`,
/// `$XDG_CONFIG_HOME/agent-report/config.json`, `~/.config/agent-report/config.json`).
/// Without a config the guard is inert. A `claude` arm passes an isolated checkout
/// only when it carries no native extra arguments and its designated gateway is
/// listed in the config's `claudeGateways`. The admitted gateway is returned so the
/// launch can pin it instead of re-deriving it. `vibe` and `codex` arms never read
/// the config.
pub fn require_dispatch_allowed(repo: &Path, arms: &[Arm<'_>], gateway: Gateway<'_>) -> Result<Option<String>> {
    let Some(gated) = gate(arms) else {
        return Ok(None);
    };
    let Some((config_path, config)) = read_isolation_config()? else {
        return Ok(None);
    };
    let Some(matched) = isolation_match(repo, &config)? else {
        return Ok(None);
    };
    let (executor, cause) = match gated {
        Gated::Refused { executor, cause } => (executor, cause),
        Gated::Claude => {
            let (designated, pin_cause) = match gateway {
                Gateway::Designate(profile) => (designate(profile), IsolatedCause::NoListedGateway),
                Gateway::Recorded(pin) => (pin.map(str::to_owned), IsolatedCause::ResumePin),
            };
            let pin = designated.filter(|url| config.claude_gateways.contains(url));
            match pin {
                Some(pin) => return Ok(Some(pin)),
                None => (Executor::Claude, pin_cause),
            }
        }
    };
    Err(DispatchDenied::IsolatedRepo { executor: executor.as_str(), matched, config: config_path, cause }.into())
}

/// The parsed config, with `localRemotes` and `claudeGateways` entries stored normalized.
struct IsolationConfig {
    local_paths: Vec<String>,
    local_remotes: Vec<String>,
    claude_gateways: Vec<String>,
}

impl IsolationConfig {
    /// Deserialize the config and normalize its entries, rejecting an empty entry in the same
    /// pass so a constructed config never carries one. The object check runs before the typed
    /// parse: serde rejects duplicate recognized fields, which a Value round trip would
    /// silently collapse.
    fn parse(bytes: &[u8], path: &Path) -> Result<Self> {
        ensure!(
            bytes.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{'),
            "agent-report config {} must be a JSON object",
            path.display()
        );
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            #[serde(default)]
            local_paths: Vec<String>,
            #[serde(default)]
            local_remotes: Vec<String>,
            #[serde(default)]
            claude_gateways: Vec<String>,
        }
        let raw: Raw =
            serde_json::from_slice(bytes).with_context(|| format!("parse agent-report config {}", path.display()))?;
        let entries = |field: &str, values: Vec<String>| -> Result<Vec<String>> {
            ensure!(
                values.iter().all(|entry| !entry.is_empty()),
                "agent-report config {} lists an empty {field} entry",
                path.display()
            );
            Ok(values)
        };
        Ok(Self {
            local_paths: entries(
                "localPaths",
                raw.local_paths.into_iter().map(|entry| entry.trim().to_owned()).collect(),
            )?,
            local_remotes: entries(
                "localRemotes",
                raw.local_remotes.iter().map(|entry| normalize_url(entry)).collect(),
            )?,
            claude_gateways: entries(
                "claudeGateways",
                raw.claude_gateways.iter().map(|entry| normalize_gateway(entry).to_owned()).collect(),
            )?,
        })
    }
}

fn read_isolation_config() -> Result<Option<(PathBuf, IsolationConfig)>> {
    let (path, bytes) = if let Some(value) = env::var_os("REPORT_CONFIG").filter(|v| !v.is_empty()) {
        let path = expand_home(&value.to_string_lossy());
        let bytes = fs::read(&path)
            .with_context(|| format!("read agent-report config from REPORT_CONFIG {}", path.display()))?;
        (path, bytes)
    } else {
        let xdg = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .map(|dir| dir.join("agent-report/config.json"));
        let mut found = None;
        for candidate in xdg.into_iter().chain([process::home().join(".config/agent-report/config.json")]) {
            match fs::read(&candidate) {
                Ok(bytes) => {
                    found = Some((candidate, bytes));
                    break;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("read agent-report config {}", candidate.display()));
                }
            }
        }
        let Some(found) = found else {
            return Ok(None);
        };
        found
    };
    let config = IsolationConfig::parse(&bytes, &path)?;
    Ok(Some((path, config)))
}

fn isolation_match(repo: &Path, config: &IsolationConfig) -> Result<Option<String>> {
    for entry in &config.local_paths {
        let expanded = expand_home(entry);
        let candidate = fs::canonicalize(&expanded).unwrap_or(expanded);
        if repo.starts_with(&candidate) {
            return Ok(Some(candidate.display().to_string()));
        }
    }
    if config.local_remotes.is_empty() {
        return Ok(None);
    }
    let remotes = remote_urls(repo)?;
    for fragment in &config.local_remotes {
        if remotes.iter().any(|url| remote_matches(url, fragment)) {
            return Ok(Some(fragment.clone()));
        }
    }
    Ok(None)
}

fn expand_home(entry: &str) -> PathBuf {
    let entry = entry.trim();
    if let Some(rest) = entry.strip_prefix("~/") {
        let rest = rest.trim_start_matches('/');
        if rest.is_empty() { process::home() } else { process::home().join(rest) }
    } else if entry == "~" {
        process::home()
    } else {
        PathBuf::from(entry)
    }
}

fn remote_urls(repo: &Path) -> Result<Vec<String>> {
    let mut cmd = Command::new("git");
    cmd.env("LC_ALL", "C").env_remove(process::OSC7577_TOKEN).stdin(Stdio::null());
    for var in GIT_ENV_OVERRIDES {
        cmd.env_remove(var);
    }
    let output = cmd
        .arg("-C")
        .arg(repo)
        .args(["config", "--get-regexp", r"^remote\..*\.(url|pushurl)$"])
        .output()
        .with_context(|| format!("list git remotes of {}", repo.display()))?;
    // Exit 1: no matching remote.*.url keys (including a repo with no remotes or a
    // non-Git directory). Any other failure (e.g. corrupt .git/config) fails closed.
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(0) => {}
        Some(1) => return Ok(Vec::new()),
        _ => bail!("git config --get-regexp failed for {}: {}", repo.display(), stderr.trim()),
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once(char::is_whitespace).map(|(_, url)| normalize_url(url.trim())))
        .collect())
}

fn remote_matches(url: &str, fragment: &str) -> bool {
    format!("/{url}/").contains(&format!("/{fragment}/"))
}

fn normalize_url(url: &str) -> String {
    let mut normalized = url.trim().to_lowercase();
    if !normalized.contains("://")
        && let Some(rewritten) = scp_like(&normalized)
    {
        normalized = rewritten;
    }
    if let Some(scheme) = normalized.find("://") {
        normalized = normalized[scheme + 3..].to_owned();
    }
    if let Some(at) = normalized.find('@')
        && !normalized[..at].contains('/')
    {
        normalized = normalized[at + 1..].to_owned();
    }
    let collapsed = normalized.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>().join("/");
    let trimmed = collapsed.strip_suffix(".git").unwrap_or(&collapsed).trim_matches('/');
    let host_end = trimmed.find('/').unwrap_or(trimmed.len());
    if let Some(colon) = trimmed[..host_end].find(':')
        && colon + 1 < host_end
        && trimmed[colon + 1..host_end].bytes().all(|b| b.is_ascii_digit())
    {
        return format!("{}{}", &trimmed[..colon], &trimmed[host_end..]);
    }
    trimmed.to_owned()
}

/// Rewrite `user@host:path` (no scheme) to `host/path`, mirroring the agent-report predicate.
fn scp_like(text: &str) -> Option<String> {
    let rest = match text.find('@') {
        Some(at) if at > 0 && !text[..at].contains('/') && !text[..at].contains(char::is_whitespace) => &text[at + 1..],
        _ => text,
    };
    let colon = rest.find(':')?;
    let host = &rest[..colon];
    if host.is_empty() || host.contains(['/', '@']) || host.contains(char::is_whitespace) {
        return None;
    }
    Some(format!("{host}/{}", rest[colon + 1..].trim_start_matches('/')))
}

/// The gateway a `claude` arm is designated on an isolated checkout: the process
/// env `ANTHROPIC_BASE_URL` when set, otherwise the profile settings' `env.ANTHROPIC_BASE_URL`
/// string. A set but empty, whitespace-only or non-UTF-8 value, a settings entry that
/// is not a string, and an unreadable or unparseable settings.json designate nothing,
/// and the arm is refused. The result is normalized like the listing comparison.
/// Other settings sources are deliberately not read: the launch pins the designated
/// gateway through Claude's CLI settings and child environment, which outrank them.
fn designate(profile: Option<&Path>) -> Option<String> {
    match env::var_os("ANTHROPIC_BASE_URL") {
        Some(value) => value.into_string().ok().and_then(|text| normalized_nonempty(&text)),
        None => {
            let directory = profile.map(Path::to_path_buf).unwrap_or_else(|| process::home().join(".claude"));
            let bytes = fs::read(directory.join("settings.json")).ok()?;
            let settings: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
            settings.pointer("/env/ANTHROPIC_BASE_URL")?.as_str().and_then(normalized_nonempty)
        }
    }
}

fn normalized_nonempty(text: &str) -> Option<String> {
    let normalized = normalize_gateway(text);
    (!normalized.is_empty()).then(|| normalized.to_owned())
}

/// Trim whitespace and remove one trailing `/`; config parsing and designation
/// each apply it once.
fn normalize_gateway(url: &str) -> &str {
    let trimmed = url.trim();
    trimmed.strip_suffix('/').unwrap_or(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_matches_the_frozen_vectors() {
        for (url, expected) in [
            ("git@github.com:acme/acme.git", "github.com/acme/acme"),
            ("https://user@github.com/acme/x", "github.com/acme/x"),
            ("ssh://git@gitlab.example.com:22/team/r.git", "gitlab.example.com/team/r"),
            ("git@github.com:acme-labs/x.git", "github.com/acme-labs/x"),
            ("git@github.com:octocat/herder.git", "github.com/octocat/herder"),
            ("/github.com/acme/", "github.com/acme"),
        ] {
            assert_eq!(normalize_url(url), expected, "{url}");
        }
        assert_eq!(expand_home("~//work"), process::home().join("work"));
        assert_eq!(expand_home("~//"), process::home());
    }

    #[test]
    fn remote_fragments_match_whole_components_only() {
        let github = normalize_url("github.com/acme/");
        let gitlab = normalize_url("gitlab.example.com/");
        for url in ["git@github.com:acme/acme.git", "https://user@github.com/acme/x"] {
            assert!(remote_matches(&normalize_url(url), &github), "{url}");
        }
        assert!(remote_matches(&normalize_url("ssh://git@gitlab.example.com:22/team/r.git"), &gitlab));
        for url in ["git@github.com:acme-labs/x.git", "git@github.com:octocat/herder.git"] {
            assert!(!remote_matches(&normalize_url(url), &github), "{url}");
            assert!(!remote_matches(&normalize_url(url), &gitlab), "{url}");
        }
    }

    #[test]
    fn normalization_trims_and_removes_one_trailing_slash() {
        for (input, expected) in [
            ("https://gateway.example.test", "https://gateway.example.test"),
            (" https://gateway.example.test/ ", "https://gateway.example.test"),
            ("https://gateway.example.test/", "https://gateway.example.test"),
            ("https://gateway.example.test//", "https://gateway.example.test/"),
            ("/", ""),
        ] {
            assert_eq!(normalize_gateway(input), expected, "{input}");
        }
    }

    #[test]
    fn isolated_repo_denial_serializes_the_frozen_outcome() {
        let denial = DispatchDenied::IsolatedRepo {
            executor: "agy",
            matched: "github.com/acme".into(),
            config: PathBuf::from("/tmp/config.json"),
            cause: IsolatedCause::Agy,
        };
        assert_eq!(
            serde_json::to_value(&denial).unwrap(),
            serde_json::json!({"outcome": "isolated_repo", "executor": "agy", "matched": "github.com/acme"})
        );
        let message = denial.to_string();
        assert!(message.contains("agy") && message.contains("github.com/acme"), "{message}");
        assert!(message.contains("/tmp/config.json") && message.contains("--executor vibe"), "{message}");

        // The no-list remedy is the one cause not asserted through real CLI stderr.
        let denial = DispatchDenied::IsolatedRepo {
            executor: "claude",
            matched: "github.com/acme".into(),
            config: PathBuf::from("/tmp/config.json"),
            cause: IsolatedCause::NoListedGateway,
        };
        assert!(denial.to_string().contains("claudeGateways"));
    }
}

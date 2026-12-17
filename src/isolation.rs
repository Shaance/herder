use crate::{domain::Executor, guard::DispatchDenied, process};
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

/// Refuse plans whose executors must not run on an isolated checkout.
///
/// The isolation predicate comes from the agent-report config (`REPORT_CONFIG`,
/// `$XDG_CONFIG_HOME/agent-report/config.json`, `~/.config/agent-report/config.json`).
/// Without a config the guard is inert. `profile` is the resolved Claude profile
/// directory; Claude counts as gated only without an `ANTHROPIC_BASE_URL` gateway.
pub fn require_dispatch_allowed(repo: &Path, executors: &[Executor], profile: Option<&Path>) -> Result<()> {
    let mut claude_allowed = None;
    let Some(executor) = executors.iter().copied().find(|executor| match executor {
        Executor::Agy => true,
        Executor::Claude => !*claude_allowed.get_or_insert_with(|| claude_gateway(profile)),
        Executor::Vibe | Executor::Codex => false,
    }) else {
        return Ok(());
    };
    let Some((config_path, config)) = read_isolation_config()? else {
        return Ok(());
    };
    if let Some(matched) = isolation_match(repo, &config)? {
        return Err(DispatchDenied::IsolatedRepo { executor: executor.as_str(), matched, config: config_path }.into());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IsolationConfig {
    #[serde(default)]
    local_paths: Vec<String>,
    #[serde(default)]
    local_remotes: Vec<String>,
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
    let config: IsolationConfig =
        serde_json::from_slice(&bytes).with_context(|| format!("parse agent-report config {}", path.display()))?;
    ensure!(
        config.local_paths.iter().all(|entry| !entry.trim().is_empty()),
        "agent-report config {} lists an empty localPaths entry",
        path.display()
    );
    ensure!(
        config.local_remotes.iter().all(|entry| !normalize_url(entry).is_empty()),
        "agent-report config {} lists an empty localRemotes entry",
        path.display()
    );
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
        let fragment = normalize_url(fragment);
        if remotes.iter().any(|url| remote_matches(url, &fragment)) {
            return Ok(Some(fragment));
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

fn claude_gateway(profile: Option<&Path>) -> bool {
    if env::var("ANTHROPIC_BASE_URL").is_ok_and(|value| !value.trim().is_empty()) {
        return true;
    }
    let directory = profile.map(Path::to_path_buf).unwrap_or_else(|| process::home().join(".claude"));
    let Ok(bytes) = fs::read(directory.join("settings.json")) else {
        return false;
    };
    let Ok(settings) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    settings
        .pointer("/env/ANTHROPIC_BASE_URL")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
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
    fn isolated_repo_denial_serializes_the_frozen_outcome() {
        let denial = DispatchDenied::IsolatedRepo {
            executor: "agy",
            matched: "github.com/acme".into(),
            config: PathBuf::from("/tmp/config.json"),
        };
        assert_eq!(
            serde_json::to_value(&denial).unwrap(),
            serde_json::json!({"outcome": "isolated_repo", "executor": "agy", "matched": "github.com/acme"})
        );
        let message = denial.to_string();
        assert!(message.contains("agy") && message.contains("github.com/acme"), "{message}");
        assert!(message.contains("/tmp/config.json") && message.contains("--executor vibe"), "{message}");
    }
}

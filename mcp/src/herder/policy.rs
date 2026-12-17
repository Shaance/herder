use crate::CliArgs;
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Executor {
    Codex,
    Vibe,
    Claude,
    Agy,
}

impl Executor {
    pub(super) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "codex" => Ok(Self::Codex),
            "vibe" => Ok(Self::Vibe),
            "claude" => Ok(Self::Claude),
            "agy" => Ok(Self::Agy),
            _ => bail!("unsupported executor {raw:?}; expected one of codex, vibe, claude, agy"),
        }
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Vibe => "vibe",
            Self::Claude => "claude",
            Self::Agy => "agy",
        }
    }

    pub(super) fn validate_effort(self, effort: &str) -> Result<()> {
        match self {
            Self::Codex | Self::Claude => ensure!(
                matches!(effort, "low" | "medium" | "high" | "xhigh" | "max" | "ultra"),
                "effort {effort:?} is not supported by executor '{}'; expected one of low, medium, high, xhigh, max, ultra",
                self.as_str()
            ),
            Self::Vibe => ensure!(
                matches!(effort, "off" | "low" | "medium" | "high" | "xhigh" | "max"),
                "effort {effort:?} is not supported by executor 'vibe'; expected one of off, low, medium, high, xhigh, max"
            ),
            Self::Agy => bail!("executor 'agy' does not accept effort; select effort via the model slug instead"),
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WritePolicy {
    pub(super) repo: PathBuf,
    pub(super) check: PathBuf,
    pub(super) paths: Vec<PathBuf>,
}

impl WritePolicy {
    pub(super) fn allows_path(&self, path: &Path) -> bool {
        if !relative_path(path) {
            return false;
        }
        let normalized = normalize_relative_path(path);
        self.paths.iter().any(|allowed| normalized.starts_with(normalize_relative_path(allowed)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedRoute {
    pub(super) executor: Executor,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
}

/// Validated, immutable host policy and Herder CLI runner.
#[derive(Debug)]
pub struct Companion {
    pub(super) herder: PathBuf,
    pub(super) repo: Option<PathBuf>,
    pub(super) allow_roots: Vec<PathBuf>,
    pub(super) executor: Executor,
    pub(super) allow_executors: Vec<Executor>,
    pub(super) model: Option<String>,
    pub(super) allow_models: Vec<String>,
    pub(super) allow_any_model: bool,
    pub(super) effort: Option<String>,
    pub(super) write_policy: Option<WritePolicy>,
}

impl Companion {
    pub fn from_cli(cli: CliArgs) -> Result<Self> {
        let herder = cli.herder.canonicalize().context("resolve --herder")?;
        let metadata = herder.metadata().context("read --herder metadata")?;
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            "--herder must be an executable file"
        );

        ensure!(
            cli.repo.is_some() || !cli.allow_roots.is_empty(),
            "at least one of --repo or --allow-root is required"
        );
        let repo = match cli.repo {
            Some(path) => {
                let canonical = path.canonicalize().context("resolve --repo")?;
                ensure!(canonical.is_dir(), "--repo must be a directory");
                Some(canonical)
            }
            None => None,
        };
        let mut allow_roots = Vec::with_capacity(cli.allow_roots.len());
        for root in cli.allow_roots {
            let canonical = root.canonicalize().with_context(|| format!("resolve --allow-root {}", root.display()))?;
            ensure!(canonical.is_dir(), "--allow-root must be a directory: {}", root.display());
            if !allow_roots.contains(&canonical) {
                allow_roots.push(canonical);
            }
        }

        let executor = Executor::parse(&cli.executor)?;
        let allow_executors = if cli.allow_executors.is_empty() {
            vec![executor]
        } else {
            let mut deduped = Vec::with_capacity(cli.allow_executors.len());
            for raw in &cli.allow_executors {
                let parsed = Executor::parse(raw)?;
                if !deduped.contains(&parsed) {
                    deduped.push(parsed);
                }
            }
            deduped
        };
        ensure!(
            allow_executors.contains(&executor),
            "--allow-executor must include the default --executor '{}'",
            executor.as_str()
        );

        if let Some(model) = &cli.model {
            ensure!(
                !model.trim().is_empty() && !model.contains('\0'),
                "--model must be nonempty and cannot contain NUL"
            );
        }
        for pattern in &cli.allow_models {
            ensure!(
                !pattern.trim().is_empty() && !pattern.contains('\0'),
                "--allow-model must be nonempty and cannot contain NUL"
            );
        }
        if allow_executors.contains(&Executor::Agy) {
            ensure!(
                cli.model.is_some() || !cli.allow_models.is_empty() || cli.allow_any_model,
                "executor 'agy' requires --model, --allow-model, or --allow-any-model"
            );
        }

        if let Some(effort) = &cli.effort {
            executor.validate_effort(effort)?;
        }

        let write_policy = match cli.write_check {
            Some(check) => {
                let write_repo = repo.as_ref().context("--write-check requires --repo")?;
                ensure!(!cli.write_paths.is_empty(), "--write-check requires at least one --write-path");
                ensure!(
                    allow_executors.contains(&Executor::Codex),
                    "--write-check requires 'codex' to be an allowed executor"
                );
                ensure!(check.is_absolute(), "--write-check must be an absolute executable path");
                let check = check.canonicalize().context("resolve --write-check")?;
                let metadata = check.metadata().context("read --write-check metadata")?;
                ensure!(
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 && !check.starts_with(write_repo),
                    "--write-check must be an executable file outside the configured checkout"
                );
                ensure!(
                    cli.write_paths.iter().all(|path| relative_path(path)),
                    "--write-path must be a relative path within the checkout"
                );
                Some(WritePolicy { repo: write_repo.clone(), check, paths: cli.write_paths })
            }
            None => {
                ensure!(cli.write_paths.is_empty(), "--write-path requires --write-check");
                None
            }
        };

        Ok(Self {
            herder,
            repo,
            allow_roots,
            executor,
            allow_executors,
            model: cli.model,
            allow_models: cli.allow_models,
            allow_any_model: cli.allow_any_model,
            effort: cli.effort,
            write_policy,
        })
    }

    pub fn has_write_policy(&self) -> bool {
        self.write_policy.is_some()
    }

    pub(super) fn resolve_repo(&self, requested: Option<&Path>) -> Result<PathBuf> {
        let Some(requested) = requested else {
            return self.repo.clone().context("repo is required when server has no default --repo");
        };
        ensure!(
            !requested.as_os_str().is_empty() && !requested.as_os_str().as_encoded_bytes().contains(&0),
            "repo must be nonempty and cannot contain NUL"
        );
        ensure!(requested.is_absolute(), "repo must be an absolute directory path");
        let canonical = requested.canonicalize().with_context(|| format!("resolve repo {}", requested.display()))?;
        ensure!(canonical.is_dir(), "repo must be an existing directory");
        let authorized = self.repo.as_deref() == Some(canonical.as_path())
            || self.allow_roots.iter().any(|root| canonical.starts_with(root));
        ensure!(authorized, "repo is outside the server's configured --repo and --allow-root policy");
        Ok(canonical)
    }

    pub(super) fn resolve_route(
        &self,
        executor: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<ResolvedRoute> {
        let executor = match executor {
            Some(raw) => Executor::parse(raw)?,
            None => self.executor,
        };
        ensure!(
            self.allow_executors.contains(&executor),
            "executor '{}' is not permitted by the server's --allow-executor policy",
            executor.as_str()
        );

        let model = match model {
            Some(requested) => {
                ensure!(
                    !requested.trim().is_empty() && !requested.contains('\0'),
                    "model must be nonempty and cannot contain NUL"
                );
                ensure!(
                    self.is_model_allowed(requested),
                    "model {requested:?} is not permitted by the server's model policy"
                );
                Some(requested.to_owned())
            }
            None => self.model.clone(),
        };
        if executor == Executor::Agy {
            ensure!(model.is_some(), "executor 'agy' requires a model");
        }

        let effort = match effort {
            Some(requested) => {
                executor.validate_effort(requested)?;
                Some(requested.to_owned())
            }
            None if executor == self.executor => self.effort.clone(),
            None => self
                .effort
                .as_deref()
                .filter(|default_effort| executor.validate_effort(default_effort).is_ok())
                .map(str::to_owned),
        };

        Ok(ResolvedRoute { executor, model, effort })
    }

    fn is_model_allowed(&self, model: &str) -> bool {
        self.allow_any_model
            || self.model.as_deref() == Some(model)
            || self.allow_models.iter().any(|pattern| model_glob_match(pattern, model))
    }
}

pub(super) fn relative_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return false;
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(name) if name != ".git" => has_normal = true,
            Component::CurDir => {}
            _ => return false,
        }
    }
    has_normal
}

pub(super) fn normalize_relative_path(path: &Path) -> PathBuf {
    path.components().filter(|component| !matches!(component, Component::CurDir)).collect()
}

fn model_glob_match(pattern: &str, value: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let val: Vec<char> = value.chars().collect();
    let (mut p, mut v) = (0usize, 0usize);
    let (mut star_p, mut star_v) = (None, 0usize);
    while v < val.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == val[v]) {
            p += 1;
            v += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star_p = Some(p);
            star_v = v;
            p += 1;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_v += 1;
            v = star_v;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::{fs, os::unix::fs::PermissionsExt};
    use tempfile::TempDir;

    struct TestEnv {
        _dir: TempDir,
        root: PathBuf,
        herder: PathBuf,
        repo: PathBuf,
        check: PathBuf,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let herder = root.join("herder");
            fs::write(&herder, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&herder, fs::Permissions::from_mode(0o755)).unwrap();
            let repo = root.join("repo");
            fs::create_dir(&repo).unwrap();
            let check = root.join("check");
            fs::write(&check, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&check, fs::Permissions::from_mode(0o755)).unwrap();
            Self { _dir: dir, root, herder, repo, check }
        }

        fn parse(&self, extra: &[&str]) -> Result<CliArgs, clap::Error> {
            let mut argv = vec!["herder-mcp".to_owned(), "--herder".to_owned(), self.herder.display().to_string()];
            argv.extend(extra.iter().map(|arg| (*arg).to_owned()));
            CliArgs::try_parse_from(argv)
        }

        fn build(&self, extra: &[&str]) -> Result<Companion> {
            Companion::from_cli(self.parse(extra).unwrap())
        }
    }

    #[test]
    fn cli_backward_compatibility_and_startup_validation() {
        let env = TestEnv::new();
        let repo = env.repo.display().to_string();
        let check = env.check.display().to_string();

        // v0.12.0 read-only flags still parse and validate cleanly.
        let v12 = env.build(&["--repo", &repo, "--model", "gpt-5.4", "--effort", "high"]).unwrap();
        assert_eq!(v12.repo.as_deref(), Some(env.repo.as_path()));
        assert_eq!(v12.executor, Executor::Codex);
        assert_eq!(v12.allow_executors, vec![Executor::Codex]);
        assert_eq!(v12.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(v12.effort.as_deref(), Some("high"));
        assert!(!v12.has_write_policy());

        // v0.12.0 write-enabled flags still parse and validate cleanly.
        let v12_write = env
            .build(&[
                "--repo",
                &repo,
                "--model",
                "gpt-5.4",
                "--effort",
                "high",
                "--write-check",
                &check,
                "--write-path",
                "src",
            ])
            .unwrap();
        assert_eq!(v12_write.write_policy.as_ref().map(|p| p.check.as_path()), Some(env.check.as_path()));

        // Neither --repo nor --allow-root is rejected at CLI parse time.
        assert!(env.parse(&[]).is_err());

        // --allow-root without --repo is valid and deduplicates canonical roots.
        let roots_only = env.build(&["--allow-root", &repo, "--allow-root", &repo]).unwrap();
        assert!(roots_only.repo.is_none());
        assert_eq!(roots_only.allow_roots, vec![env.repo.clone()]);

        // --write-check without --repo (only --allow-root) is rejected by clap.
        assert!(env.parse(&["--allow-root", &repo, "--write-check", &check, "--write-path", "src"]).is_err());

        // --write-check when codex is not allowed is rejected by validate.
        let err = env
            .build(&["--repo", &repo, "--executor", "vibe", "--write-check", &check, "--write-path", "src"])
            .unwrap_err();
        assert!(err.to_string().contains("codex"));

        // --allow-executor must include default --executor.
        let err = env.build(&["--repo", &repo, "--executor", "vibe", "--allow-executor", "codex"]).unwrap_err();
        assert!(err.to_string().contains("--allow-executor must include"));

        // agy requires a model policy (--model, --allow-model, or --allow-any-model).
        assert!(env.build(&["--repo", &repo, "--executor", "agy"]).unwrap_err().to_string().contains("agy"));
        assert!(
            env.build(&[
                "--repo",
                &repo,
                "--executor",
                "codex",
                "--allow-executor",
                "codex",
                "--allow-executor",
                "agy"
            ])
            .unwrap_err()
            .to_string()
            .contains("agy")
        );
        env.build(&["--repo", &repo, "--executor", "agy", "--allow-model", "gemini-*"]).unwrap();

        // Invalid startup executor + effort combinations are rejected.
        for (exec, effort, extra) in [
            ("codex", "off", &[][..]),
            ("claude", "off", &[][..]),
            ("vibe", "ultra", &[][..]),
            ("agy", "high", &["--model", "gemini-4-neon-high"][..]),
        ] {
            let mut flags = vec!["--repo", &repo, "--executor", exec, "--effort", effort];
            flags.extend_from_slice(extra);
            assert!(env.build(&flags).is_err(), "expected startup rejection for {exec}+{effort}");
        }

        // Vibe allows --effort off at startup.
        env.build(&["--repo", &repo, "--executor", "vibe", "--effort", "off"]).unwrap();

        // Non-directory --allow-root is rejected.
        assert!(env.build(&["--allow-root", &check]).unwrap_err().to_string().contains("must be a directory"));
    }

    #[test]
    fn resolve_repo_enforces_component_boundaries_and_symlinks() {
        let env = TestEnv::new();
        let proj = env.root.join("proj");
        let subrepo = proj.join("subrepo");
        let sibling_evil = env.root.join("proj-evil");
        let file_inside = proj.join("README.md");
        fs::create_dir_all(&subrepo).unwrap();
        fs::create_dir(&sibling_evil).unwrap();
        fs::write(&file_inside, "hello").unwrap();
        let escape_link = proj.join("escape");
        std::os::unix::fs::symlink(&sibling_evil, &escape_link).unwrap();

        let proj_str = proj.display().to_string();
        let server = env.build(&["--allow-root", &proj_str]).unwrap();

        assert!(server.resolve_repo(None).unwrap_err().to_string().contains("repo is required"));
        assert_eq!(server.resolve_repo(Some(&proj)).unwrap(), proj);
        assert_eq!(server.resolve_repo(Some(&subrepo)).unwrap(), subrepo);

        assert!(server.resolve_repo(Some(&sibling_evil)).is_err());
        assert!(server.resolve_repo(Some(&proj.join("../proj-evil"))).is_err());
        assert!(server.resolve_repo(Some(&escape_link)).is_err());
        assert!(server.resolve_repo(Some(Path::new("relative/dir"))).is_err());
        assert!(server.resolve_repo(Some(&file_inside)).is_err());

        let pinned = env.build(&["--repo", &proj_str]).unwrap();
        assert_eq!(pinned.resolve_repo(None).unwrap(), proj);
        assert_eq!(pinned.resolve_repo(Some(&proj)).unwrap(), proj);
        assert!(pinned.resolve_repo(Some(&subrepo)).is_err());
    }

    #[test]
    fn resolve_route_enforces_executors_models_and_efforts() {
        let env = TestEnv::new();
        let repo = env.repo.display().to_string();
        let server = env
            .build(&[
                "--repo",
                &repo,
                "--executor",
                "codex",
                "--allow-executor",
                "codex",
                "--allow-executor",
                "vibe",
                "--allow-executor",
                "agy",
                "--model",
                "gpt-5.4",
                "--allow-model",
                "mistral-*",
                "--allow-model",
                "gemini-?-*-high",
                "--effort",
                "high",
            ])
            .unwrap();

        assert_eq!(
            server.resolve_route(None, None, None).unwrap(),
            ResolvedRoute { executor: Executor::Codex, model: Some("gpt-5.4".into()), effort: Some("high".into()) }
        );
        assert!(server.resolve_route(Some("claude"), None, None).is_err());
        assert!(server.resolve_route(Some("unknown"), None, None).is_err());

        assert_eq!(
            server.resolve_route(Some("vibe"), Some("mistral-large-4-0"), Some("off")).unwrap().effort,
            Some("off".into())
        );
        assert_eq!(
            server.resolve_route(Some("agy"), Some("gemini-4-neon-high"), None).unwrap(),
            ResolvedRoute { executor: Executor::Agy, model: Some("gemini-4-neon-high".into()), effort: None }
        );
        assert!(server.resolve_route(Some("vibe"), Some("claude-opus"), None).is_err());
        assert!(server.resolve_route(Some("codex"), Some(""), None).is_err());

        for level in ["low", "medium", "high", "xhigh", "max", "ultra"] {
            assert!(server.resolve_route(Some("codex"), None, Some(level)).is_ok(), "codex+{level}");
        }
        assert!(server.resolve_route(Some("codex"), None, Some("off")).is_err());

        for level in ["off", "low", "medium", "high", "xhigh", "max"] {
            assert!(server.resolve_route(Some("vibe"), Some("mistral-large"), Some(level)).is_ok(), "vibe+{level}");
        }
        assert!(server.resolve_route(Some("vibe"), Some("mistral-large"), Some("ultra")).is_err());

        for level in ["off", "low", "high"] {
            assert!(server.resolve_route(Some("agy"), Some("gemini-4-neon-high"), Some(level)).is_err(), "agy+{level}");
        }

        let no_default_model = env.build(&["--repo", &repo, "--executor", "agy", "--allow-model", "gemini-*"]).unwrap();
        assert!(no_default_model.resolve_route(Some("agy"), None, None).is_err());
        assert!(no_default_model.resolve_route(Some("agy"), Some("gemini-4-neon-high"), None).is_ok());

        let claude_server = env.build(&["--repo", &repo, "--executor", "claude", "--allow-any-model"]).unwrap();
        for level in ["low", "medium", "high", "xhigh", "max", "ultra"] {
            assert!(claude_server.resolve_route(Some("claude"), Some("claude-opus-4-6"), Some(level)).is_ok());
        }
        assert!(claude_server.resolve_route(Some("claude"), Some("claude-opus-4-6"), Some("off")).is_err());
    }

    #[test]
    fn relative_path_rejects_git_escapes_and_empty_while_allowing_curdir() {
        for valid in ["src", "./src", "./src/foo", "src/./foo", ".gitignore"] {
            assert!(relative_path(Path::new(valid)), "expected valid relative path: {valid:?}");
        }
        for invalid in [
            "",
            "a\0b",
            ".",
            "./",
            ".git",
            "./.git",
            "sub/.git",
            "sub/.git/config",
            "../src",
            "src/../other",
            "/abs",
            "/",
        ] {
            assert!(!relative_path(Path::new(invalid)), "expected rejected path: {invalid:?}");
        }

        let env = TestEnv::new();
        let repo = env.repo.display().to_string();
        let check = env.check.display().to_string();
        for bad_write_path in [".git", "sub/.git", "../src", "/abs", "."] {
            assert!(
                env.build(&["--repo", &repo, "--write-check", &check, "--write-path", bad_write_path]).is_err(),
                "expected --write-path {bad_write_path:?} to be rejected"
            );
        }
        let with_curdir = env
            .build(&["--repo", &repo, "--write-check", &check, "--write-path", "./src"])
            .unwrap()
            .write_policy
            .unwrap();
        let plain = env
            .build(&["--repo", &repo, "--write-check", &check, "--write-path", "src"])
            .unwrap()
            .write_policy
            .unwrap();
        for policy in [&plain, &with_curdir] {
            assert!(policy.allows_path(Path::new("src")));
            assert!(policy.allows_path(Path::new("./src")));
            assert!(policy.allows_path(Path::new("src/foo")));
            assert!(policy.allows_path(Path::new("./src/foo")));
            assert!(policy.allows_path(Path::new("src/./foo")));
            assert!(!policy.allows_path(Path::new("./src-other")));
            assert!(!policy.allows_path(Path::new("src/.git")));
            assert!(!policy.allows_path(Path::new("src/../other")));
            assert!(!policy.allows_path(Path::new(".")));
        }
    }

    #[test]
    fn resolve_route_drops_incompatible_default_effort_when_switching_executors() {
        let env = TestEnv::new();
        let repo = env.repo.display().to_string();

        let codex_ultra = env
            .build(&[
                "--repo",
                &repo,
                "--executor",
                "codex",
                "--allow-executor",
                "codex",
                "--allow-executor",
                "vibe",
                "--allow-model",
                "mistral-*",
                "--effort",
                "ultra",
            ])
            .unwrap();
        assert_eq!(
            codex_ultra.resolve_route(None, None, None).unwrap(),
            ResolvedRoute { executor: Executor::Codex, model: None, effort: Some("ultra".into()) }
        );
        assert_eq!(
            codex_ultra.resolve_route(Some("vibe"), Some("mistral-large"), None).unwrap(),
            ResolvedRoute { executor: Executor::Vibe, model: Some("mistral-large".into()), effort: None }
        );
        assert!(codex_ultra.resolve_route(Some("vibe"), Some("mistral-large"), Some("ultra")).is_err());

        let vibe_off = env
            .build(&[
                "--repo",
                &repo,
                "--executor",
                "vibe",
                "--allow-executor",
                "vibe",
                "--allow-executor",
                "codex",
                "--effort",
                "off",
            ])
            .unwrap();
        assert_eq!(
            vibe_off.resolve_route(None, None, None).unwrap(),
            ResolvedRoute { executor: Executor::Vibe, model: None, effort: Some("off".into()) }
        );
        assert_eq!(
            vibe_off.resolve_route(Some("codex"), None, None).unwrap(),
            ResolvedRoute { executor: Executor::Codex, model: None, effort: None }
        );
        assert!(vibe_off.resolve_route(Some("codex"), None, Some("off")).is_err());

        let codex_high = env
            .build(&[
                "--repo",
                &repo,
                "--executor",
                "codex",
                "--allow-executor",
                "codex",
                "--allow-executor",
                "vibe",
                "--allow-model",
                "mistral-*",
                "--effort",
                "high",
            ])
            .unwrap();
        assert_eq!(
            codex_high.resolve_route(Some("vibe"), Some("mistral-large"), None).unwrap(),
            ResolvedRoute {
                executor: Executor::Vibe,
                model: Some("mistral-large".into()),
                effort: Some("high".into())
            }
        );
    }

    #[test]
    fn from_cli_rejects_non_executable_herder() {
        let env = TestEnv::new();
        let non_exec = env.root.join("herder-non-exec");
        fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        let cli = CliArgs::try_parse_from([
            "herder-mcp",
            "--herder",
            &non_exec.display().to_string(),
            "--repo",
            &env.repo.display().to_string(),
        ])
        .unwrap();
        let err = Companion::from_cli(cli).unwrap_err();
        assert_eq!(err.to_string(), "--herder must be an executable file");
    }

    #[test]
    fn model_glob_matching_handles_exact_and_wildcards() {
        assert!(model_glob_match("gpt-5.4", "gpt-5.4"));
        assert!(!model_glob_match("gpt-5.4", "gpt-5.4-mini"));
        assert!(model_glob_match("gpt-5*", "gpt-5"));
        assert!(model_glob_match("gpt-5*", "gpt-5.4-mini"));
        assert!(model_glob_match("*-high", "gemini-4-neon-high"));
        assert!(!model_glob_match("*-high", "gemini-4-neon-low"));
        assert!(model_glob_match("vertex_ai/*", "vertex_ai/gemini-4-neon"));
        assert!(model_glob_match("ollama:*", "ollama:qwen3"));
        assert!(model_glob_match("gpt-5.?", "gpt-5.4"));
        assert!(!model_glob_match("gpt-5.?", "gpt-5.40"));
        assert!(model_glob_match("*opus*", "claude-opus-4-6"));
        assert!(!model_glob_match("*a*a*a*a*b", "aaaaaaaaaaaaaaaaaaaaaaaaac"));
    }
}

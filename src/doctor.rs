use crate::{
    domain::Executor,
    process::{self, Script},
    scripts::ScriptExecutor,
};
use anyhow::{Result, anyhow};
use clap::ValueEnum;
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Serialize)]
pub struct Doctor {
    pub executors: Vec<ExecutorChecks>,
    pub claude_profile: Option<String>,
    pub profile_resolution: &'static str,
    pub rex: CheckStatus,
}

#[derive(Serialize)]
pub struct ExecutorChecks {
    pub executor: Executor,
    pub checks: Vec<DoctorCheck>,
}

#[derive(Serialize)]
pub struct DoctorCheck {
    pub item: String,
    #[serde(flatten)]
    pub status: CheckStatus,
}

pub enum CheckStatus {
    Present,
    Missing(String),
}

impl CheckStatus {
    fn from_probe(present: bool, fix: impl FnOnce() -> String) -> Self {
        if present { Self::Present } else { Self::Missing(fix()) }
    }
}

impl Serialize for CheckStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let fix = match self {
            Self::Present => None,
            Self::Missing(fix) => Some(fix),
        };
        serde_json::json!({"ok": fix.is_none(), "fix": fix}).serialize(serializer)
    }
}

pub fn run(executor: Option<Executor>, profile: Option<PathBuf>) -> Result<(Doctor, i32)> {
    let profile = process::profile(profile)?
        .map(|path| {
            path.into_os_string()
                .into_string()
                .map_err(|_| anyhow!("Claude profile path contains invalid UTF-8 characters"))
        })
        .transpose()?;
    let skills_dir = std::env::var_os("HERDER_SKILLS_DIR")
        .map(|dir| dir.into_string().map_err(|_| anyhow!("HERDER_SKILLS_DIR contains invalid UTF-8 characters")))
        .transpose()?;
    let override_set = skills_dir.is_some();
    let mut executors = vec![];
    for &e in executor.as_ref().map_or(Executor::value_variants(), std::slice::from_ref) {
        let name = e.as_str();
        let adapter = ScriptExecutor::for_executor(e);
        let mut checks = vec![];
        let binaries = match (e == Executor::Claude, override_set) {
            (true, true) => vec![name],
            (true, false) => vec![name, "bash"],
            (false, _) => vec![name, "bash", "jq"],
        };
        for exe in binaries {
            let status = CheckStatus::from_probe(process::on_path(exe), || {
                format!("install {exe} and put its executable on PATH")
            });
            checks.push(DoctorCheck { item: exe.into(), status });
        }
        if let Some(dir) = &skills_dir {
            let mut scripts = vec![Script::CheckBrief, Script::CollectEvidence];
            if let Some(adapter) = adapter {
                scripts.extend([adapter.launch_script, adapter.status_script]);
                scripts.extend(adapter.resume_script);
            }
            for script in scripts {
                // Joined like `Path::join`, so the item names the program `process::script` runs.
                let separator = if dir.is_empty() || dir.ends_with('/') { "" } else { "/" };
                let path = format!("{dir}{separator}{}", script.relative_path());
                let path_ref = Path::new(&path);
                if script.has_embedded_fallback()
                    && std::fs::symlink_metadata(path_ref).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    checks.push(DoctorCheck {
                        item: format!("{} (embedded fallback)", script.relative_path()),
                        status: CheckStatus::Present,
                    });
                } else {
                    let status = CheckStatus::from_probe(process::executable(path_ref), || {
                        format!("restore executable {path} or set HERDER_SKILLS_DIR to the skills directory")
                    });
                    checks.push(DoctorCheck { item: path, status });
                }
            }
        } else {
            checks.push(DoctorCheck { item: "scripts (embedded)".into(), status: CheckStatus::Present });
        }
        executors.push(ExecutorChecks { executor: e, checks });
    }
    let healthy = executors.iter().flat_map(|e| &e.checks).all(|c| matches!(c.status, CheckStatus::Present));
    let rex = process::checked(Command::new("rex").args(["--autostart=false", "whoami", "--json"]));
    let rex = CheckStatus::from_probe(rex.is_ok(), || "Rex is optional; install and start it to use --pane".into());
    let data =
        Doctor { executors, claude_profile: profile, profile_resolution: "--profile > CLAUDE_CONFIG_DIR > none", rex };
    Ok((data, if healthy { 0 } else { 1 }))
}

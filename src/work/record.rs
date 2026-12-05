use crate::store::{self, Store};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::ErrorKind,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
pub(crate) struct Coordinator {
    pub(super) revision: u64,
    pub(super) assignment: Option<Assignment>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Assignment {
    pub(super) task: String,
    pub(super) owner: String,
    pub(super) assigned_at: String,
    pub(super) link: Option<Link>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Link {
    pub(super) run_id: String,
    pub(super) attempt: NonZeroU32,
    pub(super) linked_at: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StepKind {
    Step,
    Blocked,
}

impl StepKind {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Step => "step",
            Self::Blocked => "blocker",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Step {
    pub(super) attempt: NonZeroU32,
    pub(super) actor: String,
    pub(super) kind: StepKind,
    pub(super) text: String,
    pub(super) updated_at: String,
    pub(super) needs: Option<String>,
    pub(super) block: Option<Block>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Block {
    pub(super) started_at: String,
    pub(super) ended_at: Option<String>,
}

pub(super) const STEP_FILE: &str = "work-step.json";

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| path.display().to_string())?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| path.display().to_string()),
    }
}

pub(super) fn assignment_path(store: &Store, repo: &Path, goal: &str) -> PathBuf {
    let address = Sha256::new().chain_update(repo.as_os_str().as_encoded_bytes()).chain_update([0]).chain_update(goal);
    store.root().join("work").join(format!("{:x}.json", address.finalize()))
}

pub(super) enum Edit {
    Assign(Assignment),
    Clear,
    Link(Link),
}

/// The lock has a stable inode across atomic replacements of the assignment.
pub(super) fn change_assignment(path: &Path, expected: u64, edit: Edit) -> Result<Coordinator> {
    fs::create_dir_all(path.parent().context("assignment path must have a parent")?)?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(path.with_extension("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            bail!("another Herder command is changing this assignment; rerun work show")
        }
        Err(fs::TryLockError::Error(error)) => return Err(error).context("lock goal assignment"),
    }
    let current = read::<Coordinator>(path)?.unwrap_or(Coordinator { revision: 0, assignment: None });
    let revision = current.revision;
    // Replacement clears the link and advances the revision, so only the immediately
    // preceding edit could have published this exact link from an older revision.
    if let Edit::Link(desired) = &edit
        && (revision == expected || expected.checked_add(1) == Some(revision))
        && current
            .assignment
            .as_ref()
            .and_then(|assignment| assignment.link.as_ref())
            .is_some_and(|link| link.run_id == desired.run_id && link.attempt == desired.attempt)
    {
        return Ok(current);
    }
    if revision != expected {
        let detail = current.assignment.as_ref().map_or_else(
            || "no assignment".to_owned(),
            |assignment| format!("task {:?}, owner {:?}", assignment.task, assignment.owner),
        );
        bail!(
            "assignment revision conflict: expected {expected}, current revision is {revision} ({detail}); rerun work show"
        );
    }
    let assignment = match edit {
        Edit::Assign(assignment) => Some(assignment),
        Edit::Clear => {
            ensure!(current.assignment.is_some(), "no assignment to clear");
            None
        }
        Edit::Link(link) => {
            let mut assignment = current.assignment.context("declare the next assignment with work assign first")?;
            assignment.link = Some(link);
            Some(assignment)
        }
    };
    let revision = revision.checked_add(1).context("assignment revision exhausted")?;
    let next = Coordinator { revision, assignment };
    store::atomic(path, &serde_json::to_vec_pretty(&next)?)?;
    Ok(next)
}

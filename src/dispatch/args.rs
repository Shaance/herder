use crate::{
    cli::DispatchArgs,
    domain::{ArmSpec, DispatchMode, Executor, validate_codex_review_extra},
};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedArm {
    pub executor: Executor,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub extra: Vec<String>,
    pub label: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DispatchPlan {
    Single(ResolvedArm),
    Matrix(Vec<ResolvedArm>),
}

fn validate_arm(
    mode: DispatchMode,
    spec: ArmSpec,
    base_extra: &[String],
    accept_with: &Option<PathBuf>,
    label: String,
) -> Result<ResolvedArm, String> {
    let ArmSpec { executor, model, effort } = spec;
    let mut extra = base_extra.to_vec();
    if accept_with.is_some() {
        extra.extend(["--sandbox".into(), "workspace-write".into()]);
    }
    if let Some(level) = effort.as_deref() {
        executor.validate_effort(level, &extra)?;
    }
    if executor == Executor::Agy {
        if !extra.is_empty() {
            return Err("agy does not accept extra arguments after --".into());
        }
        if model.as_deref().is_none_or(|slug| slug.trim().is_empty()) {
            return Err("agy requires --model with a model slug, such as gemini-4-neon-high".into());
        }
        if mode == DispatchMode::Review {
            extra.extend(["--mode".into(), "plan".into()]);
        }
    }
    if executor == Executor::Codex && mode == DispatchMode::Review {
        validate_codex_review_extra(&mut extra)?;
    }
    Ok(ResolvedArm { executor, model, effort, extra, label })
}

pub(super) fn validate(args: &mut DispatchArgs, handoff: bool, checks: &[String]) -> Result<DispatchPlan, String> {
    let raw_arms = std::mem::take(&mut args.arms);
    let model = std::mem::take(&mut args.model);
    let base_extra = std::mem::take(&mut args.extra);
    let DispatchArgs {
        mode,
        executor,
        ref effort,
        ref profile,
        pane,
        ref request_id,
        ref accept_with,
        ref expected_head,
        ref expected_branch,
        ref worktree,
        ..
    } = *args;

    let from_arms = !raw_arms.is_empty();
    let specs: Vec<(ArmSpec, String)> = if from_arms {
        raw_arms
            .into_iter()
            .map(|raw| {
                let spec = ArmSpec::parse(&raw)?;
                let label = spec.display_slug();
                Ok((spec, label))
            })
            .collect::<Result<Vec<_>, String>>()?
    } else {
        let executor = executor.ok_or_else(|| "dispatch requires --executor or --arm".to_owned())?;
        if model.is_empty() {
            vec![(ArmSpec { executor, model: None, effort: effort.clone() }, executor.as_str().to_owned())]
        } else {
            model
                .into_iter()
                .map(|m| (ArmSpec { executor, model: Some(m.clone()), effort: effort.clone() }, m))
                .collect()
        }
    };

    let multi = specs.len() > 1;
    if !checks.is_empty() && multi {
        return Err("--check requires a single dispatch".into());
    }
    if request_id.is_some() && (handoff || pane || !checks.is_empty() || multi) {
        return Err("--request-id requires one dispatch without --pane or --check".into());
    }
    if (expected_head.is_some() || expected_branch.is_some())
        && accept_with.is_none()
        && worktree.is_none()
        && (mode != DispatchMode::Review || handoff || multi)
    {
        return Err("checkout pins require a single review dispatch or --accept-with".into());
    }
    if accept_with.is_some() && worktree.is_some() {
        return Err("--worktree cannot be combined with --accept-with".into());
    }
    if accept_with.is_some()
        && (multi || mode != DispatchMode::Direct || specs[0].0.executor != Executor::Codex || !base_extra.is_empty())
    {
        return Err("--accept-with requires a direct Codex dispatch without native extra arguments".into());
    }
    if checks.iter().any(|check| check.trim().is_empty()) {
        return Err("--check requires a nonempty shell command".into());
    }
    if profile.is_some() && !specs.iter().any(|(spec, _)| spec.executor == Executor::Claude) {
        return Err("--profile applies only to Claude".into());
    }
    if args.no_inherit_trust && !specs.iter().any(|(spec, _)| spec.executor == Executor::Claude) {
        return Err("--no-inherit-trust applies only to Claude".into());
    }

    let mut resolved = specs
        .into_iter()
        .map(|(spec, label)| validate_arm(mode, spec, &base_extra, accept_with, label))
        .collect::<Result<Vec<_>, String>>()?;

    if resolved.len() == 1 {
        return Ok(DispatchPlan::Single(resolved.remove(0)));
    }
    if handoff {
        return Err(if from_arms {
            "a handoff continues one conversation; pass --arm at most once".into()
        } else {
            "a handoff continues one conversation; pass --model at most once".into()
        });
    }
    if mode != DispatchMode::Review && worktree.is_none() {
        return Err(if from_arms {
            "multiple arms require --mode review or --worktree".into()
        } else {
            "repeat --model only with --mode review; a writer runs one model".into()
        });
    }
    let has_duplicate = resolved.iter().enumerate().any(|(i, arm)| {
        resolved[..i]
            .iter()
            .any(|prev| prev.executor == arm.executor && prev.model == arm.model && prev.effort == arm.effort)
    });
    if has_duplicate {
        return Err(if from_arms {
            "each repeated --arm must specify a distinct executor, model, and effort".into()
        } else {
            "each repeated --model must name a different model".into()
        });
    }
    Ok(DispatchPlan::Matrix(resolved))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args() -> DispatchArgs {
        DispatchArgs {
            mode: DispatchMode::Direct,
            executor: None,
            arms: vec![],
            brief: PathBuf::from("brief.md"),
            repo: PathBuf::from("."),
            model: vec![],
            effort: None,
            goal: None,
            name: None,
            profile: None,
            pane: false,
            paths: vec![],
            request_id: None,
            accept_with: None,
            expected_head: None,
            expected_branch: None,
            worktree: None,
            no_inherit_trust: false,
            time_limit: None,
            extra: vec![],
        }
    }

    #[test]
    fn arm_spec_parses_colons_slashes_and_optional_model_or_effort() {
        let a = ArmSpec::parse("codex:gpt-5.4@high").unwrap();
        assert_eq!(
            a,
            ArmSpec { executor: Executor::Codex, model: Some("gpt-5.4".into()), effort: Some("high".into()) }
        );
        assert_eq!(a.display_slug(), "codex-gpt-5.4@high");

        let b = ArmSpec::parse("vibe:vertex_ai/gemini-4-neon@xhigh").unwrap();
        assert_eq!(
            b,
            ArmSpec {
                executor: Executor::Vibe,
                model: Some("vertex_ai/gemini-4-neon".into()),
                effort: Some("xhigh".into()),
            }
        );
        assert_eq!(b.display_slug(), "vibe-vertex_ai-gemini-4-neon@xhigh");

        let c = ArmSpec::parse("vibe:ollama:qwen3@low").unwrap();
        assert_eq!(
            c,
            ArmSpec { executor: Executor::Vibe, model: Some("ollama:qwen3".into()), effort: Some("low".into()) }
        );
        assert_eq!(c.display_slug(), "vibe-ollama-qwen3@low");

        let d = ArmSpec::parse("vibe:@low").unwrap();
        assert_eq!(d, ArmSpec { executor: Executor::Vibe, model: None, effort: Some("low".into()) });
        assert_eq!(d.display_slug(), "vibe@low");

        let e = ArmSpec::parse("claude:opus").unwrap();
        assert_eq!(e, ArmSpec { executor: Executor::Claude, model: Some("opus".into()), effort: None });
        assert_eq!(e.display_slug(), "claude-opus");

        assert!(ArmSpec::parse("vibe:").unwrap_err().contains("arm requires a model or @effort"));
        assert!(ArmSpec::parse("vibe:model@").unwrap_err().contains("missing effort"));
        assert!(ArmSpec::parse("vibe:model@bogus").unwrap_err().contains("invalid effort"));
        assert!(ArmSpec::parse("unknown:m").unwrap_err().contains("unknown executor"));
        assert!(ArmSpec::parse("codex").unwrap_err().contains("expected <executor>:<model>[@<effort>]"));
    }

    #[test]
    fn vibe_effort_accepts_off_to_max_and_rejects_ultra_or_thinking_conflict() {
        for level in ["off", "low", "medium", "high", "xhigh", "max"] {
            let mut args = base_args();
            args.executor = Some(Executor::Vibe);
            args.effort = Some(level.into());
            let DispatchPlan::Single(arm) = validate(&mut args, false, &[]).unwrap() else { panic!("expected single") };
            assert_eq!(arm.effort.as_deref(), Some(level));
        }

        let mut ultra = base_args();
        ultra.executor = Some(Executor::Vibe);
        ultra.effort = Some("ultra".into());
        assert!(validate(&mut ultra, false, &[]).unwrap_err().contains("Vibe does not support --effort ultra"));

        for extra in [vec!["--thinking".into(), "medium".into()], vec!["--thinking=medium".into()]] {
            let mut conflict = base_args();
            conflict.executor = Some(Executor::Vibe);
            conflict.effort = Some("high".into());
            conflict.extra = extra;
            assert_eq!(
                validate(&mut conflict, false, &[]).unwrap_err(),
                "--effort conflicts with native --thinking arguments after --"
            );
        }
    }

    #[test]
    fn codex_and_claude_reject_effort_off() {
        for executor in [Executor::Codex, Executor::Claude] {
            let mut args = base_args();
            args.executor = Some(executor);
            args.effort = Some("off".into());
            assert!(validate(&mut args, false, &[]).unwrap_err().contains("does not support --effort off"));
        }
    }

    #[test]
    fn arm_matrix_validates_cross_executor_duplicates_profile_and_mode() {
        let mut args = base_args();
        args.mode = DispatchMode::Review;
        args.profile = Some(PathBuf::from("/tmp/claude-prof"));
        args.arms = vec!["vibe:m1@low".into(), "codex:gpt-5.4@high".into(), "claude:opus@max".into()];
        let DispatchPlan::Matrix(arms) = validate(&mut args, false, &[]).unwrap() else { panic!("expected matrix") };
        assert_eq!(arms.len(), 3);
        assert_eq!(arms[0].executor, Executor::Vibe);
        assert_eq!(arms[0].extra, Vec::<String>::new());
        assert_eq!(arms[1].executor, Executor::Codex);
        assert_eq!(arms[1].extra, vec!["--sandbox", "read-only"]);
        assert_eq!(arms[2].executor, Executor::Claude);

        // Duplicate arms rejected.
        let mut dup = base_args();
        dup.mode = DispatchMode::Review;
        dup.arms = vec!["vibe:m1@low".into(), "vibe:m1@low".into()];
        assert!(validate(&mut dup, false, &[]).unwrap_err().contains("distinct"));

        // Same model with different effort is distinct!
        let mut diff_effort = base_args();
        diff_effort.mode = DispatchMode::Review;
        diff_effort.arms = vec!["vibe:m1@low".into(), "vibe:m1@high".into()];
        assert!(matches!(validate(&mut diff_effort, false, &[]).unwrap(), DispatchPlan::Matrix(_)));

        // Direct mode without --worktree rejects multiple arms.
        let mut direct = base_args();
        direct.mode = DispatchMode::Direct;
        direct.arms = vec!["vibe:m1@low".into(), "codex:m2@high".into()];
        assert!(validate(&mut direct, false, &[]).unwrap_err().contains("multiple arms require --mode review"));

        // --profile rejected if no arm is Claude.
        let mut bad_prof = base_args();
        bad_prof.mode = DispatchMode::Review;
        bad_prof.profile = Some(PathBuf::from("/tmp/claude-prof"));
        bad_prof.arms = vec!["vibe:m1@low".into(), "codex:m2@high".into()];
        assert_eq!(validate(&mut bad_prof, false, &[]).unwrap_err(), "--profile applies only to Claude");
    }

    #[test]
    fn no_inherit_trust_applies_only_to_claude() {
        let mut codex = base_args();
        codex.executor = Some(Executor::Codex);
        codex.worktree = Some("from-head".into());
        codex.no_inherit_trust = true;
        assert_eq!(validate(&mut codex, false, &[]).unwrap_err(), "--no-inherit-trust applies only to Claude");

        let mut claude = base_args();
        claude.executor = Some(Executor::Claude);
        claude.worktree = Some("from-head".into());
        claude.no_inherit_trust = true;
        assert!(matches!(validate(&mut claude, false, &[]).unwrap(), DispatchPlan::Single(_)));
    }

    #[test]
    fn worktree_enables_multi_arm_direct_and_conflicts_with_accept_with() {
        let mut args = base_args();
        args.mode = DispatchMode::Direct;
        args.worktree = Some("from-head".into());
        args.arms = vec!["vibe:m1@low".into(), "codex:m2@high".into()];
        let DispatchPlan::Matrix(arms) = validate(&mut args, false, &[]).unwrap() else { panic!("expected matrix") };
        assert_eq!(arms.len(), 2);

        let mut protected = base_args();
        protected.executor = Some(Executor::Codex);
        protected.request_id = Some("req".into());
        protected.expected_head = Some("HEAD".into());
        protected.accept_with = Some(PathBuf::from("/bin/true"));
        protected.worktree = Some("from-head".into());
        assert_eq!(
            validate(&mut protected, false, &[]).unwrap_err(),
            "--worktree cannot be combined with --accept-with"
        );
    }
}

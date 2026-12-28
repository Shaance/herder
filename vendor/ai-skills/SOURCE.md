# Vendored ai-skills scripts

Six Vibe and Codex adapter scripts come from ai-skills commit
`04ace0831a15ff50ce08a942220f25a9bc9a1b75`:
- `vibe-implementer/scripts/launch_vibe.sh` (Git blob `3b27702e1f190cbb16df5b5ba3598987df4c9f53`)
- `vibe-implementer/scripts/status_vibe.sh` (Git blob `216c0b4bb6ffdd7b5702d7c7900c35650785f5c4`)
- `vibe-implementer/scripts/resume_vibe.sh` (Git blob `184bd5a8e2a7cec532513204d8af649b093a9375`)
- `codex-implementer/scripts/launch_classic.sh` (Git blob `351022ec25bee794b185baf767f72090f4c1e018`)
- `codex-implementer/scripts/status_classic.sh` (Git blob `15d5297b097c9bfb1d13f82eab1e9ec00f99c4a2`)
- `codex-implementer/scripts/resume_classic.sh` (Git blob `d5eb6259837470107c28e6a018f6e3c62ebf9c3f`)

`implementer-core/scripts/check_brief.sh` comes from ai-skills commit
`535591b9094145df94baeb8fa92bf6faba2ebfc8` (Git blob `52e0efd5ec6a57869bf707399fe27f1e538960b7`).
`implementer-core/scripts/collect_evidence.sh` comes from ai-skills commit
`77a2def903cd7989106a6b189ded8cb30fd2ffb5` (Git blob `6eb168748aed016d33caa27447dd5a94442079d1`).
The `agy-review` scripts originate in herder and have no ai-skills copy.
When a `HERDER_SKILLS_DIR` override omits `agy-review/scripts/`, Herder falls
back per script to its embedded `agy-review` copies.

The pinned Codex and Vibe status copies support `HERDER_STATUS_READ_ONLY=1`,
which skips identity-file and report writes. The native Agy adapter implements
the same contract. The adapters read process arguments before falling back to a
signal-zero absence check. If arguments are unavailable and the optional Perl
check cannot confirm absence, status remains unknown. Preserve these changes
when refreshing from upstream.
For `work show`, a `HERDER_SKILLS_DIR` override must opt in by including a
regular `.herder-passive-status-v1` marker and honoring passive status for
each provided adapter. Without the marker, Herder uses its bundled adapters.

Herder-local fix: `launch_vibe.sh` and `resume_vibe.sh` expand the optional
`TRUST_ARGS` array as `${TRUST_ARGS[@]+"${TRUST_ARGS[@]}"}` instead of
`"${TRUST_ARGS[@]}"`. macOS ships bash 3.2, where `set -u` aborts on an empty
array expansion; the guarded form expands to nothing when the caller passed
`--trust` (leaving the array empty) and to the quoted elements otherwise.
Preserve this guard when refreshing from upstream.

Herder-local fix: `status_vibe.sh` guards a `null` `.config.active_model`
(`usage_error`/`config_error` exports write `"config": null` and `"usage": null`)
before indexing `.config.models[$a]`, so `jq` never aborts with "Cannot index
null with null" and the outcome/verdict lines still print. Preserve this guard
when refreshing from upstream.

To refresh, copy the scripts from their chosen ai-skills revisions into the mirrored
directories, retain executable mode 0755, update the recorded revisions, and run the tests.
These files are distributed under herder's MIT OR Apache-2.0 license.

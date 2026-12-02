# Vendored ai-skills scripts

Six scripts come from ai-skills commit `535591b9094145df94baeb8fa92bf6faba2ebfc8`.
`codex-implementer/scripts/resume_classic.sh` comes from ai-skills commit
`19815ef91f5ee908b73638d65970f8a6c21da459` (Git blob `8da7bdfb0b4bc95f9a5361317450f07fe212c7d3`).
`implementer-core/scripts/collect_evidence.sh` comes from ai-skills commit
`77a2def903cd7989106a6b189ded8cb30fd2ffb5` (Git blob `6eb168748aed016d33caa27447dd5a94442079d1`).
The `agy-review` scripts originate in herder and have no ai-skills copy.
A `HERDER_SKILLS_DIR` override must provide them under `agy-review/scripts/`.

Herder patches both the pinned Codex and Vibe status copies to support
`HERDER_STATUS_READ_ONLY=1`, which skips identity-file and report writes.
The native Agy adapter implements the same contract. The patched adapters
read process arguments before falling back to a signal-zero absence check.
If arguments are unavailable and the optional Perl check cannot confirm
absence, status remains unknown. Preserve these changes when refreshing from
upstream.
For `work show`, a `HERDER_SKILLS_DIR` override must opt in by including a
regular `.herder-passive-status-v1` marker and honoring passive status for
each provided adapter. Without the marker, Herder uses its bundled adapters.

To refresh, copy the scripts from their chosen ai-skills revisions into the mirrored
directories, retain executable mode 0755, update the recorded revisions, and run the tests.
These files are distributed under herder's MIT OR Apache-2.0 license.

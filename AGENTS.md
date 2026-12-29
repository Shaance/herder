# AGENTS.md

Read these narrow Herder contracts before designing or editing. Detailed locking, stop, usage, and formal-model invariants live in `src/REVIEW.md`, ADRs in `docs/decisions/`, and the TLA+ check in `.agents/skills/verify-herder/`.

## Core contracts

1. **Host owns policy; Herder owns execution and evidence.** Never pick models, executors, or approval/publish policy inside Herder, and reject extra supervisor/IPC layers unless a concrete multi-executor gap pays for their operational cost (`0001-keep-vibe-cli-adapter`, `0002-mcp-delegation`). Propagating an existing explicit host grant (already recorded for the exact canonical source checkout, never auto-granting de novo) is allowed only when Herder records ownership in `run.json` before mutating external state and revokes only Herder-owned entries on cleanup.
   *Revisit when:* multiple executors share one stable, crash-recoverable protocol.
2. **Scope `unknown` strictly to ambiguous external observations — never deterministic failures.** Reserve `unknown` (with an explicit typed cause) for uncertain live/external evidence (unconfirmed process exit, missing tools like `jq`, identity conflicts, or incomplete/malformed/stale external telemetry — fail closed, never estimate or coerce to `finished`/`stopped`). Deterministic verification, policy, or wire-protocol errors fail explicitly instead of returning `unknown` (e.g., failing scope verification when required changes are absent or out of bounds, or failing wire decoding with an explicit error).
   *Revisit when:* executors provide transactional status and telemetry receipts.
3. **One owner per boundary; make illegal states unrepresentable in Rust types.** Carry checked identities, launch phases, wire outcomes, and attempt transitions in strict Rust types (tagged enums with required per-variant fields, parsed once at the boundary — never flat `Option` bags with silent defaults or unwraps). Reserve `request_id` and write-locks before launch, and refuse verification while a launch or resume awaits identity confirmation.
   *Revisit when:* a boundary collapses to a single variant.
4. **Verify against Git-visible state and host-owned checks, never worker self-reports.** A worker report is never proof: scope verification fingerprints pre-existing dirty paths (and symlinks by target text) against a recorded Git baseline, pins the exact canonical worktree root (not just branch/commit), and runs acceptance checks outside worker control.
   *Revisit when:* workers execute inside hermetic write-restricted sandboxes.
5. **Stay CLI-first, self-contained, and durable across disconnects.** The CLI works standalone without MCP or Rex (`doctor` treats Rex as optional); workers and their job control survive disconnects via detached sessions and canonical run directories. Expose structured data through the CLI's stable additive `{ok, data, error}` JSON envelope so callers never scrape private run files; keep `{ok, data, error}` strictly on the CLI boundary (`herder-mcp` uses native MCP errors, not wrapped CLI envelopes).
   *Revisit when:* standalone CLI usage is retired.

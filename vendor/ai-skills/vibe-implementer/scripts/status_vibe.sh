#!/usr/bin/env bash
# Liveness and outcome readout for a run launched by launch_vibe.sh or
# resume_vibe.sh. Authority order: pid, then live stream growth, then
# out*/export.json. On exit it writes final*.md once (idempotently) from the
# last assistant message and checks the effective model route against an
# explicitly requested thinking level when one was recorded or supplied.
# Usage: status_vibe.sh <run-dir> [suffix]
#   VIBE_IMPLEMENTER_THINKING  optional fallback expected thinking level
set -euo pipefail

RUN_DIR=${1:?usage: status_vibe.sh <run-dir> [suffix]}
SUFFIX=${2:-}
EVENTS="$RUN_DIR/events${SUFFIX}.jsonl"
EXPORT="$RUN_DIR/out${SUFFIX}/export.json"
FINAL="$RUN_DIR/final${SUFFIX}.md"

EXPECT=
if [[ -s "$RUN_DIR/requested-thinking" ]]; then
	EXPECT=$(tr -d '[:space:]' <"$RUN_DIR/requested-thinking" 2>/dev/null || true)
elif [[ -n "${VIBE_IMPLEMENTER_THINKING:-}" ]]; then
	EXPECT=$VIBE_IMPLEMENTER_THINKING
fi

PID=$(cat "$RUN_DIR/run.pid" 2>/dev/null || echo "")
STATE=exited
if [[ "$PID" =~ ^[1-9][0-9]*$ ]]; then
	# A readable, different command means the PID no longer belongs to this run.
	if ARGS=$(ps -p "$PID" -o args= 2>/dev/null) && [[ "$ARGS" == *[![:space:]]* ]]; then
		[[ " $ARGS " == *" $RUN_DIR/out${SUFFIX} "* ]] && STATE=alive
	elif ! perl -e 'exit(kill(0, $ARGV[0]) == 0 && $!{ESRCH} ? 0 : 1)' "$PID" 2>/dev/null; then
		STATE=unknown
	fi
fi
EV=$(wc -c <"$EVENTS" 2>/dev/null | tr -d ' ' || echo 0)
# Seconds since the stream last changed; one readout replaces two growth polls.
AGE=$(perl -e 'my @s = stat shift or exit 1; print time - $s[9]' "$EVENTS" 2>/dev/null || echo none)
if [[ ${HERDER_STATUS_READ_ONLY:-} != 1 && ! -s "$RUN_DIR/session-id" ]]; then
	LATE_ID=$(head -1 "$RUN_DIR/events.jsonl" 2>/dev/null | jq -r '.sessionId // empty' 2>/dev/null || true)
	[[ -n "$LATE_ID" ]] && printf '%s\n' "$LATE_ID" >"$RUN_DIR/session-id"
fi
DENIED=$(jq -r 'select(.type=="callback" and .detail.kind=="approval") | .title' "$EVENTS" 2>/dev/null | sort | uniq -c | tr '\n' ';' || true)

echo "state=$STATE pid=${PID:-none} session=$(cat "$RUN_DIR/session-id" 2>/dev/null || echo none) events_bytes=$EV stream_age_s=$AGE"
[[ -n "$DENIED" ]] && echo "denied approvals (inspect the brief and Vibe configuration): $DENIED"

if [[ "$STATE" == alive ]]; then
	echo "verdict: RUNNING — do not kill; re-check stream growth before calling it stalled"
	exit 0
elif [[ "$STATE" == unknown ]]; then
	echo "verdict: UNKNOWN (worker process could not be inspected)"
	exit 0
fi
if [[ ! -s "$EXPORT" ]]; then
	echo "verdict: DIED — no export.json; inspect stderr and the worktree before retrying"
	grep -v 'macOS Keychain' "$RUN_DIR/stderr${SUFFIX}.log" 2>/dev/null | tail -5 || true
	exit 0
fi

# Settled runs keep final*.md read-only once populated so repeated `herder ls`
# / status checks do not mutate settled mtimes.
if [[ ${HERDER_STATUS_READ_ONLY:-} != 1 && ! -s "$FINAL" ]]; then
	TMP_FINAL="${FINAL}.tmp.$$"
	if jq -rs '[.[] | select(.type=="message" and .role=="assistant")] | last
		| [.content[]? | select(.type=="text") | .text] | join("\n")' "$EVENTS" >"$TMP_FINAL" 2>/dev/null; then
		if [[ -s "$TMP_FINAL" || ! -e "$FINAL" ]]; then
			mv -f "$TMP_FINAL" "$FINAL"
		else
			rm -f "$TMP_FINAL"
		fi
	else
		rm -f "$TMP_FINAL"
	fi
fi

OUTCOME=$(jq -r '.outcome' "$EXPORT")
ROUTE=$(jq -r '.config.active_model as $a | if $a == null then "unknown" else (((.config.models // {})[$a] // {}) | "\($a) name=\(.name) thinking=\(.thinking)") end' "$EXPORT")
THINKING=$(jq -r '.config.active_model as $a | if $a == null then "unknown" else ((.config.models // {})[$a].thinking // "unknown") end' "$EXPORT")
MODE=$(cat "$RUN_DIR/execution-mode" 2>/dev/null || echo unknown)
echo "outcome=$OUTCOME route=$ROUTE mode=$MODE configured_default_agent=$(jq -r '.config.default_agent' "$EXPORT") steps=$(jq -r '.steps' "$EXPORT") tokens=$(jq -r '.usage.total_tokens' "$EXPORT") cost_usd=$(jq -r '.cost_usd' "$EXPORT")"
if [[ -n "$EXPECT" && "$THINKING" != "$EXPECT" ]]; then
	echo "ROUTE MISMATCH: effective thinking=$THINKING, expected $EXPECT; do not report this run as $EXPECT"
fi
if [[ ${HERDER_STATUS_READ_ONLY:-} != 1 ]]; then
	FINAL_BYTES=0
	[[ -f "$FINAL" ]] && FINAL_BYTES=$(wc -c <"$FINAL" | tr -d ' ')
	echo "final report: $FINAL ($FINAL_BYTES bytes)"
fi

SEMANTIC_BLOCK=
if [[ -s "$FINAL" ]]; then
	FIRST_LINE=$(awk 'NF { print; exit }' "$FINAL" 2>/dev/null || true)
	if [[ "$FIRST_LINE" =~ ^[[:space:]]*(\*\*)?Blocked: ]]; then
		SEMANTIC_BLOCK=$(printf '%s' "$FIRST_LINE" | head -c 200)
	fi
fi
[[ -n "$SEMANTIC_BLOCK" ]] && echo "semantic_block: true — $SEMANTIC_BLOCK"

case $OUTCOME in
finished)
	if [[ -n "$SEMANTIC_BLOCK" ]]; then
		echo "verdict: COMPLETED — worker reported a semantic block (Blocked:); read the final report before verifying"
	else
		echo "verdict: COMPLETED — read the final report and the diff"
	fi
	;;
turn_limit | token_limit | price_limit | deadline | terminated | length)
	echo "verdict: STOPPED ($OUTCOME) — resumable; inspect the tree, then resume_vibe.sh with a delta" ;;
*)
	echo "verdict: FAILED ($OUTCOME) — $(jq -r '.error.message // "no error message"' "$EXPORT" | head -c 300)" ;;
esac

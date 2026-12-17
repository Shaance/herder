#!/usr/bin/env bash
set -eu

OUT_DIR=""
MODEL=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --output-dir)
            OUT_DIR=$2
            shift 2
            ;;
        --model)
            MODEL=$2
            shift 2
            ;;
        *)
            shift
            ;;
    esac
done

RUN_DIR=$(dirname "$OUT_DIR")
printf '%s\n' "$RUN_DIR" >> "$HERDER_STATE_DIR/worker-launches"
printf '%s\n' "${MODEL:-default}" > "$RUN_DIR/vibe-model"
mkdir -p "$OUT_DIR"

cat > "$OUT_DIR/export.json" <<EOF
{"outcome":"finished","steps":1,"usage":{"total_tokens":42},"cost_usd":0.01,"config":{"active_model":"${MODEL:-default}","default_agent":"auto","models":{"${MODEL:-default}":{"name":"${MODEL:-default}","thinking":"high"}}}}
EOF

printf '{"sessionId":"fixture-vibe-session","type":"init"}\n'
printf '{"type":"message","role":"assistant","content":[{"type":"text","text":"A finding from the vibe review."}]}\n'

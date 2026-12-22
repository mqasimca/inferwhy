#!/usr/bin/env bash
# Usage: scripts/sweep.sh NEW_DIRECTORY [PORT]
set -euo pipefail
umask 077
out=${1:?Supply a new directory for reports}
port=${2:-8080}
bin=${INFERWHY:-target/release/inferwhy}
mkdir -- "$out"
for c in 1 2 4; do
    "$bin" benchmark --port "$port" --warmup 2 --requests 20 --max-tokens 32 \
        --concurrency "$c" --save "$out/c$c.json"
done
"$bin" compare "$out/c1.json" "$out/c2.json"
"$bin" compare "$out/c2.json" "$out/c4.json"

#!/usr/bin/env bash
# Run on the server: tests one model for accuracy, speed and memory.
#
#   scripts/bench.sh LABEL PATH_TO_LLAMA_SERVER PATH_TO_MODEL.gguf
#
# Then, for a second model, run it again with another label and compare with:
#   target/release/eval blind LABEL1 LABEL2
#
# It starts its own model server on localhost and stops it afterwards. Every
# message is timed one at a time, so a slow model can take several minutes.
set -euo pipefail
[ $# -eq 3 ] || { sed -n '2,11p' "$0"; exit 1; }
label=$1 server=$2 model=$3
cd "$(dirname "$0")/.."
port=8099
mkdir -p results

command -v nvidia-smi >/dev/null || { echo "nvidia-smi is missing: install the NVIDIA driver first." >&2; exit 1; }
[ -x target/release/eval ] || cargo build --release
vram() { nvidia-smi --query-gpu=memory.used --format=csv,noheader,nounits | head -1; }

before=$(vram)
[ "$before" -lt 500 ] || echo "Warning: ${before} MiB of VRAM is already in use. Stop other model servers first."

"$server" --model "$model" --host 127.0.0.1 --port "$port" --ctx-size 4096 --parallel 1 \
  --n-gpu-layers all --cache-ram 512 --jinja >"results/$label-server.log" 2>&1 &
server_pid=$!
cleanup() {
  kill "$server_pid" "${watch_pid:-}" 2>/dev/null || true
  wait 2>/dev/null || true
}
trap cleanup EXIT

echo "Loading $label..."
for _ in $(seq 180); do
  curl -sf "http://127.0.0.1:$port/health" >/dev/null && ready=1 && break
  kill -0 "$server_pid" 2>/dev/null || break
  sleep 1
done
[ "${ready:-}" = 1 ] || {
  echo "The model did not load (it may not fit). Last lines of its log:" >&2
  tail -5 "results/$label-server.log" >&2
  exit 1
}

# Note the highest VRAM use while the test runs.
peak_file=$(mktemp)
(
  peak=0
  while sleep 0.5; do
    now=$(vram)
    if [ "$now" -gt "$peak" ]; then peak=$now; echo "$peak" >"$peak_file"; fi
  done
) &
watch_pid=$!

MODEL_URL="http://127.0.0.1:$port/v1" MODEL_NAME="$label" MODEL_TIMEOUT_SECS=180 \
  target/release/eval run "$label" | tee "results/$label.txt"

{
  echo "  VRAM, peak:         $(cat "$peak_file") MiB (was $before MiB before loading)"
  echo "  RAM, peak:          $(awk '/VmHWM/ {print int($2/1024)}' "/proc/$server_pid/status") MiB"
  echo "  Speed (tokens/s):   $(grep -oE '[0-9.]+ tokens per second' "results/$label-server.log" | tail -1 | cut -d' ' -f1)"
} | tee -a "results/$label.txt"
rm -f "$peak_file"

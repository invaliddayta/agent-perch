#!/usr/bin/env bash
# Verifies a local Parakeet TDT 0.6B v3 (Fluid Speech Pro 1.0) FP16 safetensors model directory
# and warms the persistent tinygrad GPU kernel cache so restarts decode immediately.
# Note: this script does NOT download weights; see docs/STT.md for expected files.
#
# Model directory: $1, or $PERCH_STT_MODEL, or $PERCH_HOME/models/fluid-speech-pro-fp16.
# Tell perch if you use a custom directory: perch install --stt-model DIR
set -euo pipefail

PERCH_HOME=${PERCH_HOME:-$HOME/.perch}
DIR=${1:-${PERCH_STT_MODEL:-$PERCH_HOME/models/fluid-speech-pro-fp16}}
PERCH_BIN=${PERCH_BIN:-$(command -v perch || true)}

for f in encoder_fp16.safetensors decoder_joint_fp32.safetensors vocab.txt; do
	if [ ! -f "$DIR/$f" ]; then
		echo "prepare-stt: missing $DIR/$f (expected Fluid Speech Pro 1.0 FP16 bundle)" >&2
		exit 1
	fi
done

if [ -f "$DIR/SHA256SUMS" ]; then
	(cd "$DIR" && sha256sum -c --status SHA256SUMS) || {
		echo "prepare-stt: SHA256SUMS mismatch in $DIR" >&2
		exit 1
	}
fi

if [ -z "$PERCH_BIN" ] || [ ! -x "$PERCH_BIN" ]; then
	echo "prepare-stt: model files verified in $DIR (install perch first to warm GPU kernel cache)"
	exit 0
fi

export PERCH_STT_MODEL="$DIR"
"$PERCH_BIN" stt-worker --health-check
"$PERCH_BIN" stt-worker --warmup
echo "dictation GPU ready (model: $DIR)"

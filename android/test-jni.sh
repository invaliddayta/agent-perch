#!/usr/bin/env bash
# Checks the JNI surface of the engine on the host JVM: builds the host (x86_64) cdylib in the
# repo's dev shell, then runs jni-test/org/agentperch/app/Engine.java (same native signatures as
# the app's Engine.java) with the android shell's JDK 17. No device, no network beyond 127.0.0.1.
#
#   android/test-jni.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/.." && pwd)
(cd "$repo" && nix develop --no-write-lock-file -c bash -c 'nice -n 10 cargo build -p perch-android -j "$(nproc)"')
so=${CARGO_TARGET_DIR:-$repo/target}/debug/libperch_android.so
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
nix develop --no-write-lock-file "$here" -c bash -c '
	javac -nowarn -d "$1" "$2/jni-test/org/agentperch/app/Engine.java" &&
	java -Xcheck:jni -cp "$1" org.agentperch.app.Engine "$3"' sh "$out" "$here" "$so"

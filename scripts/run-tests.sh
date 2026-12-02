#!/usr/bin/env bash
# Run perch's test suites, isolated and in parallel.
#   scripts/run-tests.sh [-j N] [--web] [--browser] [--only REGEX] [--keep] [--no-lock]
#     -j N             test binaries run at once (default: nproc/4, at least 2)
#     --web            also check the web dist in the preflight (suites that start `perch web`)
#     --browser        also run the ignored headless-Chromium suites (perch-web `browser_*`,
#                      agent-browser against the real server and target/web-dist; implies --web)
#     --only REGEX     only test binaries whose name matches (e.g. 'e2e_|cli')
#     --keep           keep temp roots and test tmux servers (PERCH_TEST_KEEP=1)
#     --no-lock        skip the cross-worktree /tmp/perch-run-tests.lock gate lock
#
# Every suite is offline: a synthetic PI_CODING_AGENT_DIR with a loopback fake OpenAI model,
# its own temp PERCH_HOME, 127.0.0.1:0 ports and its own tmux socket
# (perch-test-<pid>-<n>), all created and removed by the tests (crates/perch-cli/tests/common).
# This script also drops every PERCH_*/PI_*/TMUX*/BASH_ENV variable of the caller and points PERCH_HOME
# at a throwaway directory, so nothing can reach a live ~/.perch even by mistake.
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

jobs=$(($(nproc) / 4)); [ "$jobs" -ge 2 ] || jobs=2
web=0 browser=0 only="" keep=0 no_lock=${PERCH_TEST_NO_LOCK:-0}
while [ $# -gt 0 ]; do
	case $1 in
		-j) jobs=$2; shift ;;
		--web) web=1 ;;
		--browser) web=1 browser=1 ;;
		--only) only=$2; shift ;;
		--keep) keep=1 ;;
		--no-lock) no_lock=1 ;;
		-h | --help) sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
		*) echo "run-tests: unknown option $1" >&2; exit 2 ;;
	esac
	shift
done

# The toolchain comes from the flake's dev shell.
if [ -z "${IN_NIX_SHELL:-}" ]; then
	exec nix develop --no-write-lock-file -c "$0" -j "$jobs" $([ $web = 1 ] && echo --web) $([ $browser = 1 ] && echo --browser) ${only:+--only "$only"} $([ $keep = 1 ] && echo --keep) $([ "$no_lock" = 1 ] && echo --no-lock)
fi

# Serialize heavy cargo + browser gates across concurrent perch worktrees so host load
# doesn't spike to 30-52 and starve SwiftShader/CDP timeouts.
if [ "$no_lock" != 1 ] && command -v flock >/dev/null 2>&1; then
	lock_file="${PERCH_TEST_LOCK:-/tmp/perch-run-tests.lock}"
	exec 9>"$lock_file"
	if ! flock -n 9; then
		echo "== waiting for $lock_file (another perch gate is running)"
		flock 9
	fi
fi

# Scrub the caller's perch/pi/tmux environment.
while IFS='=' read -r k _; do
	case $k in PERCH_* | PI_* | TMUX | TMUX_PANE | BASH_ENV) unset "$k" ;; esac
done < <(env)
scratch=$(mktemp -d /tmp/perch-run-tests-XXXXXX)
mkdir -p "$scratch/tmux"
chmod 700 "$scratch/tmux"
cleanup() {
	if [ -n "${PERCH_TMUX_SOCKET:-}" ]; then
		tmux -L "$PERCH_TMUX_SOCKET" kill-server 2>/dev/null || true
	fi
	rm -rf "$scratch"
}
trap cleanup EXIT
export PERCH_HOME=$scratch/home PI_CODING_AGENT_DIR=$scratch/pi PI_OFFLINE=1 PI_TELEMETRY=0
export TMUX_TMPDIR=$scratch/tmux PERCH_TMUX_SOCKET="perch-test-$$-0"
[ $keep = 1 ] && export PERCH_TEST_KEEP=1

t0=$(date +%s%N)
touch "$scratch/start"
echo "== build"
# One build for every test binary; the list of executables comes from cargo's JSON messages.
nice -n 10 cargo build -p perch-cli -j "$(nproc)" -q
touch target/debug/perch # cargo does not touch an up-to-date binary; the preflight goes by mtime
pf=(--quiet); [ $web = 1 ] || pf+=(--no-web)
scripts/preflight.sh "${pf[@]}"
if [ $browser = 1 ] && ! command -v agent-browser >/dev/null 2>&1; then
	echo "run-tests: --browser needs agent-browser (headless Chromium) on PATH" >&2
	exit 1
fi
nice -n 10 cargo test --workspace --no-run -j "$(nproc)" --message-format=json -q 2>"$scratch/build.err" >"$scratch/build.json" || {
	cat "$scratch/build.err" >&2
	exit 1
}
# The browser crates are outside the workspace (wasm targets); their unit tests run natively.
for c in perch-ui perch-viewer; do
	nice -n 10 cargo test --manifest-path "crates/$c/Cargo.toml" --lib --no-run -q --message-format=json 2>"$scratch/build.err" >>"$scratch/build.json" || {
		cat "$scratch/build.err" >&2
		exit 1
	}
done
mapfile -t exes < <(grep -o '"executable":"[^"]*"' "$scratch/build.json" | sed 's/"executable":"\(.*\)"/\1/' | grep '/deps/' | sort -u)
if [ -n "$only" ]; then
	mapfile -t exes < <(printf '%s\n' "${exes[@]}" | grep -E "/($only)[^/]*-[0-9a-f]+$" || true)
fi
[ ${#exes[@]} -gt 0 ] || { echo "run-tests: no test binaries${only:+ match $only}" >&2; exit 1; }
# Run a snapshot of the binaries: a concurrent build in the same target dir cannot swap them mid-run.
mkdir -p "$scratch/bin"
cp target/debug/perch "$scratch/bin/perch"
export PERCH_TEST_BIN=$scratch/bin/perch
for i in "${!exes[@]}"; do
	cp "${exes[$i]}" "$scratch/bin/"
	exes[i]=$scratch/bin/$(basename "${exes[$i]}")
done
echo "== ${#exes[@]} test binaries, $jobs at a time (build $(( ($(date +%s%N) - t0) / 1000000 )) ms)"

mkdir -p "$scratch/logs"
run_one() {
	local exe=$1 name log s0 attempts max_attempts=1
	name=$(basename "$exe")
	log=$scratch/logs/$name.log
	# Each binary in its own temp cwd; the tests make their own roots below /tmp. The browser
	# suites are #[ignore]d: only --browser runs them (--include-ignored for those binaries only).
	# Browser/SwiftShader suites get one retry on transient contention; a second failure still fails.
	local extra=()
	if [ "$browser" = 1 ] && [[ $name == browser_* ]]; then
		extra=(--include-ignored)
		max_attempts=2
	fi
	for ((attempts = 1; attempts <= max_attempts; attempts++)); do
		s0=$(date +%s%N)
		if (cd "$scratch" && exec 9>&- && nice -n 10 "$exe" -q "${extra[@]}" >"$log" 2>&1); then
			local note=""
			[ "$attempts" -gt 1 ] && note=" (retry $attempts/$max_attempts)"
			echo "ok    $name $(( ($(date +%s%N) - s0) / 1000000 )) ms$note"
			return 0
		fi
		if [ "$attempts" -lt "$max_attempts" ]; then
			echo "RETRY $name $(( ($(date +%s%N) - s0) / 1000000 )) ms (attempt $attempts/$max_attempts)"
		else
			echo "FAIL  $name $(( ($(date +%s%N) - s0) / 1000000 )) ms"
			sed 's/^/      /' "$log"
			return 1
		fi
	done
}
export -f run_one
export scratch browser
# No non-browser suite runs alone: e2e_oom runs in the pool on purpose, so the OOM order (command 1000,
# pi + bridge low) is checked under the same load as every other run.
# Browser suites run in their own capped pool (<=2 concurrent SwiftShader Chromiums) after the main
# pool so headless WebGL doesn't contend with dozens of Rust/tmux tests.
mapfile -t browser_exes < <(printf '%s\n' "${exes[@]}" | grep -E '/browser_[^/]*$' || true)
mapfile -t parallel < <(printf '%s\n' "${exes[@]}" | grep -vE '/browser_[^/]*$' || true)
status=0
if [ ${#parallel[@]} -gt 0 ]; then
	printf '%s\n' "${parallel[@]}" | xargs -P "$jobs" -I{} bash -c 'run_one "$@"' _ {} || status=1
fi
if [ ${#browser_exes[@]} -gt 0 ]; then
	browser_jobs=$jobs
	[ "$browser_jobs" -gt 2 ] && browser_jobs=2
	printf '%s\n' "${browser_exes[@]}" | xargs -P "$browser_jobs" -I{} bash -c 'run_one "$@"' _ {} || status=1
fi
# A test that killed its tmux server must also remove the socket file (a SIGKILLed server leaves
# it): any perch-test-* socket made during this run whose test process is gone is a leak.
if [ $keep = 0 ]; then
	sockdir=${TMUX_TMPDIR:-/tmp}/tmux-$(id -u)
	while IFS= read -r sock; do
		pid=$(basename "$sock" | grep -oE '[0-9]+-[0-9]+$' | cut -d- -f1)
		[ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && continue
		echo "LEAK  tmux socket left behind: $sock"
		status=1
	done < <(find "$sockdir" -maxdepth 1 -name 'perch-test-*' -newer "$scratch/start" 2>/dev/null)
fi
echo "== $([ $status = 0 ] && echo PASS || echo FAIL) in $(( ($(date +%s%N) - t0) / 1000 / 1000000 )) s"
exit $status

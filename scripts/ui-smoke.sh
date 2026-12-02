#!/usr/bin/env bash
# Isolated perch for a browser smoke: `scripts/ui-smoke.sh start` prints url/root/socket of a
# perch with three fake-model workers (alpha idle with a job and a subagent, beta busy, gamma idle
# with a queued GPU job), no boss, on a
# kernel-chosen 127.0.0.1 port; `scripts/ui-smoke.sh stop` ends it and checks that nothing is
# left (root dir, tmux socket, processes). Never touches ~/.perch, the live tmux server or the
# live web service: see crates/perch-cli/tests/ui_smoke.rs for the isolation list.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
state=${XDG_RUNTIME_DIR:-/tmp}/perch-ui-smoke
case ${1:-} in
start)
	if [ -z "${IN_NIX_SHELL:-}" ]; then exec nix develop --no-write-lock-file -c "$0" "$@"; fi
	[ ! -e "$state/info" ] || { echo "ui-smoke: already running ($state/info)" >&2; exit 1; }
	while IFS='=' read -r k _; do
		case $k in PERCH_* | PI_* | TMUX | TMUX_PANE) unset "$k" ;; esac
	done < <(env)
	unset BASH_ENV # a perch worker's hook makes the agents' bash recurse and segfault (as in run-tests.sh)
	scripts/preflight.sh --quiet
	nice -n 10 cargo build -q -p perch-cli -j "$(nproc)"
	nice -n 10 cargo test -q -p perch-cli --test ui_smoke --no-run -j "$(nproc)" 2>/dev/null
	mkdir -p "$state"
	PERCH_SMOKE_INFO=$state/info setsid cargo test -q -p perch-cli --test ui_smoke -- --ignored --nocapture \
		>"$state/log" 2>&1 </dev/null &
	echo $! >"$state/pid"
	for _ in $(seq 1 240); do
		[ -s "$state/info" ] && { cat "$state/info"; exit 0; }
		kill -0 "$(cat "$state/pid")" 2>/dev/null || break
		sleep 0.5
	done
	echo "ui-smoke: did not start" >&2; tail -40 "$state/log" >&2; exit 1
	;;
stop)
	[ -s "$state/info" ] || { echo "ui-smoke: not running" >&2; exit 1; }
	r=$(sed -n 's/^root=//p' "$state/info"); sock=$(sed -n 's/^socket=//p' "$state/info")
	touch "$r/stop"
	pid=$(cat "$state/pid")
	for _ in $(seq 1 60); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
	left=0
	[ ! -e "$r" ] || { echo "LEFT: $r"; left=1; }
	[ ! -S "/tmp/tmux-$(id -u)/$sock" ] || { echo "LEFT: tmux socket $sock"; left=1; }
	if pgrep -f "$r" >/dev/null; then echo "LEFT: processes:"; pgrep -af "$r"; left=1; fi
	tail -5 "$state/log"
	rm -rf "$state"
	[ $left = 0 ] && echo "ui-smoke: stopped, nothing left"
	exit $left
	;;
*) echo "usage: scripts/ui-smoke.sh start|stop" >&2; exit 2 ;;
esac

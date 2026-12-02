#!/usr/bin/env bash
# Fast dependency/build preflight for perch tests.
# Checks what the suites need before any of them starts and fails at once, one line per missing
# item with the exact command that fixes it. Takes well under 1.5 s; builds and installs nothing.
#   scripts/preflight.sh [--no-web] [--quiet]
#     --no-web  skip the web dist checks (suites that do not start `perch web`)
#     --quiet   print nothing when all is there
set -u
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
web=1 quiet=0
for a in "$@"; do
	case $a in
		--no-web) web=0 ;;
		--quiet) quiet=1 ;;
		-h | --help) sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
		*) echo "preflight: unknown option $a" >&2; exit 2 ;;
	esac
done

build="nix develop --no-write-lock-file -c nice -n 10 cargo build -p perch-cli -j \$(nproc)"
missing=()
miss() { missing+=("$1"); }

for tool in pi tmux systemd-run bash; do
	command -v "$tool" >/dev/null 2>&1 || miss "$tool not on PATH"
done
# Agents run under `systemd-run --user --scope`: that needs the user manager's bus.
rt=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
[ -S "$rt/bus" ] || [ -S "$rt/systemd/private" ] || miss "no systemd user manager (no $rt/bus): agents cannot start in their own scope; run inside a user session (loginctl enable-linger $USER)"
[ -f "$root/pi-ext/perch.ts" ] || miss "pi-ext/perch.ts missing: the pi extension shim (git checkout -- pi-ext)"

bin=${PERCH_BIN:-$root/target/debug/perch}
if [ ! -x "$bin" ]; then
	miss "perch binary missing ($bin): $build"
else
	# Sources of the binary only: not tests, not the wasm/android crates.
	newer=$(find "$root/crates" \( -path '*/tests' -o -path '*/perch-ui' -o -path '*/perch-viewer' -o -path '*/perch-android' \) -prune \
		-o \( -name '*.rs' -o -name Cargo.toml \) -newer "$bin" -print -quit 2>/dev/null)
	# Only a warning: cargo does not relink (or touch) an up-to-date binary, so mtimes can lie.
	[ -z "$newer" ] || echo "preflight: warning: perch binary may be stale (older than ${newer#"$root"/}): $build" >&2
fi

if [ "$web" = 1 ]; then
	dist=${PERCH_WEB_DIST:-$root/target/web-dist}
	webbuild="scripts/build-web.sh $dist"
	[ -x "$root/scripts/build-web.sh" ] || webbuild="$webbuild   (scripts/build-web.sh is missing)"
	if [ ! -f "$dist/index.html" ]; then
		miss "web dist missing ($dist/index.html): $webbuild"
	else
		# (no compgen: the dev shell's bash is the non-interactive build without it)
		any() { [ -e "$1" ]; }
		any "$dist"/assets/*.wasm || miss "web dist has no wasm ($dist/assets/*.wasm): $webbuild"
		any "$dist"/fonts/* || miss "web dist has no fonts ($dist/fonts/): $webbuild"
	fi
fi

if [ ${#missing[@]} -gt 0 ]; then
	printf 'preflight: %s\n' "${missing[@]}" >&2
	exit 1
fi
[ "$quiet" = 1 ] || echo "preflight: ok"

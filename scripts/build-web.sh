#!/usr/bin/env bash
# Build the browser UI (perch-ui) and the lazily loaded terminal (perch-term), Settings view
# (perch-settings) and 3D viewer (perch-viewer) for wasm32 and
# write an immutable, content-hashed dist to $1 (default target/web-dist). Run inside
# `nix develop` (needs cargo, wasm-bindgen 0.2.130, wasm-opt). %HOST% in sw.js and the manifest
# becomes $PERCH_DIST_HOST (default: this machine's hostname), as web/build.ts did.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
out=$(realpath -m "${1:-$root/target/web-dist}")
host=${PERCH_DIST_HOST:-$(cat /proc/sys/kernel/hostname 2>/dev/null || uname -n)}
static=$root/web-static
cd "$root"

# These crates are outside the native workspace (own Cargo.lock and target/).
offline_flag=()
if [ "${PERCH_CARGO_OFFLINE:-0}" = "1" ]; then
	offline_flag=(--offline)
fi

for crate in perch-ui perch-term perch-settings perch-viewer; do
	(cd "crates/$crate" && CARGO_PROFILE_RELEASE_OPT_LEVEL=z CARGO_PROFILE_RELEASE_LTO=true CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
		CARGO_PROFILE_RELEASE_DEBUG=false \
		nice -n 10 cargo build "${offline_flag[@]}" --release --target wasm32-unknown-unknown -j "$(nproc)")
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
stage=$tmp/dist
mkdir -p "$stage/assets" "$stage/fonts"
hash() { sha256sum "$1" | cut -c1-12; }
# put FILE NAME EXT: copy FILE to assets/NAME-<hash>.EXT and print its URL
put() {
	local h
	h=$(hash "$1")
	cp "$1" "$stage/assets/$2-$h.$3"
	echo "/assets/$2-$h.$3"
}

for crate in perch_ui perch_term perch_settings perch_viewer; do
	wasm-bindgen --target web --no-typescript --out-dir "$tmp/$crate" "crates/${crate//_/-}/target/wasm32-unknown-unknown/release/$crate.wasm"
	if [ -e "$tmp/$crate/snippets" ]; then
		echo "build-web: $crate has wasm-bindgen JS snippets; only the generated glue is allowed" >&2
		exit 1
	fi
	wasm-opt -Oz --strip-debug --strip-producers --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
		--enable-reference-types --enable-multivalue --enable-mutable-globals \
		"$tmp/$crate/${crate}_bg.wasm" -o "$tmp/$crate/opt.wasm"
done

ui_wasm=$(put "$tmp/perch_ui/opt.wasm" perch_ui_bg wasm)
ui_js=$(put "$tmp/perch_ui/perch_ui.js" perch_ui js)
term_wasm=$(put "$tmp/perch_term/opt.wasm" perch_term_bg wasm)
term_js=$(put "$tmp/perch_term/perch_term.js" perch_term js)
settings_wasm=$(put "$tmp/perch_settings/opt.wasm" perch_settings_bg wasm)
settings_js=$(put "$tmp/perch_settings/perch_settings.js" perch_settings js)
viewer_wasm=$(put "$tmp/perch_viewer/opt.wasm" perch_viewer_bg wasm)
viewer_js=$(put "$tmp/perch_viewer/perch_viewer.js" perch_viewer js)
css=$(put "$static/style.css" main css)
worklet=$(put "$static/pcm-worklet.js" pcm-worklet js)

# The loader: start the UI; the terminal loads on the first terminal open, Settings on the first
# visit there, the viewer only when a review opens a 3D model. Only the UI's own glue and wasm are
# preloaded.
cat > "$tmp/boot.js" <<JS
import init from "$ui_js";
let term, settings, viewer;
window.perchTerm = () => (term ??= import("$term_js").then(async (m) => {
	await m.default({ module_or_path: "$term_wasm" });
	return m;
}));
window.perchSettings = () => (settings ??= import("$settings_js").then(async (m) => {
	await m.default({ module_or_path: "$settings_wasm" });
	return m;
}));
window.perchViewer = () => (viewer ??= import("$viewer_js").then(async (m) => {
	await m.default({ module_or_path: "$viewer_wasm" });
	return m;
}));
init({ module_or_path: "$ui_wasm" });
JS
boot=$(put "$tmp/boot.js" boot js)

sed -e "s|/assets/main.css|$css|" \
	-e "s|<script type=\"module\" src=\"/assets/boot.js\"></script>|<link rel=\"modulepreload\" href=\"$ui_js\">\n<link rel=\"preload\" href=\"$ui_wasm\" as=\"fetch\" type=\"application/wasm\" crossorigin>\n<meta name=\"perch-worklet\" content=\"$worklet\">\n<script type=\"module\" src=\"$boot\"></script>|" \
	"$static/index.html" > "$stage/index.html"
grep -q "$boot" "$stage/index.html" || { echo "build-web: index.html has no boot script tag" >&2; exit 1; }
for f in sw.js manifest.webmanifest; do sed "s|%HOST%|$host|g" "$static/$f" > "$stage/$f"; done
cp "$static"/*.png "$static"/*.svg "$stage/"
cp "$static"/fonts/*.woff2 "$static/fonts/OFL.txt" "$stage/fonts/"
# Precompressed siblings for the server (served when the client takes gzip; fonts and PNGs are
# compressed already). -n: no name/time in the header, so builds stay byte-identical.
find "$stage" -type f \( -name '*.js' -o -name '*.wasm' -o -name '*.css' -o -name '*.html' \
	-o -name '*.svg' -o -name '*.webmanifest' \) -exec gzip -9 -n -k {} +

# Immutable: build next to the target and swap it in whole; an old dist is never edited in place.
mkdir -p "$(dirname "$out")"
next=$out.new.$$
rm -rf "$next"
cp -r "$stage" "$next"
find "$next" -type f -exec chmod a-w {} +
if [ -e "$out" ]; then
	old=$out.old.$$
	mv "$out" "$old"
	mv "$next" "$out"
	rm -rf "$old"
else
	mv "$next" "$out"
fi

gz() { find "$1" -type f ! -name '*.map' ! -name '*.gz' -print0 | xargs -0 -I{} sh -c 'gzip -9c "{}" | wc -c' | awk '{s+=$1} END {print s}'; }
raw=$(find "$out" -type f ! -name '*.gz' -printf '%s\n' | awk '{s+=$1} END {print s}')
echo "build-web: $out ($raw bytes, $(gz "$out") gzipped)"

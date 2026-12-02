#!/usr/bin/env bash
# measure perch-ui first-load gz size; extra cargo env passed through
set -euo pipefail
t_dir=${UISIZE_DIR:-/tmp/uisize-$$}
cd "$(dirname "$0")/../crates/perch-ui"
offline_flag=(); [ "${PERCH_CARGO_OFFLINE:-0}" = "1" ] && offline_flag=(--offline)
CARGO_PROFILE_RELEASE_DEBUG=false nice -n 10 cargo build -q "${offline_flag[@]}" --release --target wasm32-unknown-unknown -j $(nproc) "$@"
t=${UISIZE_DIR:-/tmp/uisize-$$}/out; rm -rf $t; mkdir -p $t
wasm-bindgen --target web --no-typescript --out-dir $t target/wasm32-unknown-unknown/release/perch_ui.wasm
wasm-opt -Oz --strip-debug --strip-producers --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-reference-types --enable-multivalue --enable-mutable-globals $t/perch_ui_bg.wasm -o $t/opt.wasm
echo "wasm raw $(wc -c <$t/opt.wasm) gz $(gzip -9c $t/opt.wasm|wc -c) | glue gz $(gzip -9c $t/perch_ui.js|wc -c)"
# the lazily loaded modules (not part of the first load)
for lazy in term settings; do
	(cd ../perch-$lazy && CARGO_PROFILE_RELEASE_DEBUG=false nice -n 10 cargo build -q "${offline_flag[@]}" --release --target wasm32-unknown-unknown -j $(nproc) "$@")
	wasm-bindgen --target web --no-typescript --out-dir $t/$lazy ../perch-$lazy/target/wasm32-unknown-unknown/release/perch_$lazy.wasm
	wasm-opt -Oz --strip-debug --strip-producers --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-reference-types --enable-multivalue --enable-mutable-globals $t/$lazy/perch_${lazy}_bg.wasm -o $t/$lazy/opt.wasm
	echo "lazy $lazy: wasm raw $(wc -c <$t/$lazy/opt.wasm) gz $(gzip -9c $t/$lazy/opt.wasm|wc -c) | glue gz $(gzip -9c $t/$lazy/perch_$lazy.js|wc -c)"
done

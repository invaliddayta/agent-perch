#!/usr/bin/env bash
# Builds the perch Android app without Gradle: the Rust engine (crates/perch-android) cross-compiled
# to lib/arm64-v8a/libperch_android.so plus a thin Java shim (framework APIs only). With --publish,
# the signed APK is copied where perch-web serves it (/app/perch.apk, /app/version).
#
#   android/build.sh [--publish] [--debug-key] [--lib-only]
#
# Runs itself inside android/flake.nix (SDK 35, build-tools 35.0.0, JDK 17, nixpkgs' cross rustc
# for aarch64-linux-android with the NDK 27 linker; x86_64-linux only).
# Default server URL: PERCH_URL, else PERCH_HOME/app-dist/server, else publicUrl in
# PERCH_HOME/install.json.
#
# Signing modes:
#   --debug-key          throwaway keystore (or PERCH_DEBUG_KS=FILE for stable emulator upgrades)
#   PERCH_APK_SIGN_CMD   custom signing hook invoked as: $PERCH_APK_SIGN_CMD <aligned.apk> <out.apk>
#   PERCH_APK_KEYSTORE   path to a PKCS12/JKS keystore, paired with PERCH_APK_KEYSTORE_PASS or
#                        PERCH_APK_KEYSTORE_PASS_FILE (and optional PERCH_APK_KEY_ALIAS)
#   --lib-only           build and check only libperch_android.so (API-33 symbols + JNI exports)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
if [ -z "${BUILD_TOOLS:-}" ]; then
	exec nix develop --no-write-lock-file "$here" -c "$0" "$@"
fi
publish=0 debug=0 libonly=0
for a in "$@"; do
	case $a in
	--publish) publish=1 ;;
	--debug-key) debug=1 ;;
	--lib-only) libonly=1 ;;
	*) echo "usage: $0 [--publish] [--debug-key] [--lib-only]" >&2; exit 2 ;;
	esac
done
[ $publish = 1 ] && [ $debug = 1 ] && { echo "a --debug-key build is never published" >&2; exit 2; }
repo=$(cd "$here/.." && pwd)
out=$here/build

# 1. The engine. Every symbol it imports must exist on the oldest Android we support (minSdk 33).
nice -n 10 cargo build --manifest-path "$repo/Cargo.toml" --release --target "$RUST_TARGET" -p perch-android -j "$(nproc)"
so=${CARGO_TARGET_DIR:-$repo/target}/$RUST_TARGET/release/libperch_android.so
nm=$(dirname "$CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER")/aarch64-unknown-linux-android-nm
missing=$(comm -23 <("$nm" -D --undefined-only "$so" | awk '{print $2}' | sed 's/@.*//' | sort -u) \
	<(for l in libc libdl libm liblog; do "$nm" -D --defined-only "$NDK_API33_LIBS/$l.so"; done | awk '{print $3}' | sed 's/@.*//' | sort -u))
[ -z "$missing" ] || { echo "libperch_android.so needs symbols Android 13 (API 33) lacks: $missing" >&2; exit 1; }
for f in init call unlocked; do
	"$nm" -D --defined-only "$so" | grep -q " Java_org_agentperch_app_Engine_$f\$" || { echo "JNI export Engine.$f missing" >&2; exit 1; }
done
echo "engine ok: $so ($(stat -c %s "$so") bytes)"
[ $libonly = 1 ] && exit 0

PERCH_HOME=${PERCH_HOME:-$HOME/.perch}
[ -z "${PERCH_URL:-}" ] && [ -s "$PERCH_HOME/app-dist/server" ] && PERCH_URL=$(cat "$PERCH_HOME/app-dist/server")
url=${PERCH_URL:-$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("publicUrl") or "")' "$PERCH_HOME/install.json" 2>/dev/null || true)}
case $url in https://*) ;; *) echo "PERCH_URL must be the dashboard's https:// address (got '$url')" >&2; exit 2 ;; esac
# Rising with every commit that touches the app or its engine; the short hash names the build.
# Starts above earlier Java-only versionCode 30 so upgrades apply cleanly with the same signing key.
# over an installed Java build (same signing key).
code=$(git -C "$here" rev-list --count HEAD -- . ../crates/perch-android)
code=$((code + 101))
# Tests only (an older build to update from); never published.
[ -n "${PERCH_VERSION_CODE:-}" ] && { [ $publish = 1 ] && { echo "PERCH_VERSION_CODE is for test builds" >&2; exit 2; }; code=$PERCH_VERSION_CODE; }
name="0.$code ($(git -C "$here" rev-parse --short HEAD)$(git -C "$here" diff --quiet HEAD -- . ../crates/perch-android || echo "+"))"

rm -rf "$out"
mkdir -p "$out/res/values" "$out/gen" "$out/classes" "$out/native/lib/arm64-v8a"
cp -r "$here/res/." "$out/res/"
sed "s#<string name=\"default_server\">[^<]*</string>#<string name=\"default_server\">$url</string>#" "$here/res/values/strings.xml" >"$out/res/values/strings.xml"

"$BUILD_TOOLS/aapt2" compile --dir "$out/res" -o "$out/res.zip"
"$BUILD_TOOLS/aapt2" link -o "$out/base.apk" -I "$ANDROID_JAR" --manifest "$here/AndroidManifest.xml" \
	--java "$out/gen" --version-code "$code" --version-name "$name" --min-sdk-version 33 --target-sdk-version 35 \
	"$out/res.zip"
# java.* from the JDK (android.jar's stubs lack LambdaMetafactory.metafactory), android.* from the SDK.
javac -nowarn --release 17 -encoding UTF-8 -classpath "$ANDROID_JAR" -d "$out/classes" \
	$(find "$here/src" "$out/gen" -name '*.java')
"$BUILD_TOOLS/d8" --release --min-api 33 --lib "$ANDROID_JAR" --output "$out" $(find "$out/classes" -name '*.class')
(cd "$out" && zip -q -j base.apk classes.dex)
# The engine, stored (not deflated) and 16 KB page-aligned: Android maps it straight from the APK.
cp "$so" "$out/native/lib/arm64-v8a/libperch_android.so"
(cd "$out/native" && zip -q -0 -r ../base.apk lib)
"$BUILD_TOOLS/zipalign" -f -P 16 4 "$out/base.apk" "$out/aligned.apk"
"$BUILD_TOOLS/zipalign" -c -P 16 4 "$out/aligned.apk"

if [ $debug = 1 ]; then
	# PERCH_DEBUG_KS=FILE keeps one debug key across builds (update tests on the emulator).
	ks=${PERCH_DEBUG_KS:-$out/debug.p12}
	[ -n "${PERCH_DEBUG_KS:-}" ] && [ -f "$ks" ] || keytool -genkeypair -keystore "$ks" -storetype PKCS12 -storepass android -alias debug -keyalg EC -groupname secp256r1 \
		-validity 2 -dname CN=debug >/dev/null 2>&1
	"$BUILD_TOOLS/apksigner" sign --ks "$ks" --ks-pass pass:android --out "$out/perch.apk" "$out/aligned.apk"
elif [ -n "${PERCH_APK_SIGN_CMD:-}" ]; then
	# Custom external signing hook (e.g. hardware HSM or secret manager wrapper).
	# Receives: <aligned-unsigned.apk> <signed-output.apk>
	eval "$PERCH_APK_SIGN_CMD" '"$out/aligned.apk"' '"$out/perch.apk"'
elif [ -n "${PERCH_APK_KEYSTORE:-}" ]; then
	sign_args=(sign --ks "$PERCH_APK_KEYSTORE" --out "$out/perch.apk")
	if [ -n "${PERCH_APK_KEY_ALIAS:-}" ]; then
		sign_args+=(--ks-key-alias "$PERCH_APK_KEY_ALIAS")
	fi
	if [ -n "${PERCH_APK_KEYSTORE_PASS_FILE:-}" ]; then
		sign_args+=(--ks-pass "file:$PERCH_APK_KEYSTORE_PASS_FILE")
	elif [ -n "${PERCH_APK_KEYSTORE_PASS:-}" ]; then
		sign_args+=(--ks-pass "env:PERCH_APK_KEYSTORE_PASS")
	else
		echo "PERCH_APK_KEYSTORE requires PERCH_APK_KEYSTORE_PASS or PERCH_APK_KEYSTORE_PASS_FILE" >&2
		exit 2
	fi
	"$BUILD_TOOLS/apksigner" "${sign_args[@]}" "$out/aligned.apk"
else
	cat >&2 <<'EOF'
No APK signing configuration provided. Choose one:
  1. --debug-key                                      (throwaway key for local/emulator testing)
  2. PERCH_APK_KEYSTORE=path PERCH_APK_KEYSTORE_PASS_FILE=passfile
                                                      (or PERCH_APK_KEYSTORE_PASS, optional PERCH_APK_KEY_ALIAS)
  3. PERCH_APK_SIGN_CMD="/path/to/sign-apk"          (hook called as: cmd <aligned.apk> <out.apk>)
EOF
	exit 2
fi
"$BUILD_TOOLS/apksigner" verify "$out/perch.apk"
sha=$(sha256sum "$out/perch.apk" | cut -d' ' -f1)
printf '{"versionCode":%s,"versionName":"%s","sha256":"%s","size":%s}\n' "$code" "$name" "$sha" "$(stat -c %s "$out/perch.apk")" >"$out/version.json"
echo "built $out/perch.apk $name sha256 $sha"

if [ $publish = 1 ]; then
	mkdir -p "$PERCH_HOME/app-dist"
	cp "$out/perch.apk" "$PERCH_HOME/app-dist/perch.apk.tmp" && mv "$PERCH_HOME/app-dist/perch.apk.tmp" "$PERCH_HOME/app-dist/perch.apk"
	cp "$out/version.json" "$PERCH_HOME/app-dist/version.json"
	echo "$url" >"$PERCH_HOME/app-dist/server"
	echo "published to $PERCH_HOME/app-dist (served at /app/perch.apk)"
fi

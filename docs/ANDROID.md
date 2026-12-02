# Android Companion App

`android/` builds an installable Android companion app (`org.agentperch.app`, `arm64-v8a`, minSdk 33 / Android 13, targetSdk 35) **without Gradle**.

All protocol logic, rustls HTTPS/SSE streaming, cryptographic verification, state persistence, and UI text live in `crates/perch-android` (compiled to `libperch_android.so`), while `android/src/` is a minimal Java shim covering only Android framework APIs (`WebView`, `BiometricPrompt`, `AndroidKeyStore`, `NotificationManager`, `PushService`, `PackageInstaller`, and the system Share sheet).

See [`android/README.md`](../android/README.md) for the full capability matrix and JNI architecture.

## Features

- **Dashboard WebView:** Wraps your Perch HTTPS URL with proper window insets, file uploads, microphone permissions, and an offline fallback screen.
- **Push Notifications:** Foreground service connected to `/api/push` SSE with automatic network-change reconnect, delivery receipts, and native notification actions.
- **Biometric Approvals:** Hardware-backed StrongBox/TEE RSA-OAEP + P-256 ECDSA keys and `BiometricPrompt` verification for the [approval relay protocol](APPROVALS.md).
- **Android Share Target:** Share screenshots, images, PDFs, or links from any Android app straight into the boss chat composer.
- **Self-Update:** Checks `/app/version`, verifies SHA-256 over a streamed 0600 file before invoking `PackageInstaller`.

## Building (Nix, `x86_64-linux`)

`android/flake.nix` pins Android SDK 35, build-tools 35.0.0, JDK 17, and nixpkgs' cross-compiling Rust toolchain for `aarch64-linux-android` (NDK 27 linker).

### 1. Debug Build (Throwaway Key)
```bash
PERCH_URL=https://perch.example.com android/build.sh --debug-key
```
For repeatable emulator upgrades with the same debug signature, set `PERCH_DEBUG_KS=/path/to/debug.p12`.

### 2. Release Build (Keystore File)
```bash
PERCH_URL=https://perch.example.com \
  PERCH_APK_KEYSTORE=/path/to/release.p12 \
  PERCH_APK_KEYSTORE_PASS_FILE=/path/to/keystore.pass \
  android/build.sh --publish
```
Optional: set `PERCH_APK_KEY_ALIAS` or `PERCH_APK_KEYSTORE_PASS` instead of a password file. With `--publish`, the signed APK and `version.json` are copied to `$PERCH_HOME/app-dist/` and served by `perch web` at `/app/perch.apk`.

### 3. Release Build (Custom Signing Hook / HSM)
```bash
PERCH_URL=https://perch.example.com \
  PERCH_APK_SIGN_CMD="/path/to/my-sign-hook" \
  android/build.sh --publish
```
`PERCH_APK_SIGN_CMD` is invoked with two arguments: `<aligned-unsigned.apk> <signed-output.apk>`.

### 4. Engine `.so` Check Only
```bash
android/build.sh --lib-only
```
Cross-compiles `libperch_android.so` and verifies that every undefined symbol exists in Android API 33 NDK stubs and all required JNI exports are present.

## Testing

- **Host-side Rust test suite** (no emulator needed; includes all 17 lying-relay refusal tests and end-to-end tests against real `perch-web`):
  ```bash
  cargo test -p perch-android
  ```
- **JNI check on host JVM:**
  ```bash
  android/test-jni.sh
  ```
- **On-device / emulator scripts:** `android/test-approval.py` and `android/test-refusals.py`.

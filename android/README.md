# perch Android app: Rust engine + thin Java shim

The app is `libperch_android.so` (crate `crates/perch-android`, arm64-v8a, JNI) plus a Java shim
that only does what Android exposes to Java alone. All decisions, network I/O, crypto, parsing,
persistence and user-visible strings live in Rust; the shim talks to it through one JSON
dispatcher.

```
Java → Rust   Engine.init(configJson, host)        once per process (Engine.ensure)
              Engine.call(op, argJson) → json      every request of the shim (engine.rs `call`)
              Engine.unlocked(token, keyBytes)     the Keystore-unwrapped blob key, once per approval
Rust → Java   Host.host(op, argJson) → json        notify, cancel, cancelChannel, status, wake, timeShort,
                                                   canInstall, install, note, log (Engine.OsHost)
```

State lives in `files/perch-prefs.json` (0600, atomic writes, Rust-owned). On the first start after
the Java-only app, the shim hands over its SharedPreferences `perch` once (`legacy` in the init
config: server, laptop key pin, replay store, last event id, key-setup state, updater state).

## Build

```bash
# Throwaway debug key (compile/emulator check; cannot upgrade a release install)
PERCH_URL=https://perch.example.com android/build.sh --debug-key

# Release signing with a keystore file
PERCH_URL=https://perch.example.com \
  PERCH_APK_KEYSTORE=/path/to/release.p12 \
  PERCH_APK_KEYSTORE_PASS_FILE=/path/to/keystore.pass \
  android/build.sh --publish

# Or plug in any external signing tool / HSM hook (invoked as: cmd <aligned.apk> <out.apk>)
PERCH_URL=https://perch.example.com \
  PERCH_APK_SIGN_CMD="/path/to/sign-apk" \
  android/build.sh --publish

# Engine .so only, with API-33 symbol and JNI export checks
android/build.sh --lib-only
```

`android/flake.nix` (pinned by `flake.lock`, the reference app's nixpkgs) gives SDK 35,
build-tools 35.0.0, JDK 17 and nixpkgs' cross Rust for `aarch64-linux-android`
(`pkgsCross.aarch64-android-prebuilt`: rustc/cargo 1.98.1 with the target's std, NDK 27 clang as
linker). No `-Zbuild-std`, no rustup. The .so is linked with 16 KB max page size, stored
uncompressed in the APK and zipaligned with `-P 16`; build.sh fails if it imports a libc/libdl/
libm/liblog symbol missing from the NDK's API 33 stubs (minSdk 33) or lacks a JNI export.
versionCode = 101 + commits touching `android/` or `crates/perch-android` (the Java-only app
reached 30, so this build updates over it with the same signing key).

Host tests: `cargo test -p perch-android` (fake perch relay on 127.0.0.1:0, fake Keystore; see
`crates/perch-android/tests/`; `tests/tls.rs` needs the `openssl` CLI on PATH).
`tests/real_server.rs` runs the engine against the real Rust perch-web (not the fake relay): key
hand-over, push stream, install report, approval notification + `notified` receipt, fingerprint
approval stored and verified on the server, notification closed by the answer.
`android/test-jni.sh` loads the host build of the .so into a JVM with `-Xcheck:jni` and checks
init (legacy import), call, unlocked and Host callbacks from the engine's own threads.

Emulator smoke test (2026-11-24, private headless API 35 google_apis x86_64 emulator, arm64
.so through the image's ARM translation, debug-signed APK, server `https://127.0.0.1:9/`):
verified app start and `System.loadLibrary`/JNI init, the WebView offline page from the engine
(and its Settings link routing), the foreground push service with its status notification
updated from the engine's push thread (offline line, backoff, 3 actions), the settings screen
text (link, battery exemption before/after allowing, version, update line), the approvals
screen ("No fingerprint set up…" before enrollment), AndroidKeyStore key creation after a
fingerprint was enrolled (TEE fallback: the emulator has no StrongBox; challenge, `vaultMgfSpec`
"sha1" and both public keys in `files/perch-prefs.json`, mode 0600), the notification-style
approve intent ("Cannot be approved: …" logged/toasted) and the Deny receiver, no crash. Not
verified on a device: BiometricPrompt, the Keystore RSA-OAEP unwrap and answer signature,
notifications for perch events, PackageInstaller updates, StrongBox (all need a reachable perch
with a publicly trusted certificate).
 `test-refusals.py` / `test-approval.py` are the on-device (emulator)
versions of the same checks and still drive the real app through adb.

## Capability inventory

Every capability of the 14 Java files of the Java-only app (`Api, ApprovalsActivity, Approve,
BootReceiver, Insets, MainActivity, Notifier, Prefs, PushService, SettingsActivity, Trust, Ui,
Updater, Vault`), where it lives now, and why any Java part remains.

| Feature (old Java) | Rust | Shim call | Why the shim part is unavoidable |
|---|---|---|---|
| HTTPS JSON API, error strings (`Api.get/post`) | `http.rs` (`Http::send`, rustls+ring, webpki roots), `Engine::api` | — | — |
| Server address, trailing slash, `https://` only, reset of last event id (`Prefs.server/setServer`) | `prefs.rs` `server/set_server`, `Engine::set_server` | `SettingsActivity` text field → `setServer` | EditText is a View |
| Replay store (`Prefs.answered/markAnswered`, ≥ 1 h) | `prefs.rs` `answered/mark_answered` | — | — |
| Link / update status lines (`Prefs.link/update`) | `Engine::link`, `update_text` | — | — |
| Trust document fetch, P-256 signature, laptop-key pin (TOFU), "not enrolled" (`Trust.load`) | `trust.rs` `load`, `Engine::load_trust`, `crypto::verify` | — | — |
| Request signature check against the daemon key (`Trust.checkRequest`) | `trust::check_request` | — | — |
| Blob fetch + checks: laptop signature, entry, phone code, expiry, attrs, 404 text (`Trust.blob`, `Approve.blob`) | `trust::check_blob`, `Engine::approve_start` | — | — |
| Request decoding, who/entry/grants texts (`ApprovalsActivity.Req`) | `approval.rs` `Req` | — | — |
| All approve-time refusals: state, expiry, replay, kind, lease ≤ 12 h, desktop-unlock entry/host, test blob (`Approve.start/testBlob`) | `approval::precheck`, `test_blob` | — | — |
| Fingerprint prompt texts (`Approve.prompt`) | `approval::prompt_texts` (+ `mgf`, `cancel`, `wk`, token) | `Approve.prompt`: `BiometricPrompt` + `CryptoObject(vault cipher)` | BiometricPrompt and the Keystore-bound cipher exist only in Java |
| RSA-OAEP unwrap of the blob key | — | `Cipher.doFinal(wk)` in the auth callback → `Engine.unlocked` (Java copy wiped) | The vault key never leaves the TEE/StrongBox; only the Keystore can use it, and only inside the authenticated callback |
| AES-256-GCM payload open, value pick (`Vault.openBlob`, `Trust.pick`) | `crypto::open_blob`, `approval::value_of` (key wiped after use) | — | — |
| Answer sealing ECDH P-256 + HKDF-SHA256 "perch-approval v1" + AES-GCM, exact signed bytes (`Vault.answer`) | `crypto::answer_bytes` (org.json key order) | — | — |
| Answer signature (SHA256withECDSA with the `answer` key) | `Engine::answer_signed` posts `{a, sig, by}` | `Vault.sign(bytes)` | The answer key is a non-exportable Keystore key |
| Deny with confirmation (`Approve.deny`, notification `Deny`) | `Engine::deny_start/deny_sign` (label, dialog texts) | `AlertDialog`; `ApprovalsActivity.Deny` receiver | Dialog and BroadcastReceiver are framework classes |
| One approval at a time (`Approve.busy`) | `Engine` session (`{busy}`), tokens, `approve_end` | — | — |
| Result lines, notification removal after answering (`Approve.send`) | `approval::sent_message`, host `cancel` | `NotificationManager.cancel` | NotificationManager is a system service |
| Key creation: StrongBox → TEE fallback, attestation challenge, `vaultMgfSpec`, key code, post once per key pair, status line (`Vault.create/publicInfo/code`, `ApprovalsActivity.keys`) | `Engine::keys_plan/keys_created/keys_post`, `util::key_code` | `Vault.create(challenge)`, `Vault.publicInfo()` (public keys + attestation chains), `BiometricManager.canAuthenticate` | AndroidKeyStore key generation/attestation and BiometricManager are Java-only |
| MGF1 spec of the vault cipher (0.16 keys vs newer) | `Prefs::mgf_spec` | `Vault.vaultCipher(mgf)` | Cipher init with the Keystore key |
| Approvals screen: list, cards, counts, empty view, footer, auto-open, errors (`ApprovalsActivity.load/show/card`) | `Engine::approvals_view`, `approval::card/empty_view/ago/until` | `ApprovalsActivity` lays out the cards (`Ui`) | Views/Activity |
| Look of the native screens (`Ui`) | — | `Ui.java` unchanged (colours, dp, view builders) | Pure View construction; nothing to decide |
| `/api/push` SSE client: X-Perch-App, Last-Event-ID, Accept, 300 s read timeout, hello on fresh install, notify → notification, bad events ignored, EOF/offline line, backoff 2..60 s with reset after 60 s up, kick (`PushService.loop/listen/dispatch`) | `push.rs`, `sse.rs`, `http::Kick` | — | — |
| Foreground service, ongoing status notification and its 3 actions (`PushService.onCreate/status`) | `notify::status_spec` (texts), `Engine` push thread | `PushService` (startForeground specialUse), host `status` | A foreground Service must be a Java class in the manifest |
| Reconnect on network change (`NetworkCallback`) | `push_kick` | `ConnectivityManager.registerDefaultNetworkCallback` → `pushKick` | ConnectivityManager callbacks are Java-only |
| Wake lock per event (10 s) | `push.rs` brackets each event with host `wake` | `PushService.wake(on)` | PowerManager.WakeLock is Java-only |
| Connected-since time in the device's locale | `push.rs` | host `timeShort` (`DateFormat`) | Locale-aware formatting of the user's settings |
| Channels, event → notification: channel, lock-screen text, intents, request codes, approve/deny actions, category, group (`Notifier.channels/show`) | `notify::channels/spec`, `util::java_hash` | `Notifier.show(spec)` builds `Notification` + `PendingIntent`s | NotificationManager / PendingIntent are Java-only |
| Delivery receipt `api/approvals/<id>/notified` (`Notifier.notified`) | `Engine::show` (uses host `notify`'s `enabled`) | `areNotificationsEnabled()` | System service |
| Self-update: hourly/forced check, in-front wait, permission note, download, SHA-256 verify, reports, "running" once, status lines (`Updater.check/install/report/reportRunning`) | `updater.rs` `update_check/update_once/download_verified/report/report_running` (streams to 0600 file, ≤ 256 MiB) | host `canInstall`, `note`, `install(path,size)` | `PackageManager.canRequestPackageInstalls` and `PackageInstaller` sessions are Java-only |
| Installer result: confirm now / note / cancel note / failure line (`Updater.Result`) | `Engine::install_result` | `Updater.Result` receiver → `installResult`; starts the confirm intent | The installer answers through a BroadcastReceiver with an Intent |
| Boot / package replaced restart (`BootReceiver`) | `pushWanted` | `BootReceiver` → `PushService.start` | Manifest receiver |
| WebView dashboard, file chooser, mic permission, back button (`MainActivity`) | `Engine::route/same_server/target/intent_link/error_page` | `MainActivity` owns the WebView, permissions, intents | WebView/Activity/runtime permissions are Java-only |
| Bridge `perchApp.insets/version/checkUpdates/approve/deny/open` | `insetsCss`, `version_json`, `updateCheck`, approval flow, `openScreen` | `@JavascriptInterface` methods forward to the engine | `addJavascriptInterface` needs a Java object |
| `window.perchApprovalResult(id,msg)` | `Engine::approval_result_js` (JSON quoting) | `evaluateJavascript` + Toast | WebView/Toast |
| Insets → CSS px `{t,b,l,r,kb}`, `window.perchInsets` (`Insets.forward/push`) | `Engine::set_insets/insets_js` | `OnApplyWindowInsetsListener` → `insets` | WindowInsets are delivered to Views |
| Offline page (`onReceivedError`) | `Engine::error_page` (escapes `&<>"'`) | `loadDataWithBaseURL` | WebView |
| Settings screen text, server validation (`SettingsActivity.refresh`) | `Engine::settings_state` | battery exemption flag from `PowerManager` | System service |
| Share target (new, not in the Java-only app): other apps' files and text go to the boss chat's composer | `share.rs`: `share_add` (only the shim's copies, names, link text, toast lines), `share_take` (once), `share_file` (address → copy) | `MainActivity.shareFrom` copies the `content://` streams into `cache/share/`, `perchApp.shared()`, `shouldInterceptRequest` answers `/app-share/<token>` from the copy | Intents, ContentResolver and the sender's read grant exist only in Java; the WebView must answer the request |
| Notification permission, battery-exemption prompt, system settings shortcuts | — | `MainActivity.setup/askBattery`, settings buttons | Runtime permissions and Settings intents are Java-only |

## Share target

perch is in Android's share sheet (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`, any type). The shim
copies each shared `content://` stream into `cache/share/<n>/` at once (the sender's read grant
ends with the activity), then the engine has the page take the batch: `window.perchShared()` →
`perchApp.shared()` → `{text, files: [{url, name, type}]}`. The page (`perch-ui`
`web/share.rs`) opens the boss chat, puts the text (a link, with its title) in the input and
fetches each `url` (`/app-share/<random token>`, answered by the WebView from the copy, never by
the server); the files then are attachments like picked ones, and nothing is sent until the user
taps Send. A share that starts the app waits until the page is up. `file://` URIs are refused
(another app could name perch's own files); the engine accepts only paths below `cache/share/`.
The copies are removed at the next process start, taken ones also at the next share after 10 min.

See `crates/perch-android/tests/` for full host-side unit and integration tests covering share handling, push streams, and all refusal checks.

## Deviations from the Java-only app

- The approval checks, deny and answer post run in Rust; a deny now loads the request before the
  confirmation dialog (the Java app loaded it after). A failed load says "Cannot be denied: …"
  in both paths.
- Engine API errors: a non-JSON error body (e.g. a proxy's HTML 502) yields `HTTP <code>: ` (Java threw
  the JSON parse error instead), see `Engine::api`.
- The offline page escapes `&<>"'` (Java escaped only `<`).
- The APK download is streamed to a 0600 file and verified before the PackageInstaller sees it
  (Java held it in memory); a mismatch never reaches the installer.
- TLS roots: Mozilla's (webpki-roots) instead of the Android system store; perch's Tailscale
  certificates are Let's Encrypt. User-installed CAs were not trusted before either (targetSdk 35).
- No HTTP proxy support (HttpURLConnection followed the system proxy; the tailnet needs none).

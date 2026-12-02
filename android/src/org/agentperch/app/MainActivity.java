package org.agentperch.app;

import android.Manifest;
import android.app.Activity;
import android.content.ClipData;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.Bundle;
import android.os.PowerManager;
import android.provider.Settings;
import android.view.View;
import android.webkit.JavascriptInterface;
import android.webkit.PermissionRequest;
import android.webkit.ValueCallback;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import org.json.JSONArray;
import org.json.JSONObject;

/** The dashboard in a WebView, plus the one-time setup: notification permission, battery
 * exemption, the push service, the update check. A notification tap opens its link here; what
 * another app shares goes to the boss chat's composer.
 * Which URLs stay in the WebView, the bridge's strings and the offline page come from the
 * engine; this class owns the WebView, permissions and intents. */
public class MainActivity extends Activity {
    private static final int REQ_FILES = 1, REQ_PERMS = 2;
    private WebView web;
    private ValueCallback<Uri[]> pendingFiles;
    private PermissionRequest pendingMic;

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        if (Engine.run(this, "server").optString("server").isEmpty()) {
            startActivity(new Intent(this, SettingsActivity.class));
            finish();
            return;
        }
        web = new WebView(this);
        web.setBackgroundColor(0xFF0B0D10);
        android.widget.FrameLayout root = new android.widget.FrameLayout(this);
        root.setBackgroundColor(0xFF0B0D10); // the dashboard's background behind the system bars
        root.addView(web);
        setContentView(root);
        Insets.forward(root, web);
        getWindow().getInsetsController().setSystemBarsAppearance(0,
                android.view.WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS | android.view.WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS);
        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setMediaPlaybackRequiresUserGesture(false);
        s.setAllowFileAccess(false);
        s.setAllowContentAccess(false);
        web.addJavascriptInterface(new Object() {
            /** The system bar, cutout and keyboard sizes in CSS px (Insets). */
            @JavascriptInterface
            public String insets() {
                return Engine.run(MainActivity.this, "insetsCss").optString("css");
            }

            /** For the page's "App" settings: version, update state, connection. */
            @JavascriptInterface
            public String version() {
                return Engine.run(MainActivity.this, "version").optString("json", "{}");
            }

            @JavascriptInterface
            public void checkUpdates() {
                Engine.run(MainActivity.this, "updateCheck", Engine.o("now", true, "evenInFront", true));
            }

            /** What another app shared and the page has not taken yet: text and the files' addresses. */
            @JavascriptInterface
            public String shared() {
                return Engine.run(MainActivity.this, "shareTake").optString("json", "{}");
            }

            /** The chat card's Approve action: the page passes only the request id; the engine loads and
             * checks the request itself and the prompt shows its own data. */
            @JavascriptInterface
            public void approve(String id) {
                runOnUiThread(() -> Approve.approve(MainActivity.this, String.valueOf(id), m -> answer(id, m), null));
            }

            /** The chat card's Deny action: asks once more natively, then sends a signed deny. */
            @JavascriptInterface
            public void deny(String id) {
                Approve.deny(MainActivity.this, String.valueOf(id), m -> answer(id, m), null);
            }

            /** The app's native screens and the system settings that matter for it. */
            @JavascriptInterface
            public void open(String screen) {
                Intent i;
                switch (Engine.run(MainActivity.this, "openScreen", Engine.o("screen", String.valueOf(screen))).optString("screen")) {
                    case "approvals": i = new Intent(MainActivity.this, ApprovalsActivity.class); break;
                    case "notifications": i = new Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, getPackageName()); break;
                    case "battery": i = new Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS); break;
                    default: i = new Intent(MainActivity.this, SettingsActivity.class); break;
                }
                runOnUiThread(() -> {
                    try {
                        startActivity(i);
                    } catch (RuntimeException ignored) {
                    }
                });
            }
        }, "perchApp");
        web.setWebViewClient(new WebViewClient() {
            @Override
            public boolean shouldOverrideUrlLoading(WebView v, WebResourceRequest r) {
                Uri u = r.getUrl();
                switch (Engine.run(MainActivity.this, "route", Engine.o("url", String.valueOf(u))).optString("route")) {
                    case "web":
                        return false;
                    case "settings":
                        startActivity(new Intent(MainActivity.this, SettingsActivity.class));
                        return true;
                    default:
                        // Links out of the dashboard open in the browser.
                        try {
                            startActivity(new Intent(Intent.ACTION_VIEW, u));
                        } catch (RuntimeException ignored) {
                        }
                        return true;
                }
            }

            /** A shared file's address: answered from its copy in the cache, never by the server. */
            @Override
            public WebResourceResponse shouldInterceptRequest(WebView v, WebResourceRequest r) {
                String path = r.getUrl().getPath();
                if (path == null || !path.startsWith("/app-share/")) return null;
                JSONObject f = Engine.run(MainActivity.this, "shareFile", Engine.o("url", String.valueOf(r.getUrl())));
                try {
                    return new WebResourceResponse(f.getString("mime"), null, new java.io.FileInputStream(f.getString("path")));
                } catch (Exception e) {
                    return new WebResourceResponse("text/plain", "utf-8", 404, "Not Found", null, new java.io.ByteArrayInputStream(new byte[0]));
                }
            }

            @Override
            public void onPageFinished(WebView v, String url) {
                Insets.push(v);
            }

            @Override
            public void onReceivedError(WebView v, WebResourceRequest r, WebResourceError e) {
                if (!r.isForMainFrame()) return;
                String html = Engine.run(MainActivity.this, "errorPage", Engine.o("description", String.valueOf(e.getDescription()))).optString("html");
                v.loadDataWithBaseURL(null, html, "text/html", "utf-8", null);
            }
        });
        web.setWebChromeClient(new WebChromeClient() {
            @Override
            public void onPermissionRequest(PermissionRequest r) {
                // Only the perch page, only the microphone (dictation).
                boolean same = Engine.run(MainActivity.this, "sameServer", Engine.o("url", String.valueOf(r.getOrigin()))).optBoolean("same");
                if (!same || !java.util.Arrays.asList(r.getResources()).contains(PermissionRequest.RESOURCE_AUDIO_CAPTURE)) {
                    r.deny();
                    return;
                }
                if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) {
                    r.grant(new String[] {PermissionRequest.RESOURCE_AUDIO_CAPTURE});
                } else {
                    pendingMic = r;
                    requestPermissions(new String[] {Manifest.permission.RECORD_AUDIO}, REQ_PERMS);
                }
            }

            @Override
            public boolean onShowFileChooser(WebView v, ValueCallback<Uri[]> cb, FileChooserParams p) {
                if (pendingFiles != null) pendingFiles.onReceiveValue(null);
                pendingFiles = cb;
                Intent i = p.createIntent();
                if (p.getMode() == FileChooserParams.MODE_OPEN_MULTIPLE) {
                    i.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
                }
                try {
                    startActivityForResult(i, REQ_FILES);
                } catch (RuntimeException e) {
                    pendingFiles = null;
                    return false;
                }
                return true;
            }
        });
        web.loadUrl(target(getIntent()));
        approveFrom(getIntent());
        if (saved == null) shareFrom(getIntent());
        new Thread(() -> ApprovalsActivity.keys(getApplicationContext()), "perch-keys").start(); // approvals work from the tab
        setup();
    }

    /** The server, or the link of the notification that opened us. */
    private String target(Intent i) {
        String link = i == null ? null : i.getStringExtra("link");
        return Engine.run(this, "target", link == null ? null : Engine.o("link", link)).optString("url");
    }

    /** An approval's outcome, to the page's card (window.perchApprovalResult) and as a toast. */
    private void answer(String id, String msg) {
        android.util.Log.i(Engine.TAG, "approval " + id + ": " + msg);
        String js = Engine.run(this, "approvalResultJs", Engine.o("id", String.valueOf(id), "msg", msg)).optString("js");
        runOnUiThread(() -> {
            android.widget.Toast.makeText(this, msg, android.widget.Toast.LENGTH_LONG).show();
            web.evaluateJavascript(js, null);
        });
    }

    @Override
    protected void onResume() {
        super.onResume();
        Engine.run(this, "visible", Engine.o("visible", true));
        Engine.run(this, "front", Engine.o("delta", 1));
        Engine.run(this, "updateCheck", Engine.o("now", true));
    }

    @Override
    protected void onPause() {
        Engine.run(this, "visible", Engine.o("visible", false));
        Engine.run(this, "front", Engine.o("delta", -1));
        super.onPause();
    }

    @Override
    protected void onStop() {
        super.onStop();
        Engine.run(this, "updateCheck", Engine.o("now", true)); // left the app: a waiting update installs now
    }

    @Override
    protected void onNewIntent(Intent i) {
        super.onNewIntent(i);
        String link = i.getStringExtra("link");
        if (web != null && link != null) {
            JSONObject r = Engine.run(this, "intentLink", Engine.o("link", link));
            if (r.has("js")) web.evaluateJavascript(r.optString("js"), null);
            else if (r.has("load")) web.loadUrl(r.optString("load"));
        }
        approveFrom(i);
        shareFrom(i);
    }

    /** Another app's share (ACTION_SEND): its streams are copied into the cache now, while its
     * read grant holds; the engine then has the page take them into the boss chat's composer. */
    private void shareFrom(Intent i) {
        String act = i == null ? null : i.getAction();
        if (!Intent.ACTION_SEND.equals(act) && !Intent.ACTION_SEND_MULTIPLE.equals(act)) return;
        if ((i.getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0) return; // reopened from Recents
        java.util.LinkedHashSet<Uri> uris = new java.util.LinkedHashSet<>();
        CharSequence clipText = null;
        try {
            if (Intent.ACTION_SEND.equals(act)) {
                uris.add(i.getParcelableExtra(Intent.EXTRA_STREAM, Uri.class));
            } else {
                java.util.ArrayList<Uri> l = i.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri.class);
                if (l != null) uris.addAll(l);
            }
            ClipData clip = i.getClipData();
            for (int n = 0; clip != null && n < clip.getItemCount(); n++) {
                uris.add(clip.getItemAt(n).getUri());
                if (clipText == null) clipText = clip.getItemAt(n).getText();
            }
        } catch (RuntimeException e) {
            android.util.Log.w(Engine.TAG, "share: " + e);
        }
        CharSequence extra = i.getCharSequenceExtra(Intent.EXTRA_TEXT);
        CharSequence text = extra != null ? extra : clipText;
        String subject = i.getStringExtra(Intent.EXTRA_SUBJECT);
        i.setAction(Intent.ACTION_MAIN); // handled: a recreated activity does not share it again
        java.io.File dir = new java.io.File(getCacheDir(), "share/" + System.nanoTime());
        new Thread(() -> {
            JSONArray files = new JSONArray();
            int n = 0;
            for (Uri u : uris) {
                // Only another app's content: never a file path (it could name our own data).
                if (u == null || !"content".equals(u.getScheme())) continue;
                java.io.File f = new java.io.File(dir, String.valueOf(n++));
                String name = null;
                try (android.database.Cursor c = getContentResolver().query(u, new String[] {android.provider.OpenableColumns.DISPLAY_NAME}, null, null, null)) {
                    if (c != null && c.moveToFirst()) name = c.getString(0);
                } catch (RuntimeException ignored) {
                }
                try (java.io.InputStream in = getContentResolver().openInputStream(u)) {
                    dir.mkdirs();
                    java.nio.file.Files.copy(in, f.toPath());
                } catch (Exception e) {
                    android.util.Log.w(Engine.TAG, "share " + u + ": " + e);
                }
                String mime = getContentResolver().getType(u);
                files.put(Engine.o("path", f.getPath(), "name", name != null ? name : String.valueOf(u.getLastPathSegment()), "mime", mime == null ? "" : mime));
            }
            JSONObject r = Engine.run(this, "share", Engine.o("subject", subject == null ? "" : subject, "text", text == null ? "" : text.toString(), "files", files));
            runOnUiThread(() -> {
                if (isDestroyed()) return;
                if (r.has("say")) android.widget.Toast.makeText(this, r.optString("say"), android.widget.Toast.LENGTH_LONG).show();
                if (r.has("js") && web != null) web.evaluateJavascript(r.optString("js"), null);
            });
        }, "perch-share").start();
    }

    /** The notification's Approve action: straight into the fingerprint prompt, over the Approvals tab. */
    private void approveFrom(Intent i) {
        String id = i == null ? null : i.getStringExtra("approve");
        if (id == null) return;
        i.removeExtra("approve");
        Approve.approve(this, id, m -> answer(id, m), null);
    }

    private void setup() {
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[] {Manifest.permission.POST_NOTIFICATIONS}, REQ_PERMS);
        } else {
            askBattery();
        }
        PushService.start(this);
    }

    /** Without the exemption Doze cuts the connection; the system asks the user once. */
    private void askBattery() {
        PowerManager pm = getSystemService(PowerManager.class);
        if (pm.isIgnoringBatteryOptimizations(getPackageName())) return;
        try {
            startActivity(new Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:" + getPackageName())));
        } catch (RuntimeException ignored) {
        }
    }

    @Override
    public void onRequestPermissionsResult(int code, String[] perms, int[] res) {
        for (int i = 0; i < perms.length; i++) {
            boolean granted = res.length > i && res[i] == PackageManager.PERMISSION_GRANTED;
            if (perms[i].equals(Manifest.permission.POST_NOTIFICATIONS)) {
                askBattery();
                PushService.start(this);
            } else if (perms[i].equals(Manifest.permission.RECORD_AUDIO) && pendingMic != null) {
                if (granted) pendingMic.grant(new String[] {PermissionRequest.RESOURCE_AUDIO_CAPTURE});
                else pendingMic.deny();
                pendingMic = null;
            }
        }
    }

    static Uri[] parseFileChooserResult(int result, Intent data) {
        if (result != RESULT_OK || data == null) return null;
        ClipData clip = data.getClipData();
        if (clip != null && clip.getItemCount() > 0) {
            java.util.ArrayList<Uri> uris = new java.util.ArrayList<>(clip.getItemCount());
            for (int i = 0; i < clip.getItemCount(); i++) {
                Uri u = clip.getItemAt(i).getUri();
                if (u != null) uris.add(u);
            }
            return uris.isEmpty() ? null : uris.toArray(new Uri[0]);
        }
        Uri single = data.getData();
        if (single != null) return new Uri[] {single};
        return WebChromeClient.FileChooserParams.parseResult(result, data);
    }

    @Override
    protected void onActivityResult(int code, int result, Intent data) {
        if (code == REQ_FILES && pendingFiles != null) {
            pendingFiles.onReceiveValue(parseFileChooserResult(result, data));
            pendingFiles = null;
        }
    }

    @Override
    public void onBackPressed() {
        if (web != null && web.canGoBack()) web.goBack();
        else super.onBackPressed();
    }

    @Override
    protected void onDestroy() {
        if (web != null) {
            web.setVisibility(View.GONE);
            web.destroy();
        }
        super.onDestroy();
    }
}

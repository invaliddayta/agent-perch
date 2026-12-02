package org.agentperch.app;

import android.app.NotificationManager;
import android.content.Context;
import android.content.pm.PackageInfo;
import android.os.Build;
import android.util.Log;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.File;
import java.text.DateFormat;
import java.util.Date;

/**
 * The bridge to the Rust engine (libperch_android.so, crates/perch-android). All app logic lives
 * there: HTTP(S), the push link, trust and approval checks, crypto, the updater, every text.
 * This class only starts it once per process and lends it the OS services only Java can reach
 * (OsHost below). See android/README.md for the inventory.
 */
final class Engine {
    static final String TAG = "perch";

    static {
        System.loadLibrary("perch_android");
    }

    private Engine() {}

    /** What the engine asks of Android (any thread). */
    interface Host {
        String host(String op, String json);
    }

    private static native String init(String config, Host host);

    private static native String call(String op, String json);

    /** After the fingerprint: the Keystore-unwrapped blob key; Rust wipes its copy. */
    static native String unlocked(String token, byte[] key);

    private static volatile boolean ready;

    /** Starts the engine (once per process; from any entry point). */
    static void ensure(Context c) {
        if (ready) return;
        synchronized (Engine.class) {
            if (ready) return;
            Context app = c.getApplicationContext();
            JSONObject cfg = new JSONObject();
            try {
                PackageInfo pi = app.getPackageManager().getPackageInfo(app.getPackageName(), 0);
                cfg.put("filesDir", app.getFilesDir().getAbsolutePath());
                cfg.put("cacheDir", app.getCacheDir().getAbsolutePath());
                cfg.put("defaultServer", app.getString(R.string.default_server));
                cfg.put("versionCode", pi.getLongVersionCode());
                cfg.put("versionName", pi.versionName);
                cfg.put("device", Build.MODEL + ", Android " + Build.VERSION.RELEASE); // ASCII: it goes in a header
                // First start after the Java-only app: its SharedPreferences, once (pin, replay store).
                if (!new File(app.getFilesDir(), "perch-prefs.json").exists())
                    cfg.put("legacy", new JSONObject(app.getSharedPreferences("perch", Context.MODE_PRIVATE).getAll()));
                JSONObject keys = Vault.publicKeys();
                if (keys != null) cfg.put("phoneKeys", keys);
            } catch (Exception e) {
                Log.w(TAG, "engine config: " + e);
            }
            init(cfg.toString(), new OsHost(app));
            ready = true;
        }
    }

    /** One engine call; never throws ({} on a broken reply). */
    static JSONObject run(Context c, String op, JSONObject arg) {
        ensure(c);
        try {
            return new JSONObject(call(op, arg == null ? "{}" : arg.toString()));
        } catch (JSONException e) {
            return new JSONObject();
        }
    }

    static JSONObject run(Context c, String op) {
        return run(c, op, null);
    }

    /** {k1: v1, k2: v2, …} */
    static JSONObject o(Object... kv) {
        JSONObject o = new JSONObject();
        try {
            for (int i = 0; i + 1 < kv.length; i += 2) o.put((String) kv[i], kv[i + 1]);
        } catch (JSONException e) {
            throw new IllegalStateException(e);
        }
        return o;
    }

    /** The OS services the engine calls back into. */
    private static final class OsHost implements Host {
        private final Context app;

        OsHost(Context app) {
            this.app = app;
        }

        @Override
        public String host(String op, String json) {
            try {
                JSONObject a = new JSONObject(json);
                switch (op) {
                    case "notify":
                        return Notifier.show(app, a).toString();
                    case "cancel":
                        app.getSystemService(NotificationManager.class).cancel(a.getString("tag"), 0);
                        return "{}";
                    case "cancelChannel":
                        Notifier.cancelChannel(app, a.getString("channel"));
                        return "{}";
                    case "status":
                        PushService.status(app, a);
                        return "{}";
                    case "wake":
                        PushService.wake(a.optBoolean("on"));
                        return "{}";
                    case "timeShort":
                        return o("text", DateFormat.getTimeInstance(DateFormat.SHORT).format(new Date(a.getLong("ms")))).toString();
                    case "canInstall":
                        return o("ok", app.getPackageManager().canRequestPackageInstalls()).toString();
                    case "install": {
                        String err = Updater.install(app, a.getString("path"), a.getLong("size"));
                        return err == null ? "{}" : o("error", err).toString();
                    }
                    case "note":
                        Updater.note(app, a, null);
                        return "{}";
                    case "log":
                        Log.i(TAG, a.optString("msg"));
                        return "{}";
                    default:
                        return "{}";
                }
            } catch (Exception e) {
                Log.w(TAG, "host " + op + ": " + e);
                return o("error", String.valueOf(e)).toString();
            }
        }
    }
}

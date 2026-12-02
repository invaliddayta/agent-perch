package org.agentperch.app;

import android.app.Notification;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageInstaller;
import android.net.Uri;
import android.os.Build;
import android.provider.Settings;

import org.json.JSONObject;

import java.io.File;
import java.io.FileInputStream;
import java.io.InputStream;
import java.io.OutputStream;

/**
 * The OS half of the self-updater. The engine checks /app/version, downloads the APK, verifies
 * its SHA-256 and decides when to install (updater.rs); this class only hands the verified file
 * to the PackageInstaller (USER_ACTION_NOT_REQUIRED: Android 12+ installs an app's update of
 * itself without a dialog once "Install unknown apps" is allowed), shows the engine's notes and
 * passes the installer's answer back.
 */
final class Updater {
    private Updater() {}

    /** Commits the verified APK at path; null on success, else the error. */
    static String install(Context c, String path, long size) {
        File f = new File(path);
        try {
            PackageInstaller pi = c.getPackageManager().getPackageInstaller();
            PackageInstaller.SessionParams p = new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
            p.setAppPackageName(c.getPackageName());
            p.setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED);
            if (Build.VERSION.SDK_INT >= 34) p.setRequestUpdateOwnership(true);
            int id = pi.createSession(p);
            try (PackageInstaller.Session s = pi.openSession(id)) {
                try (OutputStream out = s.openWrite("perch.apk", 0, size); InputStream in = new FileInputStream(f)) {
                    byte[] buf = new byte[65536];
                    for (int n; (n = in.read(buf)) > 0; ) out.write(buf, 0, n);
                    s.fsync(out);
                }
                Intent done = new Intent(c, Result.class).setAction("result");
                // Mutable: the installer fills in the status extras.
                s.commit(PendingIntent.getBroadcast(c, 2, done, PendingIntent.FLAG_MUTABLE | PendingIntent.FLAG_UPDATE_CURRENT).getIntentSender());
            }
            return null;
        } catch (Exception e) {
            return String.valueOf(e.getMessage());
        }
    }

    /** An updater note from the engine ({id, channel, title, text, tap}); tap = "unknown-sources"
     * or, with confirm != null, the installer's confirmation. */
    static void note(Context c, JSONObject n, Intent confirm) {
        JSONObject ch = n.optJSONObject("channel");
        if (ch != null) Notifier.channel(c, ch);
        Intent tap = confirm != null ? confirm
                : new Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + c.getPackageName()));
        PendingIntent pi = PendingIntent.getActivity(c, 1, tap.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        c.getSystemService(NotificationManager.class).notify(n.optInt("id", 2),
                new Notification.Builder(c, ch == null ? "updates" : ch.optString("id")).setSmallIcon(R.drawable.ic_stat)
                        .setContentTitle(n.optString("title")).setContentText(n.optString("text"))
                        .setContentIntent(pi).setAutoCancel(true).build());
    }

    /** The installer's answers, to the engine (which reports and says what to show). */
    public static class Result extends BroadcastReceiver {
        @Override
        public void onReceive(Context c, Intent i) {
            int status = i.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE);
            Intent confirm = i.getParcelableExtra(Intent.EXTRA_INTENT, Intent.class);
            JSONObject r = Engine.run(c, "installResult", Engine.o("status", status,
                    "message", String.valueOf(i.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)), "hasConfirm", confirm != null));
            switch (r.optString("action")) {
                case "confirm":
                    c.startActivity(confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                    break;
                case "note":
                    note(c, r, confirm);
                    break;
                case "cancelNote":
                    c.getSystemService(NotificationManager.class).cancel(r.optInt("id", 2));
                    break;
                default:
                    break;
            }
        }
    }
}

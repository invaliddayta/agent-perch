package org.agentperch.app;

import android.app.Notification;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.net.ConnectivityManager;
import android.net.Network;
import android.os.IBinder;
import android.os.PowerManager;
import android.util.Log;

import org.json.JSONObject;

/**
 * The foreground service (type specialUse, battery exempt) that keeps the engine's /api/push
 * link alive through Doze, the way ntfy does without Google. The link itself (SSE, Last-Event-ID,
 * backoff, notifications, hourly update check) runs in the engine (push.rs); this class only owns
 * the Android lifetime: the ongoing notification, the wake lock, network changes.
 */
public class PushService extends Service {
    private static final int ID = 1;
    private static volatile PowerManager.WakeLock wake;
    private ConnectivityManager.NetworkCallback netCallback;

    static void start(Context c) {
        if (!Engine.run(c, "pushWanted").optBoolean("wanted")) return;
        try {
            c.startForegroundService(new Intent(c, PushService.class));
        } catch (RuntimeException e) {
            Log.w(Engine.TAG, "cannot start the push service: " + e);
        }
    }

    @Override
    public void onCreate() {
        super.onCreate();
        Notifier.channels(this);
        startForeground(ID, build(this, Engine.run(this, "statusText", Engine.o("link", "connecting"))),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
        wake = getSystemService(PowerManager.class).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "perch:event");
        // A new network (Wi-Fi <-> mobile, the VPN coming back): reconnect at once.
        netCallback = new ConnectivityManager.NetworkCallback() {
            @Override
            public void onAvailable(Network network) {
                Engine.run(PushService.this, "pushKick");
            }
        };
        getSystemService(ConnectivityManager.class).registerDefaultNetworkCallback(netCallback);
        Engine.run(this, "pushStart");
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && intent.getBooleanExtra("reconnect", false)) Engine.run(this, "pushKick");
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        try {
            getSystemService(ConnectivityManager.class).unregisterNetworkCallback(netCallback);
        } catch (RuntimeException ignored) {
        }
        Engine.run(this, "pushStop");
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    /** The engine's link line changed: the ongoing notification follows. */
    static void status(Context c, JSONObject spec) {
        c.getSystemService(NotificationManager.class).notify(ID, build(c, spec));
    }

    /** Held while one event turns into a notification (at most 10 s). */
    static void wake(boolean on) {
        PowerManager.WakeLock w = wake;
        if (w == null) return;
        if (on) w.acquire(10_000);
        else if (w.isHeld()) w.release();
    }

    private static Notification build(Context c, JSONObject s) {
        PendingIntent open = PendingIntent.getActivity(c, 0, new Intent(c, SettingsActivity.class),
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        PendingIntent app = PendingIntent.getActivity(c, 1, new Intent(c, MainActivity.class),
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        PendingIntent approvals = PendingIntent.getActivity(c, 2, new Intent(c, MainActivity.class).putExtra("link", s.optString("approvalsLink"))
                        .setData(android.net.Uri.parse("perch://open/approvals")).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        return new Notification.Builder(c, "service")
                .setSmallIcon(R.drawable.ic_stat)
                .setContentTitle(s.optString("title", "perch"))
                .setContentText(s.optString("text"))
                .setContentIntent(open)
                .addAction(new Notification.Action.Builder(null, s.optString("open"), app).build())
                .addAction(new Notification.Action.Builder(null, s.optString("approvals"), approvals).build())
                .addAction(new Notification.Action.Builder(null, s.optString("settings"), open).build())
                .setOngoing(true)
                .setShowWhen(false)
                .build();
    }
}

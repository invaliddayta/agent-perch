package org.agentperch.app;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.service.notification.StatusBarNotification;

import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Builds Android notifications from the engine's specs (crates/perch-android/src/notify.rs says
 * channel, texts, intents and request codes; perch's event → spec happens there).
 */
final class Notifier {
    private Notifier() {}

    /** The channels, as the engine lists them. */
    static void channels(Context c) {
        JSONArray a = Engine.run(c, "channels").optJSONArray("channels");
        if (a == null) return;
        for (int i = 0; i < a.length(); i++) channel(c, a.optJSONObject(i));
    }

    static void channel(Context c, JSONObject s) {
        int imp;
        switch (s.optString("importance")) {
            case "min": imp = NotificationManager.IMPORTANCE_MIN; break;
            case "high": imp = NotificationManager.IMPORTANCE_HIGH; break;
            default: imp = NotificationManager.IMPORTANCE_DEFAULT; break;
        }
        NotificationChannel ch = new NotificationChannel(s.optString("id"), s.optString("name"), imp);
        if (!s.optString("description").isEmpty()) ch.setDescription(s.optString("description"));
        ch.setShowBadge(s.optBoolean("badge", true));
        c.getSystemService(NotificationManager.class).createNotificationChannel(ch);
    }

    /** Cancels every active notification in `channel` (e.g. "boss" when the app becomes visible). */
    static void cancelChannel(Context c, String channel) {
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        for (StatusBarNotification sbn : nm.getActiveNotifications()) {
            if (channel.equals(sbn.getNotification().getChannelId())) {
                nm.cancel(sbn.getTag(), sbn.getId());
            }
        }
    }

    /** One notification from a spec; returns {enabled} (whether notifications show at all). */
    static JSONObject show(Context c, JSONObject s) throws Exception {
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        String tag = s.optString("tag"), channel = s.optString("channel");
        String title = s.optString("title"), body = s.optString("body");
        boolean sameActive = false;
        for (StatusBarNotification sbn : nm.getActiveNotifications()) {
            if (sbn.getId() == 0 && tag.equals(sbn.getTag())) {
                Bundle ex = sbn.getNotification().extras;
                if (ex != null
                        && title.equals(String.valueOf(ex.getCharSequence(Notification.EXTRA_TITLE)))
                        && body.equals(String.valueOf(ex.getCharSequence(Notification.EXTRA_TEXT)))) {
                    sameActive = true;
                }
                break;
            }
        }
        Intent open = new Intent(c, MainActivity.class)
                .setAction(Intent.ACTION_VIEW)
                .setData(Uri.parse(s.optString("data")))
                .putExtra("link", s.optString("link"))
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent pi = PendingIntent.getActivity(c, s.optInt("requestCode"), open, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Notification pub = new Notification.Builder(c, channel).setSmallIcon(R.drawable.ic_stat)
                .setContentTitle(s.optString("publicTitle")).setContentText(s.optString("publicText")).build();
        Notification.Builder nb = new Notification.Builder(c, channel);
        JSONObject ap = s.optJSONObject("approve");
        if (ap != null) {
            String id = ap.optString("id");
            Intent ok = new Intent(c, MainActivity.class).putExtra("approve", id).putExtra("link", ap.optString("link"))
                    .setData(Uri.parse(ap.optString("data")))
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_SINGLE_TOP);
            Intent no = new Intent(c, ApprovalsActivity.Deny.class).putExtra("id", id).setData(Uri.parse(ap.optString("denyData")));
            nb.addAction(new Notification.Action.Builder(null, ap.optString("ok"),
                    PendingIntent.getActivity(c, ap.optInt("okCode"), ok, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT)).build());
            nb.addAction(new Notification.Action.Builder(null, ap.optString("no"),
                    PendingIntent.getBroadcast(c, ap.optInt("noCode"), no, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT)).build());
        }
        Notification n = nb
                .setSmallIcon(R.drawable.ic_stat)
                .setColor(Ui.ACCENT)
                .setGroup(s.optString("group")) // own group per kind: never bundled under the connection notification
                .setContentTitle(title)
                .setContentText(body)
                .setStyle(new Notification.BigTextStyle().bigText(body))
                .setContentIntent(pi)
                .setAutoCancel(true)
                .setOnlyAlertOnce(sameActive)
                .setWhen(s.optLong("when", System.currentTimeMillis()))
                .setShowWhen(true)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(pub)
                .setCategory("msg".equals(s.optString("category")) ? Notification.CATEGORY_MESSAGE : Notification.CATEGORY_STATUS)
                .build();
        nm.notify(tag, 0, n);
        return new JSONObject().put("enabled", nm.areNotificationsEnabled());
    }
}

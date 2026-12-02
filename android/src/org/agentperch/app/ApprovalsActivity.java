package org.agentperch.app;

import android.app.Activity;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.hardware.biometrics.BiometricManager;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Base64;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.concurrent.Executor;
import java.util.concurrent.Executors;

/**
 * Open approval requests, one card each, in the dashboard's look. The engine decodes every card
 * from the request bytes themselves and says which may be approved; this screen only lays them
 * out. The main path is the card in the dashboard's chat; this screen is the fallback.
 *
 * Intent extras: "approve" = request id to go straight into its fingerprint prompt.
 */
public class ApprovalsActivity extends Activity {
    private LinearLayout list;
    private TextView title, count, msg, footer;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final Executor bg = Executors.newSingleThreadExecutor();
    private volatile boolean busy;
    private String autoApprove;
    private final Runnable poll = new Runnable() {
        @Override
        public void run() {
            if (!busy) load();
            ui.postDelayed(this, 5000);
        }
    };

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        Engine.ensure(this);
        int pad = Ui.dp(this, 16);
        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(Ui.BG);

        LinearLayout head = new LinearLayout(this);
        head.setGravity(Gravity.CENTER_VERTICAL);
        head.setPadding(pad + Ui.dp(this, 4), Ui.dp(this, 14), pad + Ui.dp(this, 4), Ui.dp(this, 14));
        head.setBackgroundColor(Ui.BG2);
        title = Ui.text(this, "Approvals", 20, Ui.TEXT, 700);
        head.addView(title, Ui.lp(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1));
        count = Ui.text(this, "", 13, Ui.DIM, 550);
        head.addView(count);
        root.addView(head);
        View rule = new View(this);
        rule.setBackgroundColor(Ui.LINE);
        root.addView(rule, Ui.lp(ViewGroup.LayoutParams.MATCH_PARENT, Ui.dp(this, 1), 0));

        list = new LinearLayout(this);
        list.setOrientation(LinearLayout.VERTICAL);
        list.setPadding(pad, pad, pad, pad);
        ScrollView sv = new ScrollView(this);
        sv.setFillViewport(true);
        sv.addView(list, new ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        root.addView(sv, Ui.lp(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1));

        msg = Ui.text(this, "", 13.5f, Ui.TEXT2, 500);
        msg.setBackground(Ui.box(this, Ui.SURFACE2, Ui.LINE2, 10));
        msg.setPadding(Ui.dp(this, 14), Ui.dp(this, 10), Ui.dp(this, 14), Ui.dp(this, 10));
        msg.setVisibility(View.GONE);
        LinearLayout.LayoutParams mp = Ui.lp(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, 0);
        mp.setMargins(pad, 0, pad, Ui.dp(this, 8));
        root.addView(msg, mp);
        footer = Ui.text(this, "", 11.5f, Ui.FAINT, 450);
        footer.setGravity(Gravity.CENTER);
        footer.setPadding(pad, Ui.dp(this, 4), pad, Ui.dp(this, 12));
        root.addView(footer);

        setContentView(root);
        Insets.pad(root);
        getWindow().getInsetsController().setSystemBarsAppearance(0,
                android.view.WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS | android.view.WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS);
        autoApprove = getIntent().getStringExtra("approve");
        bg.execute(this::ensureKeys);
    }

    @Override
    protected void onNewIntent(Intent i) {
        super.onNewIntent(i);
        autoApprove = i.getStringExtra("approve");
        load();
    }

    /** First start: create the keys and hand their public halves (with attestation) to perch. */
    private void ensureKeys() {
        String line = keys(this);
        ui.post(() -> footer.setText(line));
        ui.post(this::load);
    }

    /** The Keystore part of key setup (from any screen, off the main thread); the engine decides
     * and posts. Returns the status line. */
    static String keys(Context c) {
        try {
            boolean ready = Vault.ready();
            boolean can = ready || c.getSystemService(BiometricManager.class)
                    .canAuthenticate(BiometricManager.Authenticators.BIOMETRIC_STRONG) == BiometricManager.BIOMETRIC_SUCCESS;
            JSONObject plan = Engine.run(c, "keysPlan", Engine.o("ready", ready, "canAuth", can));
            if (plan.has("line")) return plan.optString("line");
            if ("create".equals(plan.optString("action"))) {
                boolean strongbox = Vault.create(Base64.decode(plan.getString("challenge"), Base64.DEFAULT));
                Engine.run(c, "keysCreated", Engine.o("strongbox", strongbox));
            }
            return Engine.run(c, "keysPost", Vault.publicInfo()).optString("line");
        } catch (Exception e) {
            return Engine.run(c, "keysFailed", Engine.o("error", String.valueOf(e.getMessage()))).optString("line");
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        Engine.run(this, "front", Engine.o("delta", 1));
        ui.post(poll);
    }

    @Override
    protected void onPause() {
        Engine.run(this, "front", Engine.o("delta", -1));
        ui.removeCallbacks(poll);
        super.onPause();
    }

    private final Runnable hideMsg = () -> msg.setVisibility(View.GONE);

    private void say(String s) {
        ui.post(() -> {
            msg.setText(s);
            msg.setVisibility(s.isEmpty() ? View.GONE : View.VISIBLE);
            ui.removeCallbacks(hideMsg);
            if (!s.isEmpty()) ui.postDelayed(hideMsg, 8000);
        });
    }

    private void load() {
        String auto = autoApprove;
        bg.execute(() -> {
            JSONObject v = Engine.run(this, "approvalsView", auto == null ? null : Engine.o("auto", auto));
            ui.post(() -> show(v));
        });
    }

    private void show(JSONObject v) {
        if (v.has("footer")) footer.setText(v.optString("footer"));
        if (v.has("say")) say(v.optString("say"));
        title.setText(v.optString("title", "Approvals"));
        JSONArray cards = v.optJSONArray("cards");
        if (busy || cards == null) return;
        list.removeAllViews();
        for (int i = 0; i < cards.length(); i++) list.addView(card(cards.optJSONObject(i)));
        count.setText(v.optString("count"));
        JSONObject empty = v.optJSONObject("empty");
        if (empty != null) showEmpty(empty);
        String auto = v.optString("auto", "");
        if (!v.isNull("auto") && !auto.isEmpty()) {
            autoApprove = null;
            decide(auto, null, true);
        }
    }

    private void showEmpty(JSONObject v) {
        LinearLayout e = new LinearLayout(this);
        e.setOrientation(LinearLayout.VERTICAL);
        e.setGravity(Gravity.CENTER);
        e.setPadding(Ui.dp(this, 24), Ui.dp(this, 96), Ui.dp(this, 24), 0);
        FrameLayout ring = new FrameLayout(this);
        ring.setBackground(Ui.box(this, Ui.SURFACE, Ui.LINE, 40));
        ImageView icon = new ImageView(this);
        icon.setImageResource(R.drawable.ic_fingerprint);
        icon.setColorFilter(Ui.FAINT);
        int s = Ui.dp(this, 36);
        ring.addView(icon, new FrameLayout.LayoutParams(s, s, Gravity.CENTER));
        e.addView(ring, new LinearLayout.LayoutParams(Ui.dp(this, 80), Ui.dp(this, 80)));
        TextView t = Ui.text(this, v.optString("title"), 17, Ui.TEXT, 650);
        t.setGravity(Gravity.CENTER);
        t.setPadding(0, Ui.dp(this, 18), 0, Ui.dp(this, 6));
        e.addView(t);
        TextView sub = Ui.text(this, v.optString("sub"), 13.5f, Ui.DIM, 450);
        sub.setGravity(Gravity.CENTER);
        e.addView(sub);
        list.addView(e);
    }

    private View card(JSONObject q) {
        LinearLayout c = Ui.card(this);
        LinearLayout.LayoutParams lp = Ui.lp(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, 0);
        lp.bottomMargin = Ui.dp(this, 12);
        c.setLayoutParams(lp);

        LinearLayout top = new LinearLayout(this);
        top.setGravity(Gravity.CENTER_VERTICAL);
        View dot = new View(this);
        dot.setBackground(Ui.box(this, Ui.NEEDS, 0, 4));
        LinearLayout.LayoutParams dp = Ui.lp(Ui.dp(this, 8), Ui.dp(this, 8), 0);
        dp.rightMargin = Ui.dp(this, 8);
        top.addView(dot, dp);
        top.addView(Ui.text(this, q.optString("who"), 14, Ui.TEXT2, 600), Ui.lp(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1));
        top.addView(Ui.text(this, q.optString("meta"), 12.5f, Ui.FAINT, 450));
        c.addView(top);

        TextView entry = Ui.mono(this, q.optString("entry"), 17, Ui.TEXT);
        entry.setPadding(0, Ui.dp(this, 12), 0, Ui.dp(this, 2));
        c.addView(entry);
        c.addView(Ui.text(this, q.optString("wants"), 12.5f, Ui.FAINT, 450));

        String purpose = q.optString("purpose");
        if (!purpose.isEmpty()) {
            TextView lab = Ui.text(this, q.optString("purposeLabel"), 10.5f, Ui.FAINT, 600);
            lab.setLetterSpacing(0.06f);
            lab.setPadding(0, Ui.dp(this, 14), 0, Ui.dp(this, 4));
            c.addView(lab);
            c.addView(Ui.text(this, purpose, 14.5f, Ui.TEXT2, 450));
        }
        String caller = q.optString("caller");
        if (!caller.isEmpty()) {
            TextView cmd = Ui.mono(this, caller, 12.5f, Ui.DIM);
            cmd.setBackground(Ui.box(this, Ui.BG2, Ui.LINE, 8));
            cmd.setPadding(Ui.dp(this, 10), Ui.dp(this, 8), Ui.dp(this, 10), Ui.dp(this, 8));
            LinearLayout.LayoutParams cp = Ui.lp(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, 0);
            cp.topMargin = Ui.dp(this, 8);
            c.addView(cmd, cp);
        }

        LinearLayout chips = new LinearLayout(this);
        chips.setGravity(Gravity.CENTER_VERTICAL);
        chips.setPadding(0, Ui.dp(this, 12), 0, 0);
        chips.addView(Ui.text(this, q.optString("expires"), 12.5f, Ui.FAINT, 450), Ui.lp(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1));
        if (!q.isNull("test")) chips.addView(Ui.chip(this, q.optString("test"), Ui.ACCENT));
        c.addView(chips);
        if (!q.isNull("bad")) {
            TextView w = Ui.text(this, q.optString("bad"), 13, Ui.ERROR, 550);
            w.setPadding(0, Ui.dp(this, 10), 0, 0);
            c.addView(w);
        }

        String id = q.optString("id");
        LinearLayout row = new LinearLayout(this);
        row.setPadding(0, Ui.dp(this, 14), 0, 0);
        TextView deny = Ui.button(this, q.optString("deny"), false, null, v -> decide(id, q.optString("denyLabel"), false));
        LinearLayout.LayoutParams l1 = Ui.lp(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1);
        l1.rightMargin = Ui.dp(this, 10);
        row.addView(deny, l1);
        if (q.optBoolean("approvable")) {
            TextView ok = Ui.button(this, q.optString("approve"), true, getDrawable(R.drawable.ic_fingerprint), v -> decide(id, null, true));
            row.addView(ok, Ui.lp(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1.5f));
        }
        c.addView(row);
        return c;
    }

    private void decide(String id, String label, boolean approve) {
        if (busy) return;
        busy = true;
        Runnable done = () -> {
            busy = false;
            ui.post(this::load);
        };
        say("");
        if (approve) Approve.approve(this, id, this::say, done);
        else Approve.deny(this, id, this::say, done);
    }

    /** The notification's Deny action: a signed deny without opening the app (no fingerprint). */
    public static class Deny extends BroadcastReceiver {
        @Override
        public void onReceive(Context c, Intent i) {
            String id = i.getStringExtra("id");
            if (id == null) return;
            PendingResult pr = goAsync();
            Context app = c.getApplicationContext();
            new Thread(() -> {
                try {
                    JSONObject d = Engine.run(app, "denyStart", Engine.o("id", id));
                    if (d.has("token")) Approve.denyNow(app, d.optString("token"), s -> {}, () -> {});
                } finally {
                    pr.finish();
                }
            }, "perch-deny").start();
        }
    }
}

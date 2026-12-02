package org.agentperch.app;

import android.app.Activity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.PowerManager;
import android.provider.Settings;
import android.text.InputType;
import android.view.ViewGroup;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

import org.json.JSONObject;

/** Server address, link state, update check, and shortcuts to the system settings that matter.
 * The engine stores the server and writes the state text. */
public class SettingsActivity extends Activity {
    private TextView state;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final Runnable tick = new Runnable() {
        @Override
        public void run() {
            refresh();
            ui.postDelayed(this, 1000);
        }
    };

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        int pad = (int) (16 * getResources().getDisplayMetrics().density);
        LinearLayout col = new LinearLayout(this);
        col.setOrientation(LinearLayout.VERTICAL);
        col.setPadding(pad, pad, pad, pad);

        col.addView(label("perch server (HTTPS, tailnet)"));
        EditText server = new EditText(this);
        server.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        server.setSingleLine();
        server.setText(Engine.run(this, "server").optString("server"));
        col.addView(server);
        col.addView(button("Save and connect", () -> {
            JSONObject r = Engine.run(this, "setServer", Engine.o("url", server.getText().toString()));
            if (r.has("error")) {
                server.setError(r.optString("error"));
                return;
            }
            stopService(new Intent(this, PushService.class));
            PushService.start(this);
            startActivity(new Intent(this, MainActivity.class).addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP));
        }));

        state = new TextView(this);
        state.setPadding(0, pad, 0, pad);
        col.addView(state);

        col.addView(button("Approvals", () -> startActivity(new Intent(this, ApprovalsActivity.class))));
        col.addView(button("Reconnect now", () -> startForegroundService(new Intent(this, PushService.class).putExtra("reconnect", true))));
        col.addView(button("Check for updates", () -> Engine.run(this, "updateCheck", Engine.o("now", true, "evenInFront", true))));
        col.addView(button("Notification settings", () -> startActivity(new Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, getPackageName()))));
        col.addView(button("Battery: allow background", () -> {
            PowerManager pm = getSystemService(PowerManager.class);
            Intent i = pm.isIgnoringBatteryOptimizations(getPackageName())
                    ? new Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)
                    : new Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:" + getPackageName()));
            startActivity(i);
        }));
        ScrollView sv = new ScrollView(this);
        sv.addView(col, new ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        setContentView(sv);
        Insets.pad(sv);
    }

    private void refresh() {
        boolean exempt = getSystemService(PowerManager.class).isIgnoringBatteryOptimizations(getPackageName());
        state.setText(Engine.run(this, "settingsState", Engine.o("batteryExempt", exempt)).optString("text"));
    }

    @Override
    protected void onResume() {
        super.onResume();
        ui.post(tick);
    }

    @Override
    protected void onPause() {
        ui.removeCallbacks(tick);
        super.onPause();
    }

    private TextView label(String t) {
        TextView v = new TextView(this);
        v.setText(t);
        return v;
    }

    private Button button(String t, Runnable r) {
        Button b = new Button(this);
        b.setText(t);
        b.setAllCaps(false);
        b.setOnClickListener(v -> r.run());
        return b;
    }
}

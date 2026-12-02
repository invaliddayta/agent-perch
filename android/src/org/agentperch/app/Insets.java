package org.agentperch.app;

import android.view.View;
import android.view.WindowInsets;
import android.webkit.WebView;

/**
 * Android 15+ draws every app edge to edge. The native screens pad their root view with the
 * insets. The dashboard stays edge to edge and gets the inset sizes in CSS px from the engine
 * ({t, b, l, r, kb}), through perchApp.insets() at load and window.perchInsets(...) on every
 * change; the page lays itself out, so layout fixes ship with perch, not with the app.
 */
final class Insets {
    private Insets() {}

    static void pad(View root) {
        root.setOnApplyWindowInsetsListener((v, in) -> {
            android.graphics.Insets i = in.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout() | WindowInsets.Type.ime());
            v.setPadding(i.left, i.top, i.right, i.bottom);
            return WindowInsets.CONSUMED;
        });
        root.requestApplyInsets();
    }

    static void forward(View root, WebView web) {
        root.setOnApplyWindowInsetsListener((v, in) -> {
            android.graphics.Insets s = in.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
            int kb = in.isVisible(WindowInsets.Type.ime()) ? in.getInsets(WindowInsets.Type.ime()).bottom : 0;
            String js = Engine.run(v.getContext(), "insets", Engine.o("t", s.top, "b", s.bottom, "l", s.left, "r", s.right, "kb", kb,
                    "density", (double) v.getResources().getDisplayMetrics().density)).optString("js");
            web.evaluateJavascript(js, null);
            return WindowInsets.CONSUMED; // the WebView itself must not apply them a second time
        });
        root.requestApplyInsets();
    }

    static void push(WebView web) {
        web.evaluateJavascript(Engine.run(web.getContext(), "insetsJs").optString("js"), null);
    }
}

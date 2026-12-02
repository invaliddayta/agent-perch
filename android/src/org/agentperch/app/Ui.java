package org.agentperch.app;

import android.content.Context;
import android.content.res.ColorStateList;
import android.graphics.Typeface;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.RippleDrawable;
import android.view.Gravity;
import android.view.View;
import android.widget.LinearLayout;
import android.widget.TextView;

/** The dashboard's look for the native screens: its colours (web-static/style.css), Inter and its
 * mono font, cards and buttons. */
final class Ui {
    private Ui() {}

    static final int BG = 0xFF0B0D10, BG2 = 0xFF0F1216, SURFACE = 0xFF14181D, SURFACE2 = 0xFF1A1F26, RAISE = 0xFF222831;
    static final int LINE = 0xFF21262E, LINE2 = 0xFF2D343E;
    static final int TEXT = 0xFFE8EBEF, TEXT2 = 0xFFC5CBD3, DIM = 0xFF8E97A3, FAINT = 0xFF5F6875;
    static final int ACCENT = 0xFFF5C451, ON_ACCENT = 0xFF1D1600, WORKING = 0xFF4CC38A, ERROR = 0xFFF2706B, NEEDS = 0xFFF59A4A;

    private static Typeface sans, mono;

    static Typeface sans(Context c) {
        if (sans == null) sans = c.getResources().getFont(R.font.inter);
        return sans;
    }

    static Typeface mono(Context c) {
        if (mono == null) mono = c.getResources().getFont(R.font.mono);
        return mono;
    }

    static int dp(Context c, float x) {
        return Math.round(x * c.getResources().getDisplayMetrics().density);
    }

    /** Text in Inter at a weight (variable font axis). */
    static TextView text(Context c, CharSequence s, float sp, int color, int weight) {
        TextView t = new TextView(c);
        t.setText(s);
        t.setTextSize(sp);
        t.setTextColor(color);
        t.setTypeface(sans(c));
        t.setFontVariationSettings("'wght' " + weight);
        t.setIncludeFontPadding(false);
        t.setLineSpacing(0, 1.3f);
        return t;
    }

    static TextView mono(Context c, CharSequence s, float sp, int color) {
        TextView t = new TextView(c);
        t.setText(s);
        t.setTextSize(sp);
        t.setTextColor(color);
        t.setTypeface(mono(c));
        t.setIncludeFontPadding(false);
        return t;
    }

    static GradientDrawable box(Context c, int fill, int stroke, float radius) {
        GradientDrawable g = new GradientDrawable();
        g.setColor(fill);
        g.setCornerRadius(dp(c, radius));
        if (stroke != 0) g.setStroke(dp(c, 1), stroke);
        return g;
    }

    static LinearLayout card(Context c) {
        LinearLayout l = new LinearLayout(c);
        l.setOrientation(LinearLayout.VERTICAL);
        l.setBackground(box(c, SURFACE, LINE, 14));
        int p = dp(c, 16);
        l.setPadding(p, p, p, p);
        return l;
    }

    /** A dashboard button: primary = accent fill, else surface with a line. */
    static TextView button(Context c, String label, boolean primary, Drawable icon, View.OnClickListener on) {
        TextView b = text(c, label, 15, primary ? ON_ACCENT : TEXT, primary ? 650 : 550);
        b.setGravity(Gravity.CENTER);
        b.setMinHeight(dp(c, 50));
        b.setPadding(dp(c, 14), 0, dp(c, 14), 0);
        GradientDrawable bg = box(c, primary ? ACCENT : SURFACE2, primary ? ACCENT : LINE2, 12);
        b.setBackground(new RippleDrawable(ColorStateList.valueOf(primary ? 0x33000000 : 0x22FFFFFF), bg, null));
        if (icon != null) {
            icon = icon.mutate();
            icon.setTint(primary ? ON_ACCENT : TEXT);
            int s = dp(c, 20);
            icon.setBounds(0, 0, s, s);
            b.setCompoundDrawables(icon, null, null, null);
            b.setCompoundDrawablePadding(dp(c, 8));
        }
        b.setClickable(true);
        b.setFocusable(true);
        b.setOnClickListener(on);
        return b;
    }

    /** A small rounded label (attribute, TEST). */
    static TextView chip(Context c, String s, int color) {
        TextView t = text(c, s, 11.5f, color, 600);
        t.setBackground(box(c, (color & 0x00FFFFFF) | 0x22000000, 0, 6));
        t.setPadding(dp(c, 7), dp(c, 3), dp(c, 7), dp(c, 3));
        return t;
    }

    static LinearLayout.LayoutParams lp(int w, int h, float weight) {
        return new LinearLayout.LayoutParams(w, h, weight);
    }
}

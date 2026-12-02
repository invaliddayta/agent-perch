package org.agentperch.app;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.Context;
import android.hardware.biometrics.BiometricManager;
import android.hardware.biometrics.BiometricPrompt;
import android.os.CancellationSignal;
import android.util.Base64;

import org.json.JSONObject;

import java.util.Arrays;

import javax.crypto.Cipher;

/**
 * One approval, from any screen. The engine loads and checks everything (request bytes, the
 * daemon's signature against the pinned trust document, the blob) and says what the system's
 * fingerprint prompt shows; this class only does what needs the Keystore and the system UI:
 * the BiometricPrompt with the vault key's cipher, the one RSA-OAEP unwrap inside its success
 * callback (the key bytes go straight to the engine, then are wiped), and the answer signature.
 * Deny asks once more, then sends a signed deny (no fingerprint).
 */
final class Approve {
    private Approve() {}

    interface Say {
        void say(String s);
    }

    /** Approve request id (from a page, the list or a notification): check, prompt, send. */
    static void approve(Activity a, String id, Say say, Runnable done) {
        new Thread(() -> {
            JSONObject r = Engine.run(a, "approveStart", Engine.o("id", String.valueOf(id)));
            JSONObject p = r.optJSONObject("prompt");
            if (p == null) {
                if (!r.optBoolean("busy")) say.say(r.optString("say"));
                if (done != null) done.run();
                return;
            }
            a.runOnUiThread(() -> prompt(a, p, say, done));
        }, "perch-approve").start();
    }

    /** The system's fingerprint prompt for one decrypt of the checked blob (main thread). */
    private static void prompt(Activity a, JSONObject p, Say say, Runnable done) {
        String token = p.optString("token");
        Runnable end = () -> {
            Engine.run(a, "approveEnd", Engine.o("token", token));
            if (done != null) done.run();
        };
        Cipher cipher;
        try {
            cipher = Vault.vaultCipher(p.optString("mgf"));
        } catch (android.security.keystore.KeyPermanentlyInvalidatedException e) {
            say.say(Engine.run(a, "keyError", Engine.o("invalidated", true)).optString("say"));
            end.run();
            return;
        } catch (Exception e) {
            say.say(Engine.run(a, "keyError", Engine.o("error", String.valueOf(e))).optString("say"));
            end.run();
            return;
        }
        byte[] wk = Base64.decode(p.optString("wk"), Base64.DEFAULT);
        BiometricPrompt bp = new BiometricPrompt.Builder(a)
                .setTitle(p.optString("title"))
                .setSubtitle(p.optString("subtitle"))
                .setDescription(p.optString("description"))
                .setAllowedAuthenticators(BiometricManager.Authenticators.BIOMETRIC_STRONG)
                .setNegativeButton(p.optString("cancel", "Cancel"), a.getMainExecutor(), (d, w) -> end.run())
                .build();
        bp.authenticate(new BiometricPrompt.CryptoObject(cipher), new CancellationSignal(), a.getMainExecutor(),
                new BiometricPrompt.AuthenticationCallback() {
                    @Override
                    public void onAuthenticationSucceeded(BiometricPrompt.AuthenticationResult res) {
                        Cipher unlocked = res.getCryptoObject().getCipher();
                        new Thread(() -> {
                            byte[] k = null;
                            JSONObject s;
                            try {
                                k = unlocked.doFinal(wk);
                                s = new JSONObject(Engine.unlocked(token, k));
                            } catch (Exception e) {
                                s = Engine.run(a, "approveFailed", Engine.o("token", token, "error", String.valueOf(e.getMessage())));
                            } finally {
                                if (k != null) Arrays.fill(k, (byte) 0);
                            }
                            if (s.has("sign")) {
                                send(a, token, s.optString("sign"), say, done);
                            } else {
                                say.say(s.optString("say"));
                                if (done != null) done.run();
                            }
                        }, "perch-answer").start();
                    }

                    @Override
                    public void onAuthenticationError(int code, CharSequence m) {
                        if (code != BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED && code != BiometricPrompt.BIOMETRIC_ERROR_CANCELED)
                            say.say(String.valueOf(m));
                        end.run();
                    }
                });
    }

    /** Deny from a screen: asks once more (a stray tap must not deny), then a signed deny. */
    static void deny(Activity a, String id, Say say, Runnable done) {
        new Thread(() -> {
            JSONObject d = Engine.run(a, "denyStart", Engine.o("id", String.valueOf(id)));
            String token = d.optString("token");
            if (token.isEmpty()) {
                say.say(d.optString("say"));
                if (done != null) done.run();
                return;
            }
            Runnable back = () -> {
                Engine.run(a, "approveEnd", Engine.o("token", token));
                if (done != null) done.run();
            };
            a.runOnUiThread(() -> new AlertDialog.Builder(a)
                    .setTitle(d.optString("title"))
                    .setMessage(d.optString("label"))
                    .setPositiveButton(d.optString("confirm"), (x, w) -> new Thread(() -> denyNow(a, token, say, done), "perch-deny").start())
                    .setNegativeButton(d.optString("back"), (x, w) -> back.run())
                    .setOnCancelListener(x -> back.run())
                    .show());
        }, "perch-deny").start();
    }

    /** The deny for a loaded request (off the main thread). */
    static void denyNow(Context c, String token, Say say, Runnable done) {
        JSONObject s = Engine.run(c, "denySign", Engine.o("token", token));
        if (!s.has("sign")) {
            say.say(s.optString("say"));
            if (done != null) done.run();
            return;
        }
        send(c, token, s.optString("sign"), say, done);
    }

    /** Signs the engine's answer bytes with the answer key; the engine records and posts it. */
    private static void send(Context c, String token, String bytes, Say say, Runnable done) {
        JSONObject r;
        try {
            String sig = Vault.sign(Base64.decode(bytes, Base64.DEFAULT));
            r = Engine.run(c, "answerSigned", Engine.o("token", token, "sig", sig));
        } catch (Exception e) {
            r = Engine.run(c, "answerFailed", Engine.o("token", token, "error", String.valueOf(e.getMessage())));
        }
        say.say(r.optString("say"));
        if (done != null) done.run();
    }
}

package org.agentperch.app;

import android.os.Build;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.security.keystore.StrongBoxUnavailableException;
import android.util.Base64;

import org.json.JSONArray;
import org.json.JSONObject;

import java.security.KeyPairGenerator;
import java.security.KeyStore;
import java.security.PrivateKey;
import java.security.Signature;
import java.security.cert.Certificate;
import java.security.spec.ECGenParameterSpec;
import java.security.spec.MGF1ParameterSpec;

import javax.crypto.Cipher;
import javax.crypto.spec.OAEPParameterSpec;
import javax.crypto.spec.PSource;

/**
 * The phone's two hardware keys in the AndroidKeyStore (see docs/APPROVALS.md). They never leave the
 * TEE/StrongBox: the Rust engine only gets public keys, the RSA-OAEP unwrap of one blob key
 * (inside the authenticated BiometricPrompt callback) and signatures over bytes it built.
 *
 * vault:  RSA-2048 OAEP decrypt, StrongBox, a fresh strong-biometric authentication for every
 *         single use (timeout 0), invalidated when a fingerprint is added, only while unlocked.
 * answer: EC P-256 signing key for answers (no user auth: a forged answer can deny or deliver a
 *         wrong value, never reveal one).
 */
final class Vault {
    private Vault() {}

    static final String VAULT = "vault", ANSWER = "answer";
    private static final String KS = "AndroidKeyStore";

    static KeyStore ks() throws Exception {
        KeyStore k = KeyStore.getInstance(KS);
        k.load(null);
        return k;
    }

    static boolean ready() {
        try {
            KeyStore k = ks();
            return k.containsAlias(VAULT) && k.containsAlias(ANSWER);
        } catch (Exception e) {
            return false;
        }
    }

    /** Creates both keys with the engine's attestation challenge; true = StrongBox, false = TEE. */
    static boolean create(byte[] challenge) throws Exception {
        try {
            gen(challenge, true);
            return true;
        } catch (StrongBoxUnavailableException e) {
            gen(challenge, false);
            return false;
        }
    }

    private static void gen(byte[] challenge, boolean strongbox) throws Exception {
        KeyStore k = ks();
        k.deleteEntry(VAULT);
        k.deleteEntry(ANSWER);
        // The vault key lists no MGF1 digest: the Keystore default (SHA-1) is what senders use.
        KeyGenParameterSpec.Builder v = new KeyGenParameterSpec.Builder(VAULT, KeyProperties.PURPOSE_DECRYPT)
                .setKeySize(2048)
                .setDigests(KeyProperties.DIGEST_SHA256)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_RSA_OAEP)
                .setUserAuthenticationRequired(true)
                .setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG)
                .setInvalidatedByBiometricEnrollment(true)
                .setUnlockedDeviceRequired(true)
                .setIsStrongBoxBacked(strongbox)
                .setAttestationChallenge(challenge);
        KeyPairGenerator g = KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_RSA, KS);
        g.initialize(v.build());
        g.generateKeyPair();
        KeyPairGenerator e = KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, KS);
        e.initialize(new KeyGenParameterSpec.Builder(ANSWER, KeyProperties.PURPOSE_SIGN)
                .setAlgorithmParameterSpec(new ECGenParameterSpec("secp256r1"))
                .setDigests(KeyProperties.DIGEST_SHA256)
                .setIsStrongBoxBacked(strongbox)
                .setAttestationChallenge(challenge)
                .build());
        e.generateKeyPair();
    }

    /** {vault, answer}: the public keys (SPKI, base64), or null before they exist. */
    static JSONObject publicKeys() {
        try {
            KeyStore k = ks();
            if (!k.containsAlias(VAULT) || !k.containsAlias(ANSWER)) return null;
            return Engine.o("vault", b64(k.getCertificate(VAULT).getPublicKey().getEncoded()),
                    "answer", b64(k.getCertificate(ANSWER).getPublicKey().getEncoded()));
        } catch (Exception e) {
            return null;
        }
    }

    /** Public keys + attestation chains + device, for the engine to hand to perch. */
    static JSONObject publicInfo() throws Exception {
        KeyStore k = ks();
        JSONObject o = publicKeys();
        if (o == null) throw new IllegalStateException("no phone keys");
        o.put("vaultChain", chain(k.getCertificateChain(VAULT)));
        o.put("answerChain", chain(k.getCertificateChain(ANSWER)));
        o.put("device", Build.MANUFACTURER + " " + Build.MODEL + " / Android " + Build.VERSION.RELEASE);
        return o;
    }

    private static JSONArray chain(Certificate[] certs) throws Exception {
        JSONArray a = new JSONArray();
        if (certs != null) for (Certificate x : certs) a.put(b64(x.getEncoded()));
        return a;
    }

    /** The cipher a BiometricPrompt unlocks for exactly one decrypt. Sealed data always uses
     * OAEP-SHA256 with MGF1-SHA1; keys made by app 0.16 only accept a SHA-256 MGF1 spec (and still
     * open MGF1-SHA1 data): the engine says which ("sha1" | "sha256"). */
    static Cipher vaultCipher(String mgf) throws Exception {
        PrivateKey key = (PrivateKey) ks().getKey(VAULT, null);
        MGF1ParameterSpec spec = "sha1".equals(mgf) ? MGF1ParameterSpec.SHA1 : MGF1ParameterSpec.SHA256;
        Cipher c = Cipher.getInstance("RSA/ECB/OAEPPadding");
        c.init(Cipher.DECRYPT_MODE, key, new OAEPParameterSpec("SHA-256", "MGF1", spec, PSource.PSpecified.DEFAULT));
        return c;
    }

    /** SHA256withECDSA (DER) with the answer key over the bytes the engine built; base64. */
    static String sign(byte[] a) throws Exception {
        Signature s = Signature.getInstance("SHA256withECDSA");
        s.initSign((PrivateKey) ks().getKey(ANSWER, null));
        s.update(a);
        return b64(s.sign());
    }

    static String b64(byte[] x) {
        return Base64.encodeToString(x, Base64.NO_WRAP);
    }
}

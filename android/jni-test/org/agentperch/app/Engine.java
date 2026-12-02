package org.agentperch.app;

import java.net.ServerSocket;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;

/**
 * Host-JVM check of the JNI surface (android/test-jni.sh): the same native signatures as the
 * app's Engine.java, loaded from the host build of libperch_android.so. Checks init (with a
 * legacy SharedPreferences hand-over), call, unlocked (key wiped), and Host callbacks from a
 * native engine thread (the push loop) and from the calling Java thread.
 */
final class Engine {
    interface Host {
        String host(String op, String json);
    }

    private static native String init(String config, Host host);

    private static native String call(String op, String json);

    static native String unlocked(String token, byte[] key);

    static volatile boolean explode;
    static final List<String> seen = new CopyOnWriteArrayList<>();

    static void check(boolean ok, String what) {
        if (!ok) throw new AssertionError(what);
        System.out.println("ok   " + what);
    }

    public static void main(String[] args) throws Exception {
        System.load(args[0]);
        Path dir = Files.createTempDirectory("perch-jni");
        int port;
        try (ServerSocket s = new ServerSocket(0)) {
            port = s.getLocalPort(); // closed again: nothing listens there
        }
        String cfg = "{\"filesDir\":\"" + dir + "\",\"cacheDir\":\"" + dir + "\",\"defaultServer\":\"\",\"versionCode\":101,"
                + "\"versionName\":\"0.101 (test)\",\"device\":\"JVM, Android 0\","
                + "\"legacy\":{\"server\":\"https://127.0.0.1:" + port + "\",\"laptopKey\":\"PIN\",\"lastEventId\":5}}";
        Host h = (op, json) -> {
            if (explode) throw new IllegalStateException("host broke");
            seen.add(op + " " + json + " @" + Thread.currentThread().getName());
            return "timeShort".equals(op) ? "{\"text\":\"10:42\"}" : "{}";
        };
        String r = init(cfg, h);
        check(r.contains("\"ok\":true") && r.contains("127.0.0.1:" + port + "/"), "init imports the legacy server: " + r);
        check(Files.exists(dir.resolve("perch-prefs.json")), "prefs file written");
        check(call("pushWanted", "{}").equals("{\"wanted\":true}"), "call pushWanted");
        check(call("nope", "{}").contains("unknown op nope"), "unknown op");
        check(call("setServer", "{\"url\":\"http://x\"}").contains("must start with https://"), "setServer validation");
        byte[] k = new byte[32];
        java.util.Arrays.fill(k, (byte) 7);
        String u = unlocked("no-such-token", k);
        check(u.contains("no longer pending"), "unlocked without a session: " + u);
        // Host callbacks from the engine's own thread: the push loop reports its offline line.
        call("pushStart", "{}");
        long end = System.currentTimeMillis() + 10_000;
        while (System.currentTimeMillis() < end && seen.stream().noneMatch(s -> s.startsWith("status ") && s.contains("offline: "))) Thread.sleep(50);
        call("pushStop", "{}");
        check(seen.stream().anyMatch(s -> s.startsWith("status ") && s.contains("offline: ConnectException")), "host status from the push thread: " + seen);
        check(call("link", "{}").contains("retry in"), "link line: " + call("link", "{}"));
        // A Host that throws must not leave a pending exception or kill the engine.
        explode = true;
        call("pushStart", "{}");
        Thread.sleep(1500);
        call("pushStop", "{}");
        explode = false;
        check(call("pushWanted", "{}").equals("{\"wanted\":true}"), "engine alive after a throwing host");
        System.out.println("all JNI checks passed");
    }
}

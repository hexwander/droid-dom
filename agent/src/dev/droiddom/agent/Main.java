package dev.droiddom.agent;

import android.graphics.Rect;
import android.os.Build;
import android.os.Process;
import android.os.SystemClock;
import android.util.Base64;
import android.view.accessibility.AccessibilityNodeInfo;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.List;
import java.util.Locale;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Semaphore;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Resident multi-display, Flutter & WebView-aware Android UI automation server.
 * Binds to 127.0.0.1 loopback TCP so `adbd` (u:r:adbd:s0) can forward cleanly across
 * strict SELinux Enforcing boundaries even when the daemon runs under KernelSU 4.x / APatch (u:r:su:s0).
 */
public final class Main {
    public static final String AGENT_VERSION = "0.4.0";
    private static final int DEFAULT_PORT = 27918;
    private static final long DEFAULT_IDLE_TIMEOUT_SEC = 1800L;

    private static final int MAX_AUTH_CLIENTS = 32;
    private static final int CMD_IDLE_SO_TIMEOUT_MS = 120_000;
    private static final int MAX_CMD_LINE_BYTES = 4 * 1024 * 1024;

    // Separate input-injection lock so long gestures never starve `ping`, `info`, `abort_input`, or `snapshot`
    private static final Object INPUT_LOCK = new Object();
    private static final Semaphore CMD_PRE_AUTH_SLOTS = new Semaphore(ScreenStreamer.MAX_PENDING_PRE_AUTH);
    private static final Semaphore CMD_AUTH_SLOTS = new Semaphore(MAX_AUTH_CLIENTS);
    private static final Set<Socket> ACTIVE_CLIENT_SOCKETS =
            Collections.newSetFromMap(new ConcurrentHashMap<Socket, Boolean>());
    private static final AtomicBoolean SHUTTING_DOWN = new AtomicBoolean(false);
    private static volatile long sLastActivityMs = SystemClock.elapsedRealtime();

    static void touchActivity() {
        sLastActivityMs = SystemClock.elapsedRealtime();
    }

    public static void main(String[] args) {
        boolean oneshot = false;
        boolean nonTool = false;
        boolean clipGet = false;
        boolean clipGetB64 = false;
        boolean clipGetJson = false;
        boolean skipAppops = false;
        String clipSetB64 = null;
        int displayId = -1;
        int port = DEFAULT_PORT;

        for (int i = 0; i < args.length; i++) {
            String a = args[i];
            if ("--clip-get".equals(a)) {
                clipGet = true;
            } else if ("--clip-get-b64".equals(a)) {
                clipGetB64 = true;
            } else if ("--clip-get-json".equals(a)) {
                clipGetJson = true;
            } else if ("--skip-appops".equals(a)) {
                skipAppops = true;
            } else if ("--clip-set".equals(a) && i + 1 < args.length) {
                clipSetB64 = args[++i];
            } else if ("--oneshot".equals(a)) {
                oneshot = true;
            } else if ("--non-tool".equals(a)) {
                nonTool = true;
            } else if ("--display".equals(a) && i + 1 < args.length) {
                displayId = Integer.parseInt(args[++i]);
            } else if ("--port".equals(a) && i + 1 < args.length) {
                port = Integer.parseInt(args[++i]);
            }
        }

        if (clipGet) {
            CompatBridge.ClipboardReadResult res = CompatBridge.getClipboardText();
            if (!res.ok) {
                System.err.println(res.err);
                System.err.flush();
                System.exit(1);
                return;
            }
            System.out.print(res.text);
            System.out.flush();
            return;
        }
        if (clipGetB64) {
            CompatBridge.ClipboardReadResult res = skipAppops
                    ? CompatBridge.getClipboardTextDirectAsShell(true)
                    : CompatBridge.getClipboardText();
            if (!res.ok) {
                System.err.println(res.err);
                System.err.flush();
                System.exit(1);
                return;
            }
            String b64 = Base64.encodeToString(res.text.getBytes(StandardCharsets.UTF_8), Base64.NO_WRAP);
            System.out.print(b64);
            System.out.flush();
            return;
        }
        if (clipGetJson) {
            CompatBridge.ClipboardReadResult res = skipAppops
                    ? CompatBridge.getClipboardTextDirectAsShell(true)
                    : CompatBridge.getClipboardDetailed();
            if (!res.ok) {
                String errJson = new JsonWriter(160)
                        .beginObj()
                        .kv("ok", false)
                        .kvAlways("err", res.err)
                        .endObj()
                        .toString();
                System.out.print(errJson);
                System.out.flush();
                System.err.println(res.err);
                System.err.flush();
                System.exit(1);
                return;
            }
            String json = new JsonWriter(res.text.length() + 128)
                    .beginObj()
                    .kv("ok", true)
                    .kvAlways("text", res.text)
                    .kv("timestamp", res.timestamp)
                    .kv("hasNonText", res.hasNonText)
                    .kvAlways("label", res.label)
                    .endObj()
                    .toString();
            System.out.print(json);
            System.out.flush();
            return;
        }
        if (clipSetB64 != null) {
            byte[] decoded = Base64.decode(clipSetB64, Base64.DEFAULT);
            boolean ok = CompatBridge.setClipboardText(new String(decoded, StandardCharsets.UTF_8));
            System.out.print(ok ? "OK" : "ERR");
            System.out.flush();
            return;
        }

        final String envTok = System.getenv("DROIDDOM_TOKEN");
        final String authToken = (envTok != null && !envTok.isEmpty()) ? envTok : null;
        final long idleTimeoutSec = parseIdleTimeoutSec();

        CompatBridge bridge = null;
        ScreenStreamer streamer = null;
        ServerSocket server = null;
        try {
            touchActivity();
            bridge = new CompatBridge(nonTool);
            final CompatBridge shutdownBridge = bridge;
            Runtime.getRuntime().addShutdownHook(new Thread(new Runnable() {
                @Override
                public void run() {
                    try {
                        shutdownBridge.restoreAllPoweredOffDisplays();
                    } catch (Throwable ignored) {}
                    try {
                        shutdownBridge.restoreRotationIfFrozenByDroidDom();
                    } catch (Throwable ignored) {}
                }
            }, "DroidDomPowerRestoreHook"));
            TreeCollector collector = new TreeCollector(bridge);

            if (oneshot) {
                System.out.println(collector.captureSnapshotJson(displayId, false));
                return;
            }

            streamer = new ScreenStreamer(bridge, port + 1);
            streamer.startBackgroundAcceptLoop();

            server = new ServerSocket(port, 32, InetAddress.getByName("127.0.0.1"));
            server.setReuseAddress(true);

            final CompatBridge fBridge = bridge;
            final ScreenStreamer fStreamer = streamer;
            final ServerSocket fServer = server;
            final TreeCollector fCollector = collector;

            startIdleWatchdog(idleTimeoutSec, fBridge, fStreamer, fServer);

            System.out.println("DROIDDOM_READY port=" + port
                    + " version=" + AGENT_VERSION
                    + " auth=" + (authToken != null)
                    + " " + CompatBridge.getCapabilitySummary());
            System.out.flush();

            while (!SHUTTING_DOWN.get() && !server.isClosed()) {
                final Socket client;
                try {
                    client = server.accept();
                } catch (Throwable acceptErr) {
                    if (SHUTTING_DOWN.get() || server.isClosed()) {
                        break;
                    }
                    continue;
                }
                if (!CMD_PRE_AUTH_SLOTS.tryAcquire()) {
                    ScreenStreamer.closeQuietly(client);
                    continue;
                }
                boolean started = false;
                try {
                    client.setTcpNoDelay(true);
                    Thread worker = new Thread(new Runnable() {
                        @Override
                        public void run() {
                            handleClient(client, fBridge, fCollector, fStreamer, fServer, authToken);
                        }
                    }, "DroidDomCmdWorker");
                    worker.setDaemon(true);
                    worker.start();
                    started = true;
                } catch (Throwable ignored) {
                } finally {
                    if (!started) {
                        CMD_PRE_AUTH_SLOTS.release();
                        ScreenStreamer.closeQuietly(client);
                    }
                }
            }
        } catch (Throwable t) {
            if (!SHUTTING_DOWN.get()) {
                t.printStackTrace(System.err);
                System.exit(1);
            }
        } finally {
            if (streamer != null) {
                streamer.shutdown();
            }
            if (server != null) {
                try {
                    server.close();
                } catch (Throwable ignored) {}
            }
            closeAllActiveClients();
            if (bridge != null) {
                bridge.close();
            }
        }
    }

    private static long parseIdleTimeoutSec() {
        String raw = System.getenv("DROIDDOM_IDLE_TIMEOUT_SEC");
        if (raw == null || raw.trim().isEmpty()) {
            return DEFAULT_IDLE_TIMEOUT_SEC;
        }
        try {
            return Long.parseLong(raw.trim());
        } catch (NumberFormatException ignored) {
            return DEFAULT_IDLE_TIMEOUT_SEC;
        }
    }

    private static void startIdleWatchdog(
            final long timeoutSec,
            final CompatBridge bridge,
            final ScreenStreamer streamer,
            final ServerSocket server
    ) {
        final long timeoutMs = timeoutSec > 0L ? (timeoutSec * 1000L) : 0L;
        final long baseIntervalMs = timeoutMs > 0L ? (timeoutMs / 4L) : 5000L;
        final long checkIntervalMs = Math.max(1000L, Math.min(5000L, baseIntervalMs));
        Thread watchdog = new Thread(new Runnable() {
            @Override
            public void run() {
                while (!SHUTTING_DOWN.get()) {
                    try {
                        Thread.sleep(checkIntervalMs);
                    } catch (InterruptedException e) {
                        return;
                    }
                    if (streamer.hasActiveSession()) {
                        touchActivity();
                        bridge.renewDisplayPowerLease();
                        continue;
                    }
                    // P1-1 safety lease: expires independently of ordinary command traffic
                    if (bridge.isDisplayPowerLeaseExpired()) {
                        bridge.restoreAllPoweredOffDisplays();
                    }
                    if (timeoutMs > 0L) {
                        long idleMs = SystemClock.elapsedRealtime() - sLastActivityMs;
                        if (idleMs >= timeoutMs) {
                            initiateCleanShutdown(bridge, streamer, server);
                            return;
                        }
                    }
                }
            }
        }, "DroidDomIdleWatchdog");
        watchdog.setDaemon(true);
        watchdog.start();
    }

    private static void closeAllActiveClients() {
        for (Socket s : ACTIVE_CLIENT_SOCKETS) {
            ScreenStreamer.closeQuietly(s);
        }
        ACTIVE_CLIENT_SOCKETS.clear();
    }

    private static void initiateCleanShutdown(
            CompatBridge bridge,
            ScreenStreamer streamer,
            ServerSocket server
    ) {
        if (!SHUTTING_DOWN.compareAndSet(false, true)) {
            return;
        }
        try {
            if (bridge != null) bridge.restoreAllPoweredOffDisplays();
        } catch (Throwable ignored) {}
        try {
            if (bridge != null) bridge.restoreRotationIfFrozenByDroidDom();
        } catch (Throwable ignored) {}
        try {
            if (streamer != null) streamer.shutdown();
        } catch (Throwable ignored) {}
        try {
            if (server != null) server.close();
        } catch (Throwable ignored) {}
        closeAllActiveClients();
        try {
            if (bridge != null) bridge.close();
        } catch (Throwable ignored) {}
        System.exit(0);
    }

    private static final class LineTooLongException extends IOException {
        LineTooLongException(int maxBytes) {
            super("Command line exceeds " + maxBytes + " bytes");
        }
    }

    private static final class BoundedLineReader {
        private final InputStream in;
        private final int maxBytes;
        private final byte[] buf = new byte[8192];
        private int pos = 0;
        private int lim = 0;

        BoundedLineReader(InputStream in, int maxBytes) {
            this.in = in;
            this.maxBytes = maxBytes;
        }

        String readLine() throws IOException {
            ByteArrayOutputStream out = null;
            int totalBytes = 0;
            while (true) {
                if (pos >= lim) {
                    lim = in.read(buf);
                    pos = 0;
                    if (lim < 0) {
                        if (out == null || out.size() == 0) {
                            return null;
                        }
                        return stripTrailingCrBytes(out.toByteArray());
                    }
                }
                int start = pos;
                int nlIdx = -1;
                for (int i = pos; i < lim; i++) {
                    if (buf[i] == '\n') {
                        nlIdx = i;
                        break;
                    }
                }
                if (nlIdx >= 0) {
                    int segLen = nlIdx - start;
                    int wireAdded = segLen + 1;
                    if (totalBytes + wireAdded > maxBytes) {
                        throw new LineTooLongException(maxBytes);
                    }
                    pos = nlIdx + 1;
                    if (out == null) {
                        int endLen = segLen;
                        if (endLen > 0 && buf[start + endLen - 1] == '\r') {
                            endLen--;
                        }
                        return new String(buf, start, endLen, StandardCharsets.UTF_8);
                    }
                    if (segLen > 0) {
                        out.write(buf, start, segLen);
                    }
                    return stripTrailingCrBytes(out.toByteArray());
                } else {
                    int segLen = lim - start;
                    if (totalBytes + segLen > maxBytes) {
                        throw new LineTooLongException(maxBytes);
                    }
                    totalBytes += segLen;
                    if (out == null) {
                        out = new ByteArrayOutputStream(Math.max(256, segLen));
                    }
                    out.write(buf, start, segLen);
                    pos = lim;
                }
            }
        }

        private static String stripTrailingCrBytes(byte[] bytes) {
            int len = bytes.length;
            while (len > 0 && (bytes[len - 1] == '\r' || bytes[len - 1] == '\n')) {
                len--;
            }
            return new String(bytes, 0, len, StandardCharsets.UTF_8);
        }
    }

    private static void handleClient(
            Socket client,
            CompatBridge bridge,
            TreeCollector collector,
            ScreenStreamer streamer,
            ServerSocket server,
            String authToken
    ) {
        boolean holdsPreAuthPermit = true;
        boolean holdsAuthPermit = false;
        ACTIVE_CLIENT_SOCKETS.add(client);
        try (Socket c = client) {
            if (SHUTTING_DOWN.get()) {
                return;
            }
            InputStream rawIn = c.getInputStream();
            OutputStreamWriter out = new OutputStreamWriter(c.getOutputStream(), StandardCharsets.UTF_8);

            if (authToken != null) {
                long deadlineMs = SystemClock.elapsedRealtime() + ScreenStreamer.AUTH_DEADLINE_MS;
                String authLine = ScreenStreamer.readBoundedAuthLine(
                        c, rawIn, deadlineMs, ScreenStreamer.AUTH_MAX_BYTES);
                if (authLine == null) {
                    // Timeout, EOF before LF, or byte cap overflow (>512 bytes including CR/LF): close immediately
                    return;
                }
                String provided = extractAuthToken(authLine);
                if (provided == null || !ScreenStreamer.constantTimeEquals(provided, authToken)) {
                    try {
                        out.write("{\"ok\":false,\"err\":\"AUTH_REQUIRED\"}\n");
                        out.flush();
                    } catch (Throwable ignored) {}
                    return;
                }
                holdsPreAuthPermit = false;
                CMD_PRE_AUTH_SLOTS.release();
                if (!CMD_AUTH_SLOTS.tryAcquire()) {
                    try {
                        out.write("{\"ok\":false,\"err\":\"TOO_MANY_CLIENTS\"}\n");
                        out.flush();
                    } catch (Throwable ignored) {}
                    return;
                }
                holdsAuthPermit = true;
                c.setSoTimeout(CMD_IDLE_SO_TIMEOUT_MS);
                touchActivity();
                out.write("{\"ok\":true,\"auth\":true}\n");
                out.flush();
            } else {
                holdsPreAuthPermit = false;
                CMD_PRE_AUTH_SLOTS.release();
                if (!CMD_AUTH_SLOTS.tryAcquire()) {
                    try {
                        out.write("{\"ok\":false,\"err\":\"TOO_MANY_CLIENTS\"}\n");
                        out.flush();
                    } catch (Throwable ignored) {}
                    return;
                }
                holdsAuthPermit = true;
                c.setSoTimeout(CMD_IDLE_SO_TIMEOUT_MS);
            }

            BoundedLineReader lineReader = new BoundedLineReader(rawIn, MAX_CMD_LINE_BYTES);
            String line;
            while (!SHUTTING_DOWN.get()) {
                try {
                    line = lineReader.readLine();
                } catch (LineTooLongException overflow) {
                    try {
                        out.write(errCode("LINE_TOO_LONG"));
                        out.write('\n');
                        out.flush();
                    } catch (Throwable ignored) {}
                    return;
                }
                if (line == null) {
                    break;
                }
                line = stripCrLf(line);
                if (line.trim().isEmpty()) continue;

                touchActivity();

                // Allow harmless `auth <token>` even if already authenticated / no token configured
                if (line.startsWith("auth ") || line.startsWith("auth\t")) {
                    out.write("{\"ok\":true,\"auth\":true}\n");
                    out.flush();
                    continue;
                }

                if ("quit".equals(line)) {
                    out.write("{\"ok\":true,\"bye\":true}\n");
                    out.flush();
                    initiateCleanShutdown(bridge, streamer, server);
                    return;
                }

                String resp = dispatchCommand(line, bridge, collector, streamer);
                out.write(resp);
                out.write('\n');
                out.flush();
            }
        } catch (Throwable ignored) {
        } finally {
            ACTIVE_CLIENT_SOCKETS.remove(client);
            if (holdsPreAuthPermit) {
                CMD_PRE_AUTH_SLOTS.release();
            }
            if (holdsAuthPermit) {
                CMD_AUTH_SLOTS.release();
            }
        }
    }

    private static String stripCrLf(String s) {
        int end = s.length();
        while (end > 0 && (s.charAt(end - 1) == '\r' || s.charAt(end - 1) == '\n')) {
            end--;
        }
        return end == s.length() ? s : s.substring(0, end);
    }

    private static String extractAuthToken(String line) {
        if (line.startsWith("auth ")) {
            return line.substring(5).trim();
        }
        if (line.startsWith("auth\t")) {
            return line.substring(5).trim();
        }
        return null;
    }

    private static String[] splitCommand(String cmdLine) {
        if (cmdLine.indexOf('\t') >= 0) {
            return cmdLine.split("\t", -1);
        }
        return cmdLine.trim().split("\\s+");
    }

    private static long parseOptionalEpoch(String[] parts, int idx) {
        if (parts.length <= idx || parts[idx] == null || parts[idx].trim().isEmpty()) {
            return 0L;
        }
        return Long.parseLong(parts[idx].trim());
    }

    private static String decodeBase64Utf8(String b64) {
        if (b64 == null || b64.isEmpty()) return "";
        byte[] decoded = Base64.decode(b64, Base64.DEFAULT);
        return new String(decoded, StandardCharsets.UTF_8);
    }

    private static String staleRefJson(long expectedEpoch, long gotEpoch) {
        return new JsonWriter(128)
                .beginObj()
                .kv("ok", false)
                .kvAlways("err", "STALE_REF")
                .kv("expectedEpoch", expectedEpoch)
                .kv("gotEpoch", gotEpoch)
                .endObj()
                .toString();
    }

    private static String dispatchCommand(
            String cmdLine,
            CompatBridge bridge,
            TreeCollector collector,
            ScreenStreamer streamer
    ) {
        try {
            String[] parts = splitCommand(cmdLine);
            if (parts.length == 0) return err("Empty command");
            String op = parts[0];

            switch (op) {
                // Fast lock-free commands (OUTSIDE synchronized(collector) and INPUT_LOCK)
                case "ping": {
                    return new JsonWriter(224)
                            .beginObj()
                            .kv("ok", true)
                            .kv("pong", true)
                            .kvAlways("serial", CompatBridge.getSerialNo())
                            .kvAlways("agentVersion", AGENT_VERSION)
                            .kv("uid", Process.myUid())
                            .kv("epoch", collector.getSnapshotEpoch())
                            .endObj()
                            .toString();
                }

                case "info": {
                    if (bridge.isDisplayPowerLeaseExpired()) {
                        bridge.restoreAllPoweredOffDisplays();
                    }
                    int activeDisp = bridge.resolveActiveDisplayId(-1);
                    int[] m = bridge.getDisplayMetrics(activeDisp);
                    int[] allIds = bridge.getDisplayIds();
                    StringBuilder dispSb = new StringBuilder();
                    for (int i = 0; i < allIds.length; i++) {
                        if (i > 0) dispSb.append(',');
                        dispSb.append(allIds[i]);
                    }
                    ScreenStreamer.StreamQuality q = streamer != null ? streamer.getTargetQuality() : null;
                    int cfgMaxEdge = q != null ? q.maxEdge : ScreenStreamer.DEFAULT_MAX_EDGE;
                    int cfgBitrate = q != null ? q.bitrate : ScreenStreamer.DEFAULT_BIT_RATE;
                    int cfgFps = q != null ? q.fps : ScreenStreamer.DEFAULT_FRAME_RATE;
                    JsonWriter jw = new JsonWriter(768);
                    jw.beginObj()
                            .kv("ok", true)
                            .kvAlways("serial", CompatBridge.getSerialNo())
                            .kvAlways("agentVersion", AGENT_VERSION)
                            .kv("epoch", collector.getSnapshotEpoch())
                            .kv("sdk", Build.VERSION.SDK_INT)
                            .kv("release", Build.VERSION.RELEASE)
                            .kvAlways("androidVersion", Build.VERSION.RELEASE)
                            .kv("model", Build.MODEL)
                            .kv("brand", Build.BRAND)
                            .kv("displayId", Build.DISPLAY)
                            .kv("rom", CompatBridge.detectRomFamily())
                            .kv("oemDiag", CompatBridge.getOemSecurityDiagnostics())
                            .kv("uid", Process.myUid())
                            .kv("pid", Process.myPid())
                            .kv("activeDisplayId", activeDisp)
                            .kv("displays", dispSb.toString())
                            .kv("screenW", m[0])
                            .kv("screenH", m[1])
                            .kv("rotation", m[2])
                            .kv("displayState", m[3])
                            .kv("screenState", CompatBridge.getScreenLockState(m[3]))
                            .kv("screenPowerOff", bridge.isScreenPowerOff())
                            .kv("interactive", bridge.isInteractive())
                            .kv("rotationFrozen", bridge.isRotationFrozen(activeDisp))
                            .kv("maxEdge", cfgMaxEdge)
                            .kv("bitrate", cfgBitrate)
                            .kv("fps", cfgFps)
                            .kv("caps", CompatBridge.getCapabilitySummary())
                            .endObj();
                    return jw.toString();
                }

                case "abort_input": {
                    long epoch = bridge.abortInput();
                    return new JsonWriter(64)
                            .beginObj()
                            .kv("ok", true)
                            .kv("inputEpoch", epoch)
                            .endObj()
                            .toString();
                }

                case "stream_pause": {
                    if (parts.length < 2 || parts[1].trim().isEmpty()) {
                        return errCode("Usage: stream_pause <gen>");
                    }
                    if (streamer == null) {
                        return errCode("Video streamer not initialized");
                    }
                    long gen;
                    try {
                        gen = Long.parseLong(parts[1].trim());
                    } catch (NumberFormatException nfe) {
                        return errCode("Invalid stream_pause gen: " + nfe.getMessage());
                    }
                    boolean matched = streamer.requestGracefulPause(gen);
                    return new JsonWriter(96)
                            .beginObj()
                            .kv("ok", true)
                            .kv("gen", gen)
                            .kv("matched", matched)
                            .endObj()
                            .toString();
                }

                case "scan_media": {
                    String remotePath;
                    int tabIdx = cmdLine.indexOf('\t');
                    if (tabIdx >= 0) {
                        remotePath = cmdLine.substring(tabIdx + 1);
                    } else {
                        remotePath = parts.length > 1 ? cmdLine.substring(op.length()).trim() : "";
                    }
                    if (remotePath.isEmpty() || remotePath.indexOf('\0') >= 0) {
                        return errCode("Usage: scan_media <remote_path>");
                    }
                    CompatBridge.MediaScanResult sr = bridge.scanMediaFile(remotePath, 2500L);
                    JsonWriter jw = new JsonWriter(256)
                            .beginObj()
                            .kv("ok", true)
                            .kv("scanned", sr.scanned)
                            .kvAlways("uri", sr.uri);
                    if (sr.err != null && !sr.err.isEmpty()) {
                        jw.kvAlways("err", sr.err);
                    }
                    return jw.endObj().toString();
                }

                case "stream_config": {
                    if (parts.length < 4) {
                        return errCode("Usage: stream_config <maxEdge> <bitrate> <fps>");
                    }
                    if (streamer == null) {
                        return errCode("Video streamer not initialized");
                    }
                    int reqMaxEdge;
                    int reqBitrate;
                    int reqFps;
                    try {
                        reqMaxEdge = Integer.parseInt(parts[1].trim());
                        reqBitrate = Integer.parseInt(parts[2].trim());
                        reqFps = Integer.parseInt(parts[3].trim());
                    } catch (NumberFormatException nfe) {
                        return errCode("Invalid stream_config integers: " + nfe.getMessage());
                    }
                    int[] applied = streamer.updateQuality(reqMaxEdge, reqBitrate, reqFps);
                    return new JsonWriter(128)
                            .beginObj()
                            .kv("ok", true)
                            .kv("maxEdge", applied[0])
                            .kv("bitrate", applied[1])
                            .kv("fps", applied[2])
                            .endObj()
                            .toString();
                }

                case "webviews": {
                    List<CompatBridge.WebViewEndpoint> eps = CompatBridge.discoverWebViewEndpoints();
                    JsonWriter jw = new JsonWriter(512);
                    jw.beginObj().kv("ok", true).key("endpoints").beginArr();
                    for (CompatBridge.WebViewEndpoint ep : eps) {
                        jw.beginObj()
                                .kvAlways("socket", ep.socketName)
                                .kv("pid", ep.pid)
                                .kvAlways("pkg", ep.pkg)
                                .endObj()
                                .comma();
                    }
                    jw.endArr().comma().endObj();
                    return jw.toString();
                }

                case "screenshot": {
                    int maxW = parts.length > 1 && !parts[1].isEmpty() ? Integer.parseInt(parts[1]) : 720;
                    int qual = parts.length > 2 && !parts[2].isEmpty() ? Integer.parseInt(parts[2]) : 82;
                    boolean png = parts.length > 3 && "1".equals(parts[3]);
                    return bridge.captureScreenshotJson(maxW, qual, png);
                }

                case "clip_get": {
                    CompatBridge.ClipboardReadResult res = CompatBridge.getClipboardDetailed();
                    if (!res.ok) {
                        return errCode(res.err);
                    }
                    return new JsonWriter(res.text.length() + 96)
                            .beginObj()
                            .kv("ok", true)
                            .kvAlways("text", res.text)
                            .kv("timestamp", res.timestamp)
                            .kv("hasNonText", res.hasNonText)
                            .endObj()
                            .toString();
                }

                case "clip_set": {
                    String b64 = parts.length > 1 ? parts[1] : "";
                    String txt = decodeBase64Utf8(b64);
                    boolean ok = CompatBridge.setClipboardText(txt);
                    return "{\"ok\":" + ok + "}";
                }

                // Snapshot & node-table commands (synchronized on collector ONLY)
                case "snapshot": {
                    int reqDisp = parts.length > 1 && !parts[1].isEmpty() ? Integer.parseInt(parts[1]) : -1;
                    boolean wake = parts.length > 2 && "1".equals(parts[2]);
                    return collector.collectSnapshotJson(reqDisp, wake, false);
                }

                case "snapshot_readonly":
                case "xray": {
                    int reqDisp = parts.length > 1 && !parts[1].isEmpty() ? Integer.parseInt(parts[1]) : -1;
                    return collector.collectSnapshotJson(reqDisp, false, true);
                }

                case "click_node": {
                    int rawId = Integer.parseInt(parts[1]);
                    long gotEpoch = parseOptionalEpoch(parts, 2);
                    TreeCollector.LiveNode liveNode;
                    long targetEpoch;
                    synchronized (collector) {
                        long curEpoch = collector.getEpoch();
                        if (gotEpoch > 0L && gotEpoch != curEpoch) {
                            return staleRefJson(curEpoch, gotEpoch);
                        }
                        targetEpoch = gotEpoch > 0L ? gotEpoch : curEpoch;
                        liveNode = collector.acquireLiveNode(rawId);
                    }
                    if (liveNode == null) return err("Node not in live cache: " + rawId);
                    try {
                        boolean ok = findClickableSelfOrAncestor(liveNode.node, false);
                        String method = "performAction";
                        if (!ok) {
                            Rect r = new Rect();
                            liveNode.node.getBoundsInScreen(r);
                            synchronized (INPUT_LOCK) {
                                synchronized (collector) {
                                    long curEpoch = collector.getEpoch();
                                    if (curEpoch != targetEpoch || !collector.isDisplayCurrent(liveNode)) {
                                        return staleRefJson(curEpoch, targetEpoch);
                                    }
                                }
                                ok = bridge.injectTap(r.exactCenterX(), r.exactCenterY(), liveNode.displayId);
                            }
                            method = "injectTapFallback";
                        }
                        return "{\"ok\":" + ok + ",\"method\":\"" + method + "\"}";
                    } finally {
                        TreeCollector.releaseAcquiredNode(liveNode);
                    }
                }

                case "long_click_node": {
                    int rawId = Integer.parseInt(parts[1]);
                    long gotEpoch = parseOptionalEpoch(parts, 2);
                    TreeCollector.LiveNode liveNode;
                    long targetEpoch;
                    synchronized (collector) {
                        long curEpoch = collector.getEpoch();
                        if (gotEpoch > 0L && gotEpoch != curEpoch) {
                            return staleRefJson(curEpoch, gotEpoch);
                        }
                        targetEpoch = gotEpoch > 0L ? gotEpoch : curEpoch;
                        liveNode = collector.acquireLiveNode(rawId);
                    }
                    if (liveNode == null) return err("Node not in live cache: " + rawId);
                    try {
                        boolean ok = findClickableSelfOrAncestor(liveNode.node, true);
                        if (!ok) {
                            synchronized (collector) {
                                long curEpoch = collector.getEpoch();
                                if (curEpoch != targetEpoch || !collector.isDisplayCurrent(liveNode)) {
                                    return staleRefJson(curEpoch, targetEpoch);
                                }
                            }
                        }
                        return "{\"ok\":" + ok + "}";
                    } finally {
                        TreeCollector.releaseAcquiredNode(liveNode);
                    }
                }

                case "set_text": {
                    int rawId = Integer.parseInt(parts[1]);
                    String b64 = parts.length > 2 ? parts[2] : "";
                    long gotEpoch = parseOptionalEpoch(parts, 3);
                    String text = decodeBase64Utf8(b64);
                    TreeCollector.LiveNode liveNode;
                    long targetEpoch;
                    synchronized (collector) {
                        long curEpoch = collector.getEpoch();
                        if (gotEpoch > 0L && gotEpoch != curEpoch) {
                            return staleRefJson(curEpoch, gotEpoch);
                        }
                        targetEpoch = gotEpoch > 0L ? gotEpoch : curEpoch;
                        liveNode = collector.acquireLiveNode(rawId);
                    }
                    if (liveNode == null) return err("Node not in live cache: " + rawId);
                    try {
                        int status = bridge.setNodeTextSmartChecked(
                                liveNode.node, text, liveNode.displayId, liveNode, collector, targetEpoch, INPUT_LOCK);
                        if (status == CompatBridge.SET_TEXT_STALE) {
                            return staleRefJson(collector.getEpoch(), targetEpoch);
                        }
                        return "{\"ok\":" + (status == CompatBridge.SET_TEXT_OK) + "}";
                    } finally {
                        TreeCollector.releaseAcquiredNode(liveNode);
                    }
                }

                case "scroll_node": {
                    int rawId = Integer.parseInt(parts[1]);
                    String dir = (parts.length > 2 && !parts[2].isEmpty())
                            ? parts[2].trim().toLowerCase(Locale.ROOT)
                            : "forward";
                    long gotEpoch = parseOptionalEpoch(parts, 3);

                    int primaryAction;
                    int fallbackAction;
                    switch (dir) {
                        case "down":
                            primaryAction = AccessibilityNodeInfo.AccessibilityAction.ACTION_SCROLL_DOWN.getId();
                            fallbackAction = AccessibilityNodeInfo.ACTION_SCROLL_FORWARD;
                            break;
                        case "up":
                            primaryAction = AccessibilityNodeInfo.AccessibilityAction.ACTION_SCROLL_UP.getId();
                            fallbackAction = AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD;
                            break;
                        case "right":
                            primaryAction = AccessibilityNodeInfo.AccessibilityAction.ACTION_SCROLL_RIGHT.getId();
                            fallbackAction = AccessibilityNodeInfo.ACTION_SCROLL_FORWARD;
                            break;
                        case "left":
                            primaryAction = AccessibilityNodeInfo.AccessibilityAction.ACTION_SCROLL_LEFT.getId();
                            fallbackAction = AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD;
                            break;
                        case "forward":
                            primaryAction = AccessibilityNodeInfo.ACTION_SCROLL_FORWARD;
                            fallbackAction = AccessibilityNodeInfo.ACTION_SCROLL_FORWARD;
                            break;
                        case "backward":
                            primaryAction = AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD;
                            fallbackAction = AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD;
                            break;
                        default:
                            return err("Invalid scroll direction: " + dir);
                    }

                    TreeCollector.LiveNode liveNode;
                    long targetEpoch;
                    synchronized (collector) {
                        long curEpoch = collector.getEpoch();
                        if (gotEpoch > 0L && gotEpoch != curEpoch) {
                            return staleRefJson(curEpoch, gotEpoch);
                        }
                        targetEpoch = gotEpoch > 0L ? gotEpoch : curEpoch;
                        liveNode = collector.acquireLiveNode(rawId);
                    }
                    if (liveNode == null) return err("Node not in live cache: " + rawId);
                    try {
                        synchronized (collector) {
                            long curEpoch = collector.getEpoch();
                            if (curEpoch != targetEpoch || !collector.isDisplayCurrent(liveNode)) {
                                return staleRefJson(curEpoch, targetEpoch);
                            }
                        }
                        boolean ok = performScrollSelfOrAncestor(liveNode.node, primaryAction, fallbackAction);
                        if (!ok) {
                            synchronized (collector) {
                                long curEpoch = collector.getEpoch();
                                if (curEpoch != targetEpoch || !collector.isDisplayCurrent(liveNode)) {
                                    return staleRefJson(curEpoch, targetEpoch);
                                }
                            }
                        }
                        return "{\"ok\":" + ok + "}";
                    } finally {
                        TreeCollector.releaseAcquiredNode(liveNode);
                    }
                }

                // Input-injection commands (serialized on INPUT_LOCK, independent of collector)
                case "screen_power": {
                    if (parts.length < 2 || parts[1].trim().isEmpty()) {
                        return errCode("Usage: screen_power <off|on>");
                    }
                    String powerArg = parts[1].trim().toLowerCase(Locale.ROOT);
                    boolean turnOn;
                    if ("on".equals(powerArg)) {
                        turnOn = true;
                    } else if ("off".equals(powerArg)) {
                        turnOn = false;
                    } else {
                        return errCode("Invalid screen_power mode '" + parts[1] + "' (expected off|on)");
                    }
                    int reqDisp = -1;
                    if (parts.length > 2 && !parts[2].trim().isEmpty()) {
                        try {
                            reqDisp = Integer.parseInt(parts[2].trim());
                        } catch (NumberFormatException nfe) {
                            return errCode("Invalid displayId: " + parts[2]);
                        }
                    }
                    boolean ok;
                    String errMsg = null;
                    boolean stillOff;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.setDisplayPowerMode(reqDisp, turnOn);
                        if (!ok) {
                            errMsg = bridge.getLastDisplayPowerError();
                        } else if (turnOn && !bridge.isInteractive()) {
                            bridge.injectKeyCode(224); // KEYCODE_WAKEUP
                        }
                        stillOff = bridge.isScreenPowerOff();
                    }
                    if (!ok) {
                        return errCode(errMsg != null && !errMsg.isEmpty()
                                ? errMsg
                                : "Display power control unsupported");
                    }
                    return new JsonWriter(96)
                            .beginObj()
                            .kv("ok", true)
                            .kvAlways("power", turnOn ? "on" : "off")
                            .kv("screenPowerOff", stillOff)
                            .endObj()
                            .toString();
                }

                case "rotate": {
                    if (parts.length < 2 || parts[1].trim().isEmpty()) {
                        return errCode("Usage: rotate <toggle|0|90|180|270|auto>");
                    }
                    String modeArg = parts[1].trim().toLowerCase(Locale.ROOT);
                    int rot;
                    String errMsg = null;
                    synchronized (INPUT_LOCK) {
                        rot = bridge.rotateScreen(modeArg);
                        if (rot < 0) {
                            errMsg = bridge.getLastRotateError();
                        }
                    }
                    if (rot < 0) {
                        return errCode(errMsg != null && !errMsg.isEmpty()
                                ? errMsg
                                : "Screen rotation failed");
                    }
                    String outMode = "auto".equals(modeArg) ? "auto" : "locked";
                    boolean rotFrozen = !"auto".equals(modeArg);
                    return new JsonWriter(128)
                            .beginObj()
                            .kv("ok", true)
                            .kv("rotation", rot)
                            .kvAlways("mode", outMode)
                            .kv("rotationFrozen", rotFrozen)
                            .endObj()
                            .toString();
                }

                case "wake": {
                    CompatBridge.WakeResult wr;
                    synchronized (INPUT_LOCK) {
                        wr = bridge.wakeAndDismissDetailed(false);
                    }
                    JsonWriter jw = new JsonWriter(256)
                            .beginObj()
                            .kv("ok", wr.ok)
                            .kv("wakeRequested", wr.wakeRequested)
                            .kv("interactive", wr.interactive)
                            .kvAlways("screenState", wr.screenState);
                    if (wr.err != null && !wr.err.isEmpty()) {
                        jw.kvAlways("err", wr.err);
                    }
                    return jw.endObj().toString();
                }

                case "tap": {
                    float x = Float.parseFloat(parts[1]);
                    float y = Float.parseFloat(parts[2]);
                    int dispId = -1;
                    if (parts.length > 3 && parts[3] != null && !parts[3].trim().isEmpty()) {
                        try {
                            dispId = Integer.parseInt(parts[3].trim());
                        } catch (NumberFormatException nfe) {
                            return err("Invalid displayId: " + parts[3]);
                        }
                        if (dispId >= 0 && !bridge.hasDisplay(dispId)) {
                            return errCode("DISPLAY_NOT_FOUND");
                        }
                    }
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = dispId >= 0 ? bridge.injectTap(x, y, dispId) : bridge.injectTap(x, y);
                    }
                    return "{\"ok\":" + ok + "}";
                }

                case "long_press": {
                    int x = Math.round(Float.parseFloat(parts[1]));
                    int y = Math.round(Float.parseFloat(parts[2]));
                    int rawMs = parts.length > 3 && !parts[3].isEmpty() ? Integer.parseInt(parts[3]) : 600;
                    int ms = Math.max(100, Math.min(5000, rawMs));
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.injectLongPress(x, y, ms);
                    }
                    return "{\"ok\":" + ok + "}";
                }

                case "swipe": {
                    float x1 = Float.parseFloat(parts[1]);
                    float y1 = Float.parseFloat(parts[2]);
                    float x2 = Float.parseFloat(parts[3]);
                    float y2 = Float.parseFloat(parts[4]);
                    int rawMs = parts.length > 5 && !parts[5].isEmpty() ? Integer.parseInt(parts[5]) : 280;
                    int ms = Math.max(30, Math.min(5000, rawMs));
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.injectSwipe(x1, y1, x2, y2, ms);
                    }
                    return "{\"ok\":" + ok + "}";
                }

                case "touch": {
                    String action = parts[1];
                    int x = Math.round(Float.parseFloat(parts[2]));
                    int y = Math.round(Float.parseFloat(parts[3]));
                    if (action != null && "down".equalsIgnoreCase(action.trim())) {
                        // Preempt any in-flight automated swipe/long_press in <1ms before waiting on INPUT_LOCK
                        bridge.preemptActiveAutomatedGesture();
                    }
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.injectTouch(action, x, y);
                    }
                    return "{\"ok\":" + ok + "}";
                }

                case "key": {
                    if (parts.length < 2 || parts[1].trim().isEmpty()) {
                        return err("Usage: key <keyCode> [metaState] [displayId]");
                    }
                    int code = Integer.parseInt(parts[1].trim());
                    int metaState = 0;
                    if (parts.length > 2 && parts[2] != null && !parts[2].trim().isEmpty()) {
                        try {
                            metaState = Integer.parseInt(parts[2].trim());
                        } catch (NumberFormatException nfe) {
                            return err("Invalid metaState: " + parts[2]);
                        }
                    }
                    int dispId = -1;
                    if (parts.length > 3 && parts[3] != null && !parts[3].trim().isEmpty()) {
                        try {
                            dispId = Integer.parseInt(parts[3].trim());
                        } catch (NumberFormatException nfe) {
                            return err("Invalid displayId: " + parts[3]);
                        }
                        if (dispId >= 0 && !bridge.hasDisplay(dispId)) {
                            return errCode("DISPLAY_NOT_FOUND");
                        }
                    }
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.injectKeyCode(code, metaState, dispId);
                    }
                    return "{\"ok\":" + ok + "}";
                }

                case "text": {
                    String b64 = parts.length > 1 ? parts[1] : "";
                    String txt = decodeBase64Utf8(b64);
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.injectTextAtFocus(txt);
                    }
                    return "{\"ok\":" + ok + "}";
                }

                default:
                    return err("Unknown command: " + op);
            }
        } catch (Throwable t) {
            return err(t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    private static boolean findClickableSelfOrAncestor(AccessibilityNodeInfo start, boolean longClick) {
        int action = longClick ? AccessibilityNodeInfo.ACTION_LONG_CLICK : AccessibilityNodeInfo.ACTION_CLICK;
        AccessibilityNodeInfo cur = start;
        try {
            for (int depth = 0; cur != null && depth < 6; depth++) {
                if ((longClick && cur.isLongClickable()) || (!longClick && cur.isClickable())) {
                    if (cur.performAction(action)) return true;
                }
                AccessibilityNodeInfo parent = cur.getParent();
                if (cur != start) {
                    TreeCollector.safeRecycle(cur);
                }
                cur = parent;
            }
        } finally {
            if (cur != null && cur != start) {
                TreeCollector.safeRecycle(cur);
            }
        }
        return start.performAction(action);
    }

    private static boolean performScrollSelfOrAncestor(
            AccessibilityNodeInfo start,
            int primaryAction,
            int fallbackAction
    ) {
        AccessibilityNodeInfo cur = start;
        try {
            for (int depth = 0; cur != null && depth < 8; depth++) {
                if (cur.isScrollable()) {
                    if (cur.performAction(primaryAction)) return true;
                    if (fallbackAction != primaryAction && cur.performAction(fallbackAction)) return true;
                }
                AccessibilityNodeInfo parent = cur.getParent();
                if (cur != start) {
                    TreeCollector.safeRecycle(cur);
                }
                cur = parent;
            }
        } finally {
            if (cur != null && cur != start) {
                TreeCollector.safeRecycle(cur);
            }
        }
        if (start.performAction(primaryAction)) return true;
        return fallbackAction != primaryAction && start.performAction(fallbackAction);
    }

    private static String err(String msg) {
        return new JsonWriter(128).beginObj().kv("ok", false).kvAlways("error", msg).endObj().toString();
    }

    private static String errCode(String msg) {
        return new JsonWriter(160).beginObj().kv("ok", false).kvAlways("err", msg).endObj().toString();
    }
}

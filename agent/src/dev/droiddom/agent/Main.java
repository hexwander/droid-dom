package dev.droiddom.agent;

import android.graphics.Rect;
import android.os.Build;
import android.os.Process;
import android.os.SystemClock;
import android.util.Base64;
import android.view.accessibility.AccessibilityNodeInfo;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Locale;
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

    // Separate input-injection lock so long gestures never starve `ping`, `info`, or `snapshot`
    private static final Object INPUT_LOCK = new Object();
    private static final AtomicBoolean SHUTTING_DOWN = new AtomicBoolean(false);
    private static volatile long sLastActivityMs = SystemClock.elapsedRealtime();

    static void touchActivity() {
        sLastActivityMs = SystemClock.elapsedRealtime();
    }

    public static void main(String[] args) {
        boolean oneshot = false;
        boolean nonTool = false;
        int displayId = -1;
        int port = DEFAULT_PORT;

        for (int i = 0; i < args.length; i++) {
            String a = args[i];
            if ("--clip-get".equals(a)) {
                System.out.print(CompatBridge.getClipboardText());
                return;
            } else if ("--clip-set".equals(a) && i + 1 < args.length) {
                byte[] decoded = Base64.decode(args[++i], Base64.DEFAULT);
                boolean ok = CompatBridge.setClipboardText(new String(decoded, StandardCharsets.UTF_8));
                System.out.print(ok ? "OK" : "ERR");
                return;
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
                client.setTcpNoDelay(true);
                Thread worker = new Thread(new Runnable() {
                    @Override
                    public void run() {
                        handleClient(client, fBridge, fCollector, fStreamer, fServer, authToken);
                    }
                }, "DroidDomCmdWorker");
                worker.setDaemon(true);
                worker.start();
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
            if (streamer != null) streamer.shutdown();
        } catch (Throwable ignored) {}
        try {
            if (server != null) server.close();
        } catch (Throwable ignored) {}
        try {
            if (bridge != null) bridge.close();
        } catch (Throwable ignored) {}
        System.exit(0);
    }

    private static void handleClient(
            Socket client,
            CompatBridge bridge,
            TreeCollector collector,
            ScreenStreamer streamer,
            ServerSocket server,
            String authToken
    ) {
        try (
            Socket c = client;
            BufferedReader in = new BufferedReader(new InputStreamReader(c.getInputStream(), StandardCharsets.UTF_8));
            OutputStreamWriter out = new OutputStreamWriter(c.getOutputStream(), StandardCharsets.UTF_8)
        ) {
            boolean authenticated = (authToken == null);
            String line;
            while ((line = in.readLine()) != null) {
                line = stripCrLf(line);
                if (line.trim().isEmpty()) continue;

                if (!authenticated) {
                    String provided = extractAuthToken(line);
                    if (provided != null && ScreenStreamer.constantTimeEquals(provided, authToken)) {
                        authenticated = true;
                        touchActivity();
                        out.write("{\"ok\":true,\"auth\":true}\n");
                        out.flush();
                        continue;
                    } else {
                        out.write("{\"ok\":false,\"err\":\"AUTH_REQUIRED\"}\n");
                        out.flush();
                        return;
                    }
                }

                touchActivity();

                // Allow harmless `auth <token>` even if daemon has no token configured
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
        } catch (Throwable ignored) {}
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
                    return new JsonWriter(192)
                            .beginObj()
                            .kv("ok", true)
                            .kv("pong", true)
                            .kvAlways("serial", CompatBridge.getSerialNo())
                            .kvAlways("agentVersion", AGENT_VERSION)
                            .kv("epoch", collector.getSnapshotEpoch())
                            .endObj()
                            .toString();
                }

                case "info": {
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
                            .kv("maxEdge", cfgMaxEdge)
                            .kv("bitrate", cfgBitrate)
                            .kv("fps", cfgFps)
                            .kv("caps", CompatBridge.getCapabilitySummary())
                            .endObj();
                    return jw.toString();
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
                    String txt = CompatBridge.getClipboardText();
                    return new JsonWriter(txt.length() + 64)
                            .beginObj()
                            .kv("ok", true)
                            .kvAlways("text", txt)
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
                    AccessibilityNodeInfo node;
                    synchronized (collector) {
                        long curEpoch = collector.getSnapshotEpoch();
                        if (gotEpoch > 0L && gotEpoch != curEpoch) {
                            return staleRefJson(curEpoch, gotEpoch);
                        }
                        node = collector.getNode(rawId);
                    }
                    if (node == null) return err("Node not in live cache: " + rawId);
                    boolean ok = findClickableSelfOrAncestor(node, false);
                    String method = "performAction";
                    if (!ok) {
                        Rect r = new Rect();
                        node.getBoundsInScreen(r);
                        synchronized (INPUT_LOCK) {
                            ok = bridge.injectTap(r.exactCenterX(), r.exactCenterY());
                        }
                        method = "injectTapFallback";
                    }
                    return "{\"ok\":" + ok + ",\"method\":\"" + method + "\"}";
                }

                case "long_click_node": {
                    int rawId = Integer.parseInt(parts[1]);
                    long gotEpoch = parseOptionalEpoch(parts, 2);
                    AccessibilityNodeInfo node;
                    synchronized (collector) {
                        long curEpoch = collector.getSnapshotEpoch();
                        if (gotEpoch > 0L && gotEpoch != curEpoch) {
                            return staleRefJson(curEpoch, gotEpoch);
                        }
                        node = collector.getNode(rawId);
                    }
                    if (node == null) return err("Node not in live cache: " + rawId);
                    boolean ok = findClickableSelfOrAncestor(node, true);
                    return "{\"ok\":" + ok + "}";
                }

                case "set_text": {
                    int rawId = Integer.parseInt(parts[1]);
                    String b64 = parts.length > 2 ? parts[2] : "";
                    long gotEpoch = parseOptionalEpoch(parts, 3);
                    String text = decodeBase64Utf8(b64);
                    AccessibilityNodeInfo node;
                    synchronized (collector) {
                        long curEpoch = collector.getSnapshotEpoch();
                        if (gotEpoch > 0L && gotEpoch != curEpoch) {
                            return staleRefJson(curEpoch, gotEpoch);
                        }
                        node = collector.getNode(rawId);
                    }
                    if (node == null) return err("Node not in live cache: " + rawId);
                    boolean ok = bridge.setNodeTextSmart(node, text);
                    return "{\"ok\":" + ok + "}";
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

                    AccessibilityNodeInfo node;
                    synchronized (collector) {
                        long curEpoch = collector.getSnapshotEpoch();
                        if (gotEpoch > 0L && gotEpoch != curEpoch) {
                            return staleRefJson(curEpoch, gotEpoch);
                        }
                        node = collector.getNode(rawId);
                    }
                    if (node == null) return err("Node not in live cache: " + rawId);
                    boolean ok = performScrollSelfOrAncestor(node, primaryAction, fallbackAction);
                    return "{\"ok\":" + ok + "}";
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
                    return new JsonWriter(96)
                            .beginObj()
                            .kv("ok", true)
                            .kv("rotation", rot)
                            .kvAlways("mode", outMode)
                            .endObj()
                            .toString();
                }

                case "wake": {
                    String afterState;
                    synchronized (INPUT_LOCK) {
                        afterState = bridge.wakeAndDismissIfPossible();
                    }
                    return "{\"ok\":true,\"screenState\":\"" + afterState + "\"}";
                }

                case "tap": {
                    float x = Float.parseFloat(parts[1]);
                    float y = Float.parseFloat(parts[2]);
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.injectTap(x, y);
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
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.injectTouch(action, x, y);
                    }
                    return "{\"ok\":" + ok + "}";
                }

                case "key": {
                    int keyCode = Integer.parseInt(parts[1]);
                    boolean ok;
                    synchronized (INPUT_LOCK) {
                        ok = bridge.injectKeyCode(keyCode);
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
        for (int depth = 0; cur != null && depth < 6; depth++) {
            if ((longClick && cur.isLongClickable()) || (!longClick && cur.isClickable())) {
                if (cur.performAction(action)) return true;
            }
            cur = cur.getParent();
        }
        return start.performAction(action);
    }

    private static boolean performScrollSelfOrAncestor(
            AccessibilityNodeInfo start,
            int primaryAction,
            int fallbackAction
    ) {
        AccessibilityNodeInfo cur = start;
        for (int depth = 0; cur != null && depth < 8; depth++) {
            if (cur.isScrollable()) {
                if (cur.performAction(primaryAction)) return true;
                if (fallbackAction != primaryAction && cur.performAction(fallbackAction)) return true;
            }
            cur = cur.getParent();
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

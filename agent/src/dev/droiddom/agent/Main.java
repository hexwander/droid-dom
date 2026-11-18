package dev.droiddom.agent;

import android.graphics.Rect;
import android.os.Build;
import android.os.Process;
import android.view.accessibility.AccessibilityNodeInfo;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.List;

/**
 * Resident multi-display, Flutter & WebView-aware Android UI automation server.
 * Binds to 127.0.0.1 loopback TCP so `adbd` (u:r:adbd:s0) can forward cleanly across
 * strict SELinux Enforcing boundaries even when the daemon runs under KernelSU 4.x / APatch (u:r:su:s0).
 */
public final class Main {
    private static final int DEFAULT_PORT = 27918;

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
                byte[] decoded = android.util.Base64.decode(args[++i], android.util.Base64.DEFAULT);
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

        CompatBridge bridge = null;
        try {
            bridge = new CompatBridge(nonTool);
            TreeCollector collector = new TreeCollector(bridge);

            if (oneshot) {
                System.out.println(collector.captureSnapshotJson(displayId, false));
                return;
            }

            ScreenStreamer streamer = new ScreenStreamer(bridge, port + 1);
            streamer.startBackgroundAcceptLoop();

            try (ServerSocket server = new ServerSocket(port, 32, InetAddress.getByName("127.0.0.1"))) {
                server.setReuseAddress(true);
                System.out.println("DROIDDOM_READY port=" + port + " " + CompatBridge.getCapabilitySummary());
                System.out.flush();

                while (true) {
                    final Socket client = server.accept();
                    client.setTcpNoDelay(true);
                    final CompatBridge b = bridge;
                    final TreeCollector col = collector;
                    Thread worker = new Thread(new Runnable() {
                        @Override
                        public void run() {
                            handleClient(client, b, col);
                        }
                    }, "DroidDomCmdWorker");
                    worker.setDaemon(true);
                    worker.start();
                }
            }
        } catch (Throwable t) {
            t.printStackTrace(System.err);
            System.exit(1);
        } finally {
            if (bridge != null) {
                bridge.close();
            }
        }
    }

    private static void handleClient(Socket client, CompatBridge bridge, TreeCollector collector) {
        try (
            Socket c = client;
            BufferedReader in = new BufferedReader(new InputStreamReader(c.getInputStream(), StandardCharsets.UTF_8));
            OutputStreamWriter out = new OutputStreamWriter(c.getOutputStream(), StandardCharsets.UTF_8)
        ) {
            String line;
            while ((line = in.readLine()) != null) {
                line = line.trim();
                if (line.isEmpty()) continue;
                String resp;
                synchronized (collector) {
                    resp = dispatchCommand(line, bridge, collector);
                }
                out.write(resp);
                out.write('\n');
                out.flush();
                if (line.startsWith("quit")) {
                    System.exit(0);
                }
            }
        } catch (Throwable ignored) {}
    }

    private static String dispatchCommand(String cmdLine, CompatBridge bridge, TreeCollector collector) {
        try {
            String[] parts = cmdLine.split("\t", -1);
            String op = parts[0];

            switch (op) {
                case "ping":
                    return "{\"ok\":true,\"pong\":true}";

                case "info": {
                    int activeDisp = bridge.resolveActiveDisplayId(-1);
                    int[] m = bridge.getDisplayMetrics(activeDisp);
                    int[] allIds = bridge.getDisplayIds();
                    StringBuilder dispSb = new StringBuilder();
                    for (int i = 0; i < allIds.length; i++) {
                        if (i > 0) dispSb.append(',');
                        dispSb.append(allIds[i]);
                    }
                    JsonWriter jw = new JsonWriter(512);
                    jw.beginObj()
                            .kv("ok", true)
                            .kv("sdk", Build.VERSION.SDK_INT)
                            .kv("release", Build.VERSION.RELEASE)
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
                            .kv("caps", CompatBridge.getCapabilitySummary())
                            .endObj();
                    return jw.toString();
                }

                case "wake": {
                    String afterState = bridge.wakeAndDismissIfPossible();
                    return "{\"ok\":true,\"screenState\":\"" + afterState + "\"}";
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

                case "snapshot": {
                    int reqDisp = parts.length > 1 && !parts[1].isEmpty() ? Integer.parseInt(parts[1]) : -1;
                    boolean wake = parts.length > 2 && "1".equals(parts[2]);
                    return collector.captureSnapshotJson(reqDisp, wake);
                }

                case "click_node": {
                    int rawId = Integer.parseInt(parts[1]);
                    AccessibilityNodeInfo node = collector.getNode(rawId);
                    if (node == null) return err("Node not in live cache: " + rawId);
                    boolean ok = findClickableSelfOrAncestor(node, false);
                    String method = "performAction";
                    if (!ok) {
                        Rect r = new Rect();
                        node.getBoundsInScreen(r);
                        ok = bridge.injectTap(r.exactCenterX(), r.exactCenterY());
                        method = "injectTapFallback";
                    }
                    return "{\"ok\":" + ok + ",\"method\":\"" + method + "\"}";
                }

                case "long_click_node": {
                    int rawId = Integer.parseInt(parts[1]);
                    AccessibilityNodeInfo node = collector.getNode(rawId);
                    if (node == null) return err("Node not in live cache: " + rawId);
                    boolean ok = findClickableSelfOrAncestor(node, true);
                    return "{\"ok\":" + ok + "}";
                }

                case "set_text": {
                    int rawId = Integer.parseInt(parts[1]);
                    String text = parts.length > 2 ? parts[2] : "";
                    AccessibilityNodeInfo node = collector.getNode(rawId);
                    if (node == null) return err("Node not in live cache: " + rawId);
                    boolean ok = bridge.setNodeTextSmart(node, text);
                    return "{\"ok\":" + ok + "}";
                }

                case "scroll_node": {
                    int rawId = Integer.parseInt(parts[1]);
                    boolean forward = parts.length < 3 || !"backward".equalsIgnoreCase(parts[2]);
                    AccessibilityNodeInfo node = collector.getNode(rawId);
                    if (node == null) return err("Node not in live cache: " + rawId);
                    int action = forward
                            ? AccessibilityNodeInfo.ACTION_SCROLL_FORWARD
                            : AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD;
                    boolean ok = performScrollSelfOrAncestor(node, action);
                    return "{\"ok\":" + ok + "}";
                }

                case "tap": {
                    float x = Float.parseFloat(parts[1]);
                    float y = Float.parseFloat(parts[2]);
                    boolean ok = bridge.injectTap(x, y);
                    return "{\"ok\":" + ok + "}";
                }

                case "swipe": {
                    float x1 = Float.parseFloat(parts[1]);
                    float y1 = Float.parseFloat(parts[2]);
                    float x2 = Float.parseFloat(parts[3]);
                    float y2 = Float.parseFloat(parts[4]);
                    int ms = parts.length > 5 ? Integer.parseInt(parts[5]) : 280;
                    boolean ok = bridge.injectSwipe(x1, y1, x2, y2, ms);
                    return "{\"ok\":" + ok + "}";
                }

                case "key": {
                    int keyCode = Integer.parseInt(parts[1]);
                    boolean ok = bridge.injectKeyCode(keyCode);
                    return "{\"ok\":" + ok + "}";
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
                    byte[] decoded = android.util.Base64.decode(b64, android.util.Base64.DEFAULT);
                    String txt = new String(decoded, StandardCharsets.UTF_8);
                    boolean ok = CompatBridge.setClipboardText(txt);
                    return "{\"ok\":" + ok + "}";
                }

                case "quit":
                    return "{\"ok\":true,\"bye\":true}";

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

    private static boolean performScrollSelfOrAncestor(AccessibilityNodeInfo start, int scrollAction) {
        AccessibilityNodeInfo cur = start;
        for (int depth = 0; cur != null && depth < 8; depth++) {
            if (cur.isScrollable()) {
                if (cur.performAction(scrollAction)) return true;
            }
            cur = cur.getParent();
        }
        return start.performAction(scrollAction);
    }

    private static String err(String msg) {
        return new JsonWriter(128).beginObj().kv("ok", false).kvAlways("error", msg).endObj().toString();
    }
}

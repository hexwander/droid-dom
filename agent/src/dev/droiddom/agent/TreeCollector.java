package dev.droiddom.agent;

import android.graphics.Rect;
import android.os.Build;
import android.os.Process;
import android.os.SystemClock;
import android.util.SparseArray;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;

import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.List;

/**
 * Multi-window semantic tree collector with automatic lazy-hydration awakening
 * for Flutter (SemanticsOwner) and WebView/XWeb (Chromium AXTree) containers.
 */
public final class TreeCollector {
    private final CompatBridge bridge;
    private final SparseArray<AccessibilityNodeInfo> liveNodes = new SparseArray<>(1024);
    private int nextRawId = 1;
    private int hydratedContainersCount = 0;

    public TreeCollector(CompatBridge bridge) {
        this.bridge = bridge;
    }

    public synchronized void clearLiveNodes() {
        liveNodes.clear();
        nextRawId = 1;
        hydratedContainersCount = 0;
    }

    public synchronized AccessibilityNodeInfo getNode(int rawId) {
        return liveNodes.get(rawId);
    }

    public synchronized String captureSnapshotJson(int requestedDisplayId, boolean wakeIfNeeded) {
        long t0 = SystemClock.elapsedRealtimeNanos();
        clearLiveNodes();

        if (wakeIfNeeded) {
            bridge.wakeAndDismissIfPossible();
        }

        int displayId = bridge.resolveActiveDisplayId(requestedDisplayId);
        int[] metrics = bridge.getDisplayMetrics(displayId);
        int screenW = metrics[0];
        int screenH = metrics[1];
        int rotation = metrics[2];
        int displayState = metrics[3];
        String screenState = CompatBridge.getScreenLockState(displayState);

        List<AccessibilityWindowInfo> windows = bridge.getInteractiveWindows(
                requestedDisplayId >= 0 ? displayId : -1
        );

        // Check if any top-level application window contains an unhydrated FlutterView or WebView
        if (awakenUnhydratedHybridViews(windows, screenW, screenH)) {
            hydratedContainersCount++;
            // Poll up to 3 short VSync intervals (max ~66ms) until Dart SemanticsOwner / Chromium AXTree commits
            for (int attempt = 0; attempt < 3; attempt++) {
                try {
                    Thread.sleep(22);
                } catch (InterruptedException ignored) {}
                windows = bridge.getInteractiveWindows(requestedDisplayId >= 0 ? displayId : -1);
                if (!awakenUnhydratedHybridViews(windows, screenW, screenH)) {
                    break;
                }
            }
        }

        Collections.sort(windows, new Comparator<AccessibilityWindowInfo>() {
            @Override
            public int compare(AccessibilityWindowInfo a, AccessibilityWindowInfo b) {
                return Integer.compare(b.getLayer(), a.getLayer());
            }
        });

        JsonWriter jw = new JsonWriter(49152);
        jw.beginObj();
        jw.kv("ok", true);
        jw.kv("sdk", Build.VERSION.SDK_INT);
        jw.kv("uid", Process.myUid());
        jw.kv("displayId", displayId);
        jw.kv("displayState", displayState);
        jw.kv("screenState", screenState);
        jw.kv("screenW", screenW);
        jw.kv("screenH", screenH);
        jw.kv("rotation", rotation);
        if (hydratedContainersCount > 0) {
            jw.kv("hydratedHybrid", hydratedContainersCount);
        }

        List<CompatBridge.WebViewEndpoint> endpoints = CompatBridge.discoverWebViewEndpoints();
        if (!endpoints.isEmpty()) {
            jw.key("webviewEndpoints").beginArr();
            for (CompatBridge.WebViewEndpoint ep : endpoints) {
                jw.beginObj()
                        .kv("socket", ep.socketName)
                        .kv("pid", ep.pid)
                        .kv("pkg", ep.pkg)
                        .endObj()
                        .comma();
            }
            jw.endArr().comma();
        }

        jw.key("windows").beginArr();
        Rect winBounds = new Rect();

        if (!windows.isEmpty()) {
            for (AccessibilityWindowInfo win : windows) {
                AccessibilityNodeInfo root = win.getRoot();
                if (root == null) continue;
                win.getBoundsInScreen(winBounds);
                jw.beginObj();
                jw.kv("id", win.getId());
                jw.kv("layer", win.getLayer());
                jw.kv("type", windowTypeToString(win.getType()));
                jw.kv("title", win.getTitle() != null ? win.getTitle().toString() : "");
                jw.kv("pkg", root.getPackageName() != null ? root.getPackageName().toString() : "");
                jw.kvTrue("active", win.isActive());
                jw.kvTrue("focused", win.isFocused());
                jw.intArr4("bounds", winBounds.left, winBounds.top, winBounds.right, winBounds.bottom);
                jw.key("root");
                serializeNode(root, jw, 0);
                jw.comma();
                jw.endObj().comma();
            }
        } else {
            AccessibilityNodeInfo root = bridge.getUiAutomation().getRootInActiveWindow();
            if (root != null) {
                jw.beginObj();
                jw.kv("id", root.getWindowId());
                jw.kv("layer", 0);
                jw.kv("type", "APP");
                jw.kv("pkg", root.getPackageName() != null ? root.getPackageName().toString() : "");
                jw.kvTrue("active", true);
                jw.intArr4("bounds", 0, 0, screenW, screenH);
                jw.key("root");
                serializeNode(root, jw, 0);
                jw.comma();
                jw.endObj().comma();
            }
        }

        jw.endArr().comma();
        long elapsedUs = (SystemClock.elapsedRealtimeNanos() - t0) / 1000L;
        jw.kv("agentLatencyUs", elapsedUs);
        jw.kv("rawNodeCount", nextRawId - 1);
        jw.endObj();
        return jw.toString();
    }

    /**
     * Scans shallow levels (depth <= 6) for unhydrated FlutterView / WebView / XWeb containers
     * that lazily initialize their AccessibilityNodeProvider on first focus/refresh request.
     */
    private boolean awakenUnhydratedHybridViews(List<AccessibilityWindowInfo> windows, int screenW, int screenH) {
        boolean poked = false;
        int minArea = (screenW * screenH) / 5;
        for (AccessibilityWindowInfo win : windows) {
            if (win.getType() != AccessibilityWindowInfo.TYPE_APPLICATION) continue;
            AccessibilityNodeInfo root = win.getRoot();
            if (root == null) continue;
            boolean windowAlmostEmpty = countNodesBounded(root, 9) <= 8;
            if (pokeHybridRec(root, 0, minArea, windowAlmostEmpty)) {
                poked = true;
            }
        }
        return poked;
    }

    private int countNodesBounded(AccessibilityNodeInfo node, int limit) {
        if (node == null || limit <= 0) return 0;
        int count = 1;
        int children = node.getChildCount();
        for (int i = 0; i < children && count < limit; i++) {
            count += countNodesBounded(node.getChild(i), limit - count);
        }
        return count;
    }

    private boolean pokeHybridRec(AccessibilityNodeInfo node, int depth, int minArea, boolean windowAlmostEmpty) {
        if (depth > 7 || node == null) return false;
        String cls = node.getClassName() != null ? node.getClassName().toString() : "";
        int childCount = node.getChildCount();

        boolean isWebOrFlutterClass = cls.contains("WebView")
                || cls.contains("Flutter")
                || cls.contains("XWalk")
                || cls.contains("uc.webview")
                || cls.contains("smtt.webkit");

        Rect b = new Rect();
        node.getBoundsInScreen(b);
        int area = Math.max(0, b.width()) * Math.max(0, b.height());

        // Catch both empty WebView/FlutterView (childCount == 0) AND Chromium WebView whose single
        // rootWebArea child (getChild(0)) has not yet populated its HTML AXTree children!
        boolean isUnhydratedWebRoot = false;
        if (isWebOrFlutterClass && childCount == 1) {
            AccessibilityNodeInfo firstChild = node.getChild(0);
            if (firstChild != null && firstChild.getChildCount() == 0) {
                isUnhydratedWebRoot = true;
                firstChild.refresh();
                firstChild.performAction(AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS);
                firstChild.performAction(AccessibilityNodeInfo.ACTION_CLEAR_ACCESSIBILITY_FOCUS);
            }
        }

        // Only treat an anonymous full-screen android.view.View as an unhydrated Flutter surface
        // when the entire window is sparse (<= 8 nodes), avoiding false triggers on OEM backdrop views!
        boolean isLikelyUnhydratedSurface = windowAlmostEmpty
                && depth <= 3
                && "android.view.View".equals(cls)
                && childCount == 0
                && area >= minArea;

        String pkg = node.getPackageName() != null ? node.getPackageName().toString() : "";
        boolean isBrowserPkg = pkg.contains("browser") || pkg.contains("webview") || pkg.contains("chrome") || pkg.contains("quark") || pkg.contains("UCMobile");
        boolean isBrowserBlankCanvas = isBrowserPkg
                && depth >= 2 && depth <= 7
                && childCount == 0
                && area >= (minArea * 2)
                && (cls.endsWith("FrameLayout") || cls.endsWith("RelativeLayout") || cls.endsWith("View"));

        if ((isWebOrFlutterClass && childCount == 0) || isUnhydratedWebRoot || isLikelyUnhydratedSurface || isBrowserBlankCanvas) {
            node.refresh();
            node.performAction(AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS);
            node.performAction(AccessibilityNodeInfo.ACTION_CLEAR_ACCESSIBILITY_FOCUS);
            return true;
        }

        boolean any = false;
        for (int i = 0; i < childCount; i++) {
            AccessibilityNodeInfo c = node.getChild(i);
            if (c != null) {
                if (pokeHybridRec(c, depth + 1, minArea, windowAlmostEmpty)) {
                    any = true;
                }
            }
        }
        return any;
    }

    private void serializeNode(AccessibilityNodeInfo node, JsonWriter jw, int depth) {
        int id = nextRawId++;
        liveNodes.put(id, node);

        Rect b = new Rect();
        node.getBoundsInScreen(b);
        String[] webExtras = CompatBridge.extractWebExtras(node);
        String chromeRole = webExtras[0];
        String targetUrl = webExtras[1];
        String htmlTag = webExtras[2];
        String extraHint = webExtras[3];

        String hint = Build.VERSION.SDK_INT >= 26 ? cs(node.getHintText()) : "";
        if (hint.isEmpty() && !extraHint.isEmpty()) {
            hint = extraHint;
        }

        jw.beginObj();
        jw.kv("n", id);
        jw.kv("cls", shortClassName(node.getClassName()));
        jw.kv("res", stripPackagePrefix(node.getViewIdResourceName()));
        jw.kv("uid", CompatBridge.getUniqueId(node));
        jw.kv("txt", cs(node.getText()));
        jw.kv("desc", cs(node.getContentDescription()));
        jw.kv("hint", hint);
        jw.kv("state", CompatBridge.getStateDescription(node));
        jw.kv("supp", CompatBridge.getSupplementalDescription(node));
        jw.kv("ctitle", CompatBridge.getContainerTitle(node));
        jw.kv("crole", chromeRole);
        jw.kv("url", targetUrl);
        jw.kv("tag", htmlTag);

        jw.kvTrue("virt", CompatBridge.isVirtualNode(node));
        jw.kvTrue("clk", node.isClickable());
        jw.kvTrue("lclk", node.isLongClickable());
        jw.kvTrue("scr", node.isScrollable());
        jw.kvTrue("edt", node.isEditable());
        jw.kvTrue("foc", node.isFocused());
        jw.kvTrue("sel", node.isSelected());
        jw.kvTrue("chkAble", node.isCheckable());
        if (!node.isEnabled()) {
            jw.kv("ena", false);
        }

        int checkedState = CompatBridge.getCheckedState(node);
        if (checkedState > 0) {
            jw.kv("chk", checkedState);
        }
        int expandedState = CompatBridge.getExpandedState(node);
        if (expandedState > 0) {
            jw.kv("exp", expandedState);
        }
        jw.kvTrue("req", CompatBridge.isFieldRequired(node));
        jw.kvTrue("sens", CompatBridge.isDataSensitive(node));
        jw.kvTrue("pwd", node.isPassword());

        jw.intArr4("b", b.left, b.top, b.right, b.bottom);

        if (depth < 64) {
            int childCount = node.getChildCount();
            if (childCount > 0) {
                List<AccessibilityNodeInfo> visibleChildren = new ArrayList<>(childCount);
                for (int i = 0; i < childCount; i++) {
                    AccessibilityNodeInfo child = node.getChild(i);
                    if (child == null) continue;
                    if (child.isVisibleToUser()) {
                        visibleChildren.add(child);
                    }
                }
                if (!visibleChildren.isEmpty()) {
                    jw.key("c").beginArr();
                    for (AccessibilityNodeInfo child : visibleChildren) {
                        serializeNode(child, jw, depth + 1);
                        jw.comma();
                    }
                    jw.endArr().comma();
                }
            }
        }
        jw.endObj();
    }

    private static String cs(CharSequence s) {
        return s != null ? s.toString().trim() : "";
    }

    private static String shortClassName(CharSequence cls) {
        if (cls == null) return "";
        String s = cls.toString();
        if (s.startsWith("android.widget.")) return s.substring(15);
        if (s.startsWith("android.view.")) return s.substring(13);
        return s;
    }

    private static String stripPackagePrefix(String resId) {
        if (resId == null || resId.isEmpty()) return "";
        int slash = resId.indexOf(":id/");
        return slash >= 0 ? resId.substring(slash + 4) : resId;
    }

    private static String windowTypeToString(int type) {
        switch (type) {
            case AccessibilityWindowInfo.TYPE_APPLICATION: return "APP";
            case AccessibilityWindowInfo.TYPE_INPUT_METHOD: return "IME";
            case AccessibilityWindowInfo.TYPE_SYSTEM: return "SYS";
            case AccessibilityWindowInfo.TYPE_ACCESSIBILITY_OVERLAY: return "OVERLAY";
            case AccessibilityWindowInfo.TYPE_SPLIT_SCREEN_DIVIDER: return "SPLIT";
            default: return "WIN_" + type;
        }
    }
}

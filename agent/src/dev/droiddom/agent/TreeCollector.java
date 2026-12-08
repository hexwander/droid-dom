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
 * Multi-window semantic tree collector with monotonic snapshot epochs, non-mutating readOnly X-Ray mode,
 * recursion depth capping (<= 52 so JSON nesting stays well below serde_json's 128 limit),
 * and automatic lazy-hydration awakening for Flutter / WebView / XWeb containers.
 */
public final class TreeCollector {
    public static final int MAX_RECURSION_DEPTH = 52;

    public static final class LiveNode {
        public final AccessibilityNodeInfo node;
        public final int displayId;
        public final int snapshotDisplayId;

        public LiveNode(AccessibilityNodeInfo node, int displayId) {
            this(node, displayId, displayId);
        }

        public LiveNode(AccessibilityNodeInfo node, int displayId, int snapshotDisplayId) {
            this.node = node;
            this.displayId = displayId;
            this.snapshotDisplayId = snapshotDisplayId;
        }
    }

    private final CompatBridge bridge;
    private final SparseArray<LiveNode> liveNodes = new SparseArray<>(1024);
    private int nextRawId = 1;
    private int hydratedContainersCount = 0;
    private volatile long snapshotEpoch = initialEpochBase();
    private volatile int lastSnapshotDisplayId = -1;

    public TreeCollector(CompatBridge bridge) {
        this.bridge = bridge;
    }

    @SuppressWarnings("deprecation")
    static void safeRecycle(AccessibilityNodeInfo node) {
        if (node != null && Build.VERSION.SDK_INT < 33) {
            try {
                node.recycle();
            } catch (Throwable ignored) {}
        }
    }

    @SuppressWarnings("deprecation")
    static void safeRecycleWindow(AccessibilityWindowInfo win) {
        if (win != null && Build.VERSION.SDK_INT < 33) {
            try {
                win.recycle();
            } catch (Throwable ignored) {}
        }
    }

    static void safeRecycleWindows(List<AccessibilityWindowInfo> windows) {
        if (windows != null && Build.VERSION.SDK_INT < 33) {
            for (AccessibilityWindowInfo w : windows) {
                safeRecycleWindow(w);
            }
        }
    }

    /**
     * Generates an instance-unique positive non-zero epoch base so that after an idle daemon exit
     * and respawn, new snapshot epochs never restart at 1 and collide with stale cached refs.
     * Kept within 52 bits (< JS Number.MAX_SAFE_INTEGER and positive signed 64-bit long).
     */
    private static long initialEpochBase() {
        long timePart = (System.currentTimeMillis() & 0xFFFFFFFFL) << 20;
        long pidPart = (Process.myPid() & 0xFFL) << 12;
        long base = timePart | pidPart;
        if (base <= 0L) {
            base = (1L << 20) | pidPart;
        }
        return base;
    }

    public long getSnapshotEpoch() {
        return this.snapshotEpoch;
    }

    public long getEpoch() {
        return this.snapshotEpoch;
    }

    public int getLastSnapshotDisplayId() {
        return this.lastSnapshotDisplayId;
    }

    public synchronized boolean isDisplayCurrent(LiveNode liveNode) {
        if (liveNode == null) return false;
        if (this.lastSnapshotDisplayId >= 0 && liveNode.snapshotDisplayId >= 0
                && this.lastSnapshotDisplayId != liveNode.snapshotDisplayId) {
            return false;
        }
        return liveNode.displayId < 0 || bridge.hasDisplay(liveNode.displayId);
    }

    public synchronized void clearLiveNodes() {
        if (Build.VERSION.SDK_INT < 33) {
            for (int i = 0; i < liveNodes.size(); i++) {
                LiveNode ln = liveNodes.valueAt(i);
                if (ln != null) {
                    safeRecycle(ln.node);
                }
            }
        }
        liveNodes.clear();
        nextRawId = 1;
        hydratedContainersCount = 0;
    }

    public synchronized AccessibilityNodeInfo getNode(int rawId) {
        LiveNode ln = liveNodes.get(rawId);
        return ln != null ? ln.node : null;
    }

    /**
     * Acquires a LiveNode for an action outside synchronized(collector).
     * Always returns an isolated defensive copy:
     * - API 33+: new AccessibilityNodeInfo(entry.node) so concurrent node.refresh() never mutates cached nodes
     * - API < 33: AccessibilityNodeInfo.obtain(entry.node) so concurrent clearLiveNodes() recycling never invalidates actions
     * Caller MUST pass the returned LiveNode to releaseAcquiredNode(...) in a finally block.
     */
    @SuppressWarnings("deprecation")
    public synchronized LiveNode acquireLiveNode(int rawId) {
        LiveNode entry = liveNodes.get(rawId);
        if (entry == null || entry.node == null) return null;
        if (Build.VERSION.SDK_INT >= 33) {
            try {
                return new LiveNode(
                        new AccessibilityNodeInfo(entry.node),
                        entry.displayId,
                        entry.snapshotDisplayId
                );
            } catch (Throwable ignored) {
                return null;
            }
        }
        try {
            return new LiveNode(
                    AccessibilityNodeInfo.obtain(entry.node),
                    entry.displayId,
                    entry.snapshotDisplayId
            );
        } catch (Throwable ignored) {
            return null;
        }
    }

    public static void releaseAcquiredNode(LiveNode ln) {
        if (ln != null) {
            safeRecycle(ln.node);
        }
    }

    public synchronized String captureSnapshotJson(int requestedDisplayId, boolean wakeIfNeeded) {
        return collectSnapshotJson(requestedDisplayId, wakeIfNeeded, false);
    }

    public synchronized String collectSnapshotJson(int requestedDisplayId, boolean readOnly) {
        return collectSnapshotJson(requestedDisplayId, false, readOnly);
    }

    private static String displayNotFoundJson(int requestedDisplayId) {
        return new JsonWriter(128)
                .beginObj()
                .kv("ok", false)
                .kvAlways("err", "DISPLAY_NOT_FOUND")
                .kv("displayId", requestedDisplayId)
                .endObj()
                .toString();
    }

    public synchronized String collectSnapshotJson(int requestedDisplayId, boolean wakeIfNeeded, boolean readOnly) {
        long t0 = SystemClock.elapsedRealtimeNanos();

        // Fail strictly when an explicit displayId >= 0 is absent — never clear cache, wake, or fall back to global tree
        if (requestedDisplayId >= 0 && !bridge.hasDisplay(requestedDisplayId)) {
            return displayNotFoundJson(requestedDisplayId);
        }

        if (wakeIfNeeded && !readOnly) {
            // Routine snapshots preserve explicit Screen-Off Mirroring instead of lighting up the physical panel
            bridge.wakeAndDismissDetailed(true);
        }

        int displayId = bridge.resolveActiveDisplayId(requestedDisplayId);
        if (displayId < 0) {
            return displayNotFoundJson(requestedDisplayId);
        }

        long currentEpoch;
        int[] idCounter;
        int localHydratedCount = 0;

        if (!readOnly) {
            clearLiveNodes();
            currentEpoch = ++this.snapshotEpoch;
            this.lastSnapshotDisplayId = displayId;
            idCounter = new int[]{1};
        } else {
            // Read-only X-Ray scan: do NOT mutate liveNodes or increment snapshotEpoch!
            currentEpoch = this.snapshotEpoch;
            idCounter = new int[]{1};
        }

        int[] metrics = bridge.getDisplayMetrics(displayId);
        int screenW = metrics[0];
        int screenH = metrics[1];
        int rotation = metrics[2];
        int displayState = metrics[3];
        String screenState = CompatBridge.getScreenLockState(displayState);

        // Scope windows to the resolved displayId so multi-display bounds match screenW x screenH
        List<AccessibilityWindowInfo> windows = bridge.getInteractiveWindows(displayId, true);
        if (windows.isEmpty() && requestedDisplayId < 0) {
            windows = bridge.getInteractiveWindows(-1, false);
        }

        try {
            // Only poke unhydrated Flutter/WebView containers on mutating agent snapshots (skip on readOnly X-Ray)
            if (!readOnly && awakenUnhydratedHybridViews(windows, screenW, screenH)) {
                localHydratedCount++;
                this.hydratedContainersCount = localHydratedCount;
                // Poll up to 3 short VSync intervals (max ~66ms) until Dart SemanticsOwner / Chromium AXTree commits
                for (int attempt = 0; attempt < 3; attempt++) {
                    try {
                        Thread.sleep(22);
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        break;
                    }
                    safeRecycleWindows(windows);
                    windows = bridge.getInteractiveWindows(displayId, true);
                    if (windows.isEmpty() && requestedDisplayId < 0) {
                        windows = bridge.getInteractiveWindows(-1, false);
                    }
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

            boolean[] truncated = new boolean[]{false};

            JsonWriter jw = new JsonWriter(49152);
            jw.beginObj();
            jw.kv("ok", true);
            jw.kv("epoch", currentEpoch);
            jw.kv("sdk", Build.VERSION.SDK_INT);
            jw.kv("uid", Process.myUid());
            jw.kv("displayId", displayId);
            jw.kv("displayState", displayState);
            jw.kv("screenState", screenState);
            jw.kv("screenW", screenW);
            jw.kv("screenH", screenH);
            jw.kv("rotation", rotation);
            if (readOnly) {
                jw.kv("readOnly", true);
            }
            if (localHydratedCount > 0) {
                jw.kv("hydratedHybrid", localHydratedCount);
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
                    boolean rootOwnedBySerialize = false;
                    try {
                        int winDisp = CompatBridge.getWindowDisplayId(win);
                        int nodeDisp = winDisp >= 0 ? winDisp : displayId;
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
                        rootOwnedBySerialize = true;
                        serializeNode(root, nodeDisp, displayId, jw, 0, readOnly, idCounter, truncated);
                        jw.comma();
                        jw.endObj().comma();
                    } finally {
                        if (!rootOwnedBySerialize) {
                            safeRecycle(root);
                        }
                    }
                }
            } else if (requestedDisplayId < 0) {
                // Only fall back to global active window when no explicit displayId was requested
                AccessibilityNodeInfo root = bridge.getUiAutomation().getRootInActiveWindow();
                if (root != null) {
                    boolean rootOwnedBySerialize = false;
                    try {
                        int rootDisp = displayId;
                        AccessibilityWindowInfo rw = null;
                        try {
                            rw = root.getWindow();
                            int wd = CompatBridge.getWindowDisplayId(rw);
                            if (wd >= 0) rootDisp = wd;
                        } catch (Throwable ignored) {
                        } finally {
                            safeRecycleWindow(rw);
                        }
                        jw.beginObj();
                        jw.kv("id", root.getWindowId());
                        jw.kv("layer", 0);
                        jw.kv("type", "APP");
                        jw.kv("pkg", root.getPackageName() != null ? root.getPackageName().toString() : "");
                        jw.kvTrue("active", true);
                        jw.intArr4("bounds", 0, 0, screenW, screenH);
                        jw.key("root");
                        rootOwnedBySerialize = true;
                        serializeNode(root, rootDisp, displayId, jw, 0, readOnly, idCounter, truncated);
                        jw.comma();
                        jw.endObj().comma();
                    } finally {
                        if (!rootOwnedBySerialize) {
                            safeRecycle(root);
                        }
                    }
                }
            }

            jw.endArr().comma();
            if (!readOnly) {
                this.nextRawId = idCounter[0];
            }
            long elapsedUs = (SystemClock.elapsedRealtimeNanos() - t0) / 1000L;
            jw.kv("trunc", truncated[0]);
            jw.kv("agentLatencyUs", elapsedUs);
            jw.kv("rawNodeCount", idCounter[0] - 1);
            jw.endObj();
            return jw.toString();
        } finally {
            safeRecycleWindows(windows);
        }
    }

    /**
     * Scans shallow levels (depth <= 7) for unhydrated FlutterView / WebView / XWeb containers
     * that lazily initialize their AccessibilityNodeProvider on first focus/refresh request.
     */
    private boolean awakenUnhydratedHybridViews(List<AccessibilityWindowInfo> windows, int screenW, int screenH) {
        boolean poked = false;
        int minArea = (screenW * screenH) / 5;
        for (AccessibilityWindowInfo win : windows) {
            if (win.getType() != AccessibilityWindowInfo.TYPE_APPLICATION) continue;
            AccessibilityNodeInfo root = win.getRoot();
            if (root == null) continue;
            try {
                boolean windowAlmostEmpty = countNodesBounded(root, 9) <= 8;
                if (pokeHybridRec(root, 0, minArea, windowAlmostEmpty)) {
                    poked = true;
                }
            } finally {
                safeRecycle(root);
            }
        }
        return poked;
    }

    private int countNodesBounded(AccessibilityNodeInfo node, int limit) {
        if (node == null || limit <= 0) return 0;
        int count = 1;
        int children = node.getChildCount();
        for (int i = 0; i < children && count < limit; i++) {
            AccessibilityNodeInfo child = node.getChild(i);
            if (child != null) {
                try {
                    count += countNodesBounded(child, limit - count);
                } finally {
                    safeRecycle(child);
                }
            }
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
            if (firstChild != null) {
                try {
                    if (firstChild.getChildCount() == 0) {
                        isUnhydratedWebRoot = true;
                        firstChild.refresh();
                        firstChild.performAction(AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS);
                        firstChild.performAction(AccessibilityNodeInfo.ACTION_CLEAR_ACCESSIBILITY_FOCUS);
                    }
                } finally {
                    safeRecycle(firstChild);
                }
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
                try {
                    if (pokeHybridRec(c, depth + 1, minArea, windowAlmostEmpty)) {
                        any = true;
                    }
                } finally {
                    safeRecycle(c);
                }
            }
        }
        return any;
    }

    private void serializeNode(
            AccessibilityNodeInfo node,
            int displayId,
            int snapshotDisplayId,
            JsonWriter jw,
            int depth,
            boolean readOnly,
            int[] idCounter,
            boolean[] truncated
    ) {
        boolean storedInLiveNodes = false;
        try {
            int id = idCounter[0]++;
            if (!readOnly) {
                liveNodes.put(id, new LiveNode(node, displayId, snapshotDisplayId));
                storedInLiveNodes = true;
            }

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

            int childCount = node.getChildCount();
            if (childCount > 0) {
                if (depth >= MAX_RECURSION_DEPTH) {
                    truncated[0] = true;
                } else {
                    List<AccessibilityNodeInfo> visibleChildren = new ArrayList<>(childCount);
                    int serializedCount = 0;
                    try {
                        for (int i = 0; i < childCount; i++) {
                            AccessibilityNodeInfo child = node.getChild(i);
                            if (child == null) continue;
                            boolean kept = false;
                            try {
                                if (child.isVisibleToUser()) {
                                    visibleChildren.add(child);
                                    kept = true;
                                }
                            } finally {
                                if (!kept) {
                                    safeRecycle(child);
                                }
                            }
                        }
                        if (!visibleChildren.isEmpty()) {
                            jw.key("c").beginArr();
                            for (int idx = 0; idx < visibleChildren.size(); idx++) {
                                AccessibilityNodeInfo child = visibleChildren.get(idx);
                                serializedCount = idx + 1;
                                serializeNode(child, displayId, snapshotDisplayId, jw, depth + 1, readOnly, idCounter, truncated);
                                jw.comma();
                            }
                            jw.endArr().comma();
                        }
                    } finally {
                        // Recycle any collected child nodes not yet handed off to serializeNode(...)
                        for (int j = serializedCount; j < visibleChildren.size(); j++) {
                            safeRecycle(visibleChildren.get(j));
                        }
                    }
                }
            }
            jw.endObj();
        } finally {
            if (readOnly || !storedInLiveNodes) {
                safeRecycle(node);
            }
        }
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

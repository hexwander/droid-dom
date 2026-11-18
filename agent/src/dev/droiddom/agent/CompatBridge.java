package dev.droiddom.agent;

import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.UiAutomation;
import android.content.ClipData;
import android.graphics.Bitmap;
import android.graphics.Point;
import android.graphics.Rect;
import android.os.Build;
import android.os.Bundle;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.Process;
import android.os.SystemClock;
import android.util.Base64;
import android.util.SparseArray;
import android.view.Display;
import android.view.InputDevice;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;

import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.io.FileReader;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Self-adapting reflection & hidden-API compatibility bridge for Android 10..17+ (API 29..37+).
 * Includes Chromium/WebView AXTree Bundle extras, Flutter Semantics virtual node detection,
 * multi-display foldable discovery, and OEM ROM property diagnostics.
 */
public final class CompatBridge {
    public static final int FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES = 1;
    public static final int FLAG_NOT_ACCESSIBILITY_TOOL = 4;
    private static final int FLAG_REQUEST_ENHANCED_WEB_ACCESSIBILITY = 8;

    private static Method mGetSupplementalDesc;
    private static Method mGetStateDesc;
    private static Method mGetContainerTitle;
    private static Method mGetUniqueId;
    private static Method mGetCheckedInt;
    private static Method mGetExpandedState;
    private static Method mIsFieldRequired;
    private static Method mIsDataSensitive;
    private static Method mGetWindowsOnAllDisplays;
    private static Method mClearCache;
    private static Method mSysPropGet;
    private static Field fSourceNodeId;
    private static Object sWindowManager;
    private static Method mIsKeyguardLocked;
    private static Method mIsKeyguardSecure;
    private static Object sPowerManager;
    private static Method mIsInteractive;
    private static Object sTrustManager;
    private static Method mIsDeviceLocked;

    static {
        try {
            mGetStateDesc = AccessibilityNodeInfo.class.getMethod("getStateDescription");
        } catch (Throwable ignored) {}
        try {
            mGetSupplementalDesc = AccessibilityNodeInfo.class.getMethod("getSupplementalDescription");
        } catch (Throwable ignored) {}
        try {
            mGetContainerTitle = AccessibilityNodeInfo.class.getMethod("getContainerTitle");
        } catch (Throwable ignored) {}
        try {
            mGetUniqueId = AccessibilityNodeInfo.class.getMethod("getUniqueId");
        } catch (Throwable ignored) {}
        try {
            mGetCheckedInt = AccessibilityNodeInfo.class.getMethod("getChecked");
        } catch (Throwable ignored) {}
        try {
            mGetExpandedState = AccessibilityNodeInfo.class.getMethod("getExpandedState");
        } catch (Throwable ignored) {}
        try {
            mIsFieldRequired = AccessibilityNodeInfo.class.getMethod("isFieldRequired");
        } catch (Throwable ignored) {}
        try {
            mIsDataSensitive = AccessibilityNodeInfo.class.getMethod("isAccessibilityDataSensitive");
        } catch (Throwable ignored) {}
        try {
            mGetWindowsOnAllDisplays = UiAutomation.class.getMethod("getWindowsOnAllDisplays");
        } catch (Throwable ignored) {}
        try {
            mClearCache = UiAutomation.class.getMethod("clearCache");
        } catch (Throwable ignored) {}
        try {
            Class<?> spCls = Class.forName("android.os.SystemProperties");
            mSysPropGet = spCls.getMethod("get", String.class, String.class);
        } catch (Throwable ignored) {}
        try {
            fSourceNodeId = AccessibilityNodeInfo.class.getDeclaredField("mSourceNodeId");
            fSourceNodeId.setAccessible(true);
        } catch (Throwable ignored) {}
        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Method getSvc = smCls.getMethod("getService", String.class);

            Object wmBinder = getSvc.invoke(null, "window");
            if (wmBinder != null) {
                Class<?> iwmStub = Class.forName("android.view.IWindowManager$Stub");
                sWindowManager = iwmStub.getMethod("asInterface", android.os.IBinder.class).invoke(null, wmBinder);
                mIsKeyguardLocked = sWindowManager.getClass().getMethod("isKeyguardLocked");
                try {
                    mIsKeyguardSecure = sWindowManager.getClass().getMethod("isKeyguardSecure", int.class);
                } catch (Throwable ignored) {}
            }

            Object pmBinder = getSvc.invoke(null, "power");
            if (pmBinder != null) {
                Class<?> ipmStub = Class.forName("android.os.IPowerManager$Stub");
                sPowerManager = ipmStub.getMethod("asInterface", android.os.IBinder.class).invoke(null, pmBinder);
                mIsInteractive = sPowerManager.getClass().getMethod("isInteractive");
            }

            Object tmBinder = getSvc.invoke(null, "trust");
            if (tmBinder != null) {
                Class<?> itmStub = Class.forName("android.app.trust.ITrustManager$Stub");
                sTrustManager = itmStub.getMethod("asInterface", android.os.IBinder.class).invoke(null, tmBinder);
                mIsDeviceLocked = sTrustManager.getClass().getMethod("isDeviceLocked", int.class);
            }
        } catch (Throwable ignored) {}
    }

    public static final class WebViewEndpoint {
        public final String socketName;
        public final int pid;
        public final String pkg;

        public WebViewEndpoint(String socketName, int pid, String pkg) {
            this.socketName = socketName;
            this.pid = pid;
            this.pkg = pkg;
        }
    }

    private final HandlerThread handlerThread;
    private final UiAutomation uiAutomation;
    private final boolean nonToolMode;

    public CompatBridge(boolean nonToolMode) throws Exception {
        this.nonToolMode = nonToolMode;
        hardenDaemonProcess();

        if (Looper.getMainLooper() == null) {
            Looper.prepareMainLooper();
        }
        this.handlerThread = new HandlerThread("DroidDomBinderThread");
        this.handlerThread.start();

        Class<?> connCls = Class.forName("android.app.UiAutomationConnection");
        Class<?> iConnCls = Class.forName("android.app.IUiAutomationConnection");
        Object connInstance = connCls.getDeclaredConstructor().newInstance();

        Constructor<UiAutomation> ctor = UiAutomation.class.getDeclaredConstructor(Looper.class, iConnCls);
        ctor.setAccessible(true);
        this.uiAutomation = ctor.newInstance(this.handlerThread.getLooper(), connInstance);

        int connectFlags = FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES;
        if (nonToolMode) {
            connectFlags |= FLAG_NOT_ACCESSIBILITY_TOOL;
        }

        try {
            Method connectWithFlags = UiAutomation.class.getMethod("connect", int.class);
            connectWithFlags.invoke(this.uiAutomation, connectFlags);
        } catch (NoSuchMethodException e) {
            Method connectNoArgs = UiAutomation.class.getMethod("connect");
            connectNoArgs.invoke(this.uiAutomation);
        }

        configureServiceFlags();
    }

    /**
     * Prevents aggressive OEM process freezers (OriginOS pem, HyperOS powerkeeper, ColorOS hans)
     * from killing the resident daemon during long multi-device test runs when running as UID 0.
     */
    private static void hardenDaemonProcess() {
        if (Process.myUid() == 0) {
            try (FileOutputStream fos = new FileOutputStream("/proc/self/oom_score_adj")) {
                fos.write("-800\n".getBytes(StandardCharsets.UTF_8));
            } catch (Throwable ignored) {}
        }
    }

    @SuppressWarnings("deprecation")
    private void configureServiceFlags() {
        AccessibilityServiceInfo info = this.uiAutomation.getServiceInfo();
        if (info != null) {
            // Enable full multi-window + view IDs + enhanced WebView/XWeb AXTree + non-important containers
            info.eventTypes = AccessibilityEvent.TYPES_ALL_MASK;
            info.feedbackType = AccessibilityServiceInfo.FEEDBACK_ALL_MASK;
            info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
                    | AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS
                    | AccessibilityServiceInfo.FLAG_REPORT_VIEW_IDS
                    | FLAG_REQUEST_ENHANCED_WEB_ACCESSIBILITY;
            this.uiAutomation.setServiceInfo(info);
        }
    }

    public UiAutomation getUiAutomation() {
        return this.uiAutomation;
    }

    public boolean isNonToolMode() {
        return this.nonToolMode;
    }

    public void clearAccessibilityCache() {
        if (mClearCache != null) {
            try {
                mClearCache.invoke(this.uiAutomation);
            } catch (Throwable ignored) {}
        }
    }

    public void close() {
        try {
            Method disconnect = UiAutomation.class.getMethod("disconnect");
            disconnect.invoke(this.uiAutomation);
        } catch (Throwable ignored) {}
        this.handlerThread.quitSafely();
    }

    public int[] getDisplayIds() {
        try {
            Class<?> dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal");
            Object dmg = dmgCls.getMethod("getInstance").invoke(null);
            int[] ids = (int[]) dmgCls.getMethod("getDisplayIds").invoke(dmg);
            if (ids != null && ids.length > 0) return ids;
        } catch (Throwable ignored) {}
        return new int[]{0};
    }

    public int resolveActiveDisplayId(int requestedDisplayId) {
        if (requestedDisplayId >= 0) return requestedDisplayId;
        try {
            Class<?> dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal");
            Object dmg = dmgCls.getMethod("getInstance").invoke(null);
            Method getReal = dmgCls.getMethod("getRealDisplay", int.class);
            int[] ids = getDisplayIds();
            for (int id : ids) {
                Display d = (Display) getReal.invoke(dmg, id);
                if (d != null && d.getState() == Display.STATE_ON) {
                    return id;
                }
            }
        } catch (Throwable ignored) {}
        return 0;
    }

    public int[] getDisplayMetrics(int displayId) {
        int width = 1080;
        int height = 2400;
        int rotation = 0;
        int state = Display.STATE_UNKNOWN;
        try {
            Class<?> dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal");
            Object dmg = dmgCls.getMethod("getInstance").invoke(null);
            Display display = (Display) dmgCls.getMethod("getRealDisplay", int.class).invoke(dmg, displayId);
            if (display != null) {
                Point pt = new Point();
                display.getRealSize(pt);
                width = pt.x;
                height = pt.y;
                rotation = display.getRotation();
                state = display.getState();
            }
        } catch (Throwable ignored) {}
        return new int[]{width, height, rotation, state};
    }

    @SuppressWarnings("unchecked")
    public List<AccessibilityWindowInfo> getInteractiveWindows(int targetDisplayId) {
        clearAccessibilityCache();
        List<AccessibilityWindowInfo> result = new ArrayList<>();
        if (mGetWindowsOnAllDisplays != null) {
            try {
                Object raw = mGetWindowsOnAllDisplays.invoke(this.uiAutomation);
                if (raw instanceof SparseArray) {
                    SparseArray<List<AccessibilityWindowInfo>> perDisplay =
                            (SparseArray<List<AccessibilityWindowInfo>>) raw;
                    if (targetDisplayId >= 0) {
                        List<AccessibilityWindowInfo> list = perDisplay.get(targetDisplayId);
                        if (list != null) result.addAll(list);
                    } else {
                        for (int i = 0; i < perDisplay.size(); i++) {
                            List<AccessibilityWindowInfo> list = perDisplay.valueAt(i);
                            if (list != null) result.addAll(list);
                        }
                    }
                }
            } catch (Throwable ignored) {}
        }
        if (result.isEmpty()) {
            try {
                List<AccessibilityWindowInfo> list = this.uiAutomation.getWindows();
                if (list != null) result.addAll(list);
            } catch (Throwable ignored) {}
        }
        return result;
    }

    /**
     * Checks whether a node is a virtual accessibility node (Flutter SemanticsNode,
     * Jetpack Compose SemanticsNode, or Chromium WebContentsAccessibility AXNode).
     */
    public static boolean isVirtualNode(AccessibilityNodeInfo node) {
        if (fSourceNodeId == null) return false;
        try {
            long sourceId = fSourceNodeId.getLong(node);
            int virtualId = (int) (sourceId >> 32);
            // In AOSP AccessibilityNodeInfo, NO_ID / host view has virtualDescendantId == -1 (0xFFFFFFFF)
            return virtualId != -1 && virtualId != Integer.MAX_VALUE;
        } catch (Throwable t) {
            return false;
        }
    }

    /**
     * Extracts Chromium / Android System WebView / XWeb AXTree attributes stored in Bundle mExtras.
     * Returns [chromeRole, targetUrl, htmlTag, extraHint].
     */
    public static String[] extractWebExtras(AccessibilityNodeInfo node) {
        String role = "";
        String url = "";
        String tag = "";
        String hint = "";
        try {
            Bundle extras = node.getExtras();
            if (extras != null && !extras.isEmpty()) {
                role = safeBundleStr(extras, "AccessibilityNodeInfo.chromeRole");
                if (role.isEmpty()) {
                    role = safeBundleStr(extras, "AccessibilityNodeInfo.roleDescription");
                }
                url = safeBundleStr(extras, "AccessibilityNodeInfo.targetUrl");
                tag = safeBundleStr(extras, "AccessibilityNodeInfo.tag");
                if (tag.isEmpty()) {
                    tag = safeBundleStr(extras, "ACTION_ARGUMENT_HTML_ELEMENT_STRING");
                }
                hint = safeBundleStr(extras, "AccessibilityNodeInfo.hint");
            }
        } catch (Throwable ignored) {}
        return new String[]{role, url, tag, hint};
    }

    private static String safeBundleStr(Bundle b, String key) {
        try {
            CharSequence cs = b.getCharSequence(key);
            return cs != null ? cs.toString().trim() : "";
        } catch (Throwable t) {
            return "";
        }
    }

    public static String getStateDescription(AccessibilityNodeInfo node) {
        return invokeCharSeq(mGetStateDesc, node);
    }

    public static String getSupplementalDescription(AccessibilityNodeInfo node) {
        return invokeCharSeq(mGetSupplementalDesc, node);
    }

    public static String getContainerTitle(AccessibilityNodeInfo node) {
        return invokeCharSeq(mGetContainerTitle, node);
    }

    public static String getUniqueId(AccessibilityNodeInfo node) {
        if (mGetUniqueId == null) return "";
        try {
            Object r = mGetUniqueId.invoke(node);
            return r != null ? r.toString() : "";
        } catch (Throwable t) {
            return "";
        }
    }

    public static int getCheckedState(AccessibilityNodeInfo node) {
        if (mGetCheckedInt != null) {
            try {
                Object v = mGetCheckedInt.invoke(node);
                if (v instanceof Integer) return (Integer) v;
            } catch (Throwable ignored) {}
        }
        return node.isChecked() ? 1 : 0;
    }

    public static int getExpandedState(AccessibilityNodeInfo node) {
        if (mGetExpandedState != null) {
            try {
                Object v = mGetExpandedState.invoke(node);
                if (v instanceof Integer) return (Integer) v;
            } catch (Throwable ignored) {}
        }
        return 0;
    }

    public static boolean isFieldRequired(AccessibilityNodeInfo node) {
        if (mIsFieldRequired != null) {
            try {
                Object v = mIsFieldRequired.invoke(node);
                if (v instanceof Boolean) return (Boolean) v;
            } catch (Throwable ignored) {}
        }
        return false;
    }

    public static boolean isDataSensitive(AccessibilityNodeInfo node) {
        if (mIsDataSensitive != null) {
            try {
                Object v = mIsDataSensitive.invoke(node);
                if (v instanceof Boolean) return (Boolean) v;
            } catch (Throwable ignored) {}
        }
        return false;
    }

    private static String invokeCharSeq(Method m, AccessibilityNodeInfo node) {
        if (m == null) return "";
        try {
            Object cs = m.invoke(node);
            return cs != null ? cs.toString() : "";
        } catch (Throwable t) {
            return "";
        }
    }

    /**
     * Discovers live Chromium / System WebView / WeChat XWeb / Crosswalk DevTools Unix sockets,
     * resolving PIDs to Android package names via /proc/<pid>/cmdline when accessible.
     */
    public static List<WebViewEndpoint> discoverWebViewEndpoints() {
        Map<String, WebViewEndpoint> map = new LinkedHashMap<>();
        try (BufferedReader br = new BufferedReader(new FileReader("/proc/net/unix"))) {
            String line;
            while ((line = br.readLine()) != null) {
                int atIdx = line.indexOf('@');
                if (atIdx < 0) continue;
                String sock = line.substring(atIdx + 1).trim();
                if (sock.contains("devtools_remote") || sock.contains("xweb_devtools") || sock.contains("stetho_")) {
                    if (map.containsKey(sock)) continue;
                    int pid = extractTrailingPid(sock);
                    String pkg = pid > 0 ? readCmdlineForPid(pid) : inferPkgFromSocket(sock);
                    map.put(sock, new WebViewEndpoint(sock, pid, pkg));
                }
            }
        } catch (Throwable ignored) {}
        return new ArrayList<>(map.values());
    }

    private static int extractTrailingPid(String sock) {
        int lastUnderscore = sock.lastIndexOf('_');
        if (lastUnderscore >= 0 && lastUnderscore + 1 < sock.length()) {
            try {
                return Integer.parseInt(sock.substring(lastUnderscore + 1));
            } catch (NumberFormatException ignored) {}
        }
        return -1;
    }

    private static String readCmdlineForPid(int pid) {
        File f = new File("/proc/" + pid + "/cmdline");
        if (!f.canRead()) return "";
        try (BufferedReader br = new BufferedReader(new FileReader(f))) {
            String raw = br.readLine();
            if (raw == null) return "";
            int nul = raw.indexOf('\0');
            return (nul >= 0 ? raw.substring(0, nul) : raw).trim();
        } catch (Throwable t) {
            return "";
        }
    }

    private static String inferPkgFromSocket(String sock) {
        if ("chrome_devtools_remote".equals(sock)) return "com.android.chrome";
        return "";
    }

    public static String getSysProp(String key, String def) {
        if (mSysPropGet == null) return def;
        try {
            Object v = mSysPropGet.invoke(null, key, def);
            return v != null ? v.toString() : def;
        } catch (Throwable t) {
            return def;
        }
    }

    public static String detectRomFamily() {
        String oplus = getSysProp("ro.build.version.oplusrom", "");
        if (!oplus.isEmpty()) return "ColorOS/OxygenOS (" + oplus + ")";
        String miui = getSysProp("ro.mi.os.version.name", getSysProp("ro.miui.ui.version.name", ""));
        if (!miui.isEmpty()) return "Xiaomi HyperOS/MIUI (" + miui + ")";
        String vivo = getSysProp("ro.vivo.os.build.display.id", "");
        if (!vivo.isEmpty()) return "vivo OriginOS (" + vivo + ")";
        String magic = getSysProp("ro.build.version.magic", "");
        if (!magic.isEmpty()) return "Honor MagicOS (" + magic + ")";
        String oneui = getSysProp("ro.build.version.oneui", "");
        if (!oneui.isEmpty()) return "Samsung OneUI (" + oneui + ")";
        return "AOSP/" + Build.BRAND;
    }

    public static String getOemSecurityDiagnostics() {
        String miAdbInput = getSysProp("persist.security.adbinput", "-");
        String oplusMon = getSysProp("persist.sys.oppo.permission_monitor", "-");
        return "rom=" + detectRomFamily()
                + ",miui_adbinput=" + miAdbInput
                + ",oplus_perm_mon=" + oplusMon;
    }

    public boolean injectTap(float x, float y) {
        long now = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(now, now, MotionEvent.ACTION_DOWN, x, y, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        boolean ok1 = this.uiAutomation.injectInputEvent(down, true);
        down.recycle();

        long upTime = SystemClock.uptimeMillis();
        MotionEvent up = MotionEvent.obtain(now, upTime, MotionEvent.ACTION_UP, x, y, 0);
        up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        boolean ok2 = this.uiAutomation.injectInputEvent(up, true);
        up.recycle();
        return ok1 && ok2;
    }

    public boolean injectSwipe(float x1, float y1, float x2, float y2, int durationMs) {
        int steps = Math.max(4, durationMs / 12);
        long downTime = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, x1, y1, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        if (!this.uiAutomation.injectInputEvent(down, true)) {
            down.recycle();
            return false;
        }
        down.recycle();

        for (int i = 1; i <= steps; i++) {
            float t = (float) i / (float) steps;
            float eased = 1.0f - (1.0f - t) * (1.0f - t);
            float cx = x1 + (x2 - x1) * eased;
            float cy = y1 + (y2 - y1) * eased;
            try {
                Thread.sleep(Math.max(1, durationMs / steps));
            } catch (InterruptedException ignored) {}
            long evTime = SystemClock.uptimeMillis();
            MotionEvent move = MotionEvent.obtain(downTime, evTime, MotionEvent.ACTION_MOVE, cx, cy, 0);
            move.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            this.uiAutomation.injectInputEvent(move, false);
            move.recycle();
        }

        long upTime = SystemClock.uptimeMillis();
        MotionEvent up = MotionEvent.obtain(downTime, upTime, MotionEvent.ACTION_UP, x2, y2, 0);
        up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        boolean ok = this.uiAutomation.injectInputEvent(up, true);
        up.recycle();
        return ok;
    }

    public boolean injectKeyCode(int keyCode) {
        long now = SystemClock.uptimeMillis();
        KeyEvent down = new KeyEvent(now, now, KeyEvent.ACTION_DOWN, keyCode, 0, 0,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD);
        boolean ok1 = this.uiAutomation.injectInputEvent(down, true);
        KeyEvent up = new KeyEvent(now, SystemClock.uptimeMillis(), KeyEvent.ACTION_UP, keyCode, 0, 0,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD);
        boolean ok2 = this.uiAutomation.injectInputEvent(up, true);
        return ok1 && ok2;
    }

    /**
     * Supports Native EditText, Jetpack Compose BasicTextField, Flutter EditableText, and WebView <input>.
     * If direct ACTION_SET_TEXT returns false (common on unfocused Flutter/WebView virtual inputs),
     * clicks/focuses the element first to materialize the InputConnection, waits 35ms, and retries.
     */
    public boolean setNodeTextSmart(AccessibilityNodeInfo node, String text) {
        Bundle args = new Bundle();
        args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text);
        node.performAction(AccessibilityNodeInfo.ACTION_FOCUS);
        if (node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)) {
            return true;
        }
        // Fallback for Flutter TextInputPlugin & Chromium WebView inputs that require active focus first
        if (!node.performAction(AccessibilityNodeInfo.ACTION_CLICK)) {
            Rect r = new Rect();
            node.getBoundsInScreen(r);
            injectTap(r.exactCenterX(), r.exactCenterY());
        }
        try {
            Thread.sleep(45);
        } catch (InterruptedException ignored) {}
        node.refresh();
        return node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
    }

    public static boolean isScreenInteractive() {
        if (sPowerManager != null && mIsInteractive != null) {
            try {
                Object v = mIsInteractive.invoke(sPowerManager);
                if (v instanceof Boolean) return (Boolean) v;
            } catch (Throwable ignored) {}
        }
        return true;
    }

    public static boolean isKeyguardLocked() {
        if (sWindowManager != null && mIsKeyguardLocked != null) {
            try {
                Object v = mIsKeyguardLocked.invoke(sWindowManager);
                if (v instanceof Boolean) return (Boolean) v;
            } catch (Throwable ignored) {}
        }
        return false;
    }

    public static boolean isDeviceSecureLocked() {
        if (sTrustManager != null && mIsDeviceLocked != null) {
            try {
                Object v = mIsDeviceLocked.invoke(sTrustManager, 0);
                if (v instanceof Boolean && (Boolean) v) return true;
            } catch (Throwable ignored) {}
        }
        if (sWindowManager != null && mIsKeyguardSecure != null && isKeyguardLocked()) {
            try {
                Object v = mIsKeyguardSecure.invoke(sWindowManager, 0);
                if (v instanceof Boolean) return (Boolean) v;
            } catch (Throwable ignored) {}
        }
        return false;
    }

    /**
     * Returns one of: AWAKE_UNLOCKED, LOCKED_PIN, LOCKED_SWIPE, SCREEN_DOZING_OR_OFF
     */
    public static String getScreenLockState(int displayState) {
        boolean interactive = isScreenInteractive() && displayState == Display.STATE_ON;
        boolean kgLocked = isKeyguardLocked();
        boolean secLocked = isDeviceSecureLocked();

        if (!interactive) {
            return secLocked ? "SCREEN_OFF_LOCKED_PIN" : "SCREEN_DOZING_OR_OFF";
        }
        if (kgLocked) {
            return secLocked ? "LOCKED_PIN" : "LOCKED_SWIPE";
        }
        return "AWAKE_UNLOCKED";
    }

    /**
     * Wakes the display if off/dozing and dismisses non-PIN swipe keyguard.
     */
    public String wakeAndDismissIfPossible() {
        if (!isScreenInteractive()) {
            injectKeyCode(224); // KEYCODE_WAKEUP
            try {
                Thread.sleep(120);
            } catch (InterruptedException ignored) {}
        }
        if (isKeyguardLocked() && !isDeviceSecureLocked()) {
            try {
                java.lang.Process p = Runtime.getRuntime().exec(new String[]{"wm", "dismiss-keyguard"});
                p.waitFor();
            } catch (Throwable ignored) {}
        }
        // Wait up to 400ms for OEM lockscreen fade-out animation to expose TYPE_APPLICATION window
        for (int i = 0; i < 6; i++) {
            List<AccessibilityWindowInfo> wins = getInteractiveWindows(-1);
            boolean hasAppWin = false;
            for (AccessibilityWindowInfo w : wins) {
                if (w.getType() == AccessibilityWindowInfo.TYPE_APPLICATION) {
                    hasAppWin = true;
                    break;
                }
            }
            if (hasAppWin) break;
            try {
                Thread.sleep(65);
            } catch (InterruptedException ignored) {}
        }
        int activeDisp = resolveActiveDisplayId(-1);
        int[] m = getDisplayMetrics(activeDisp);
        return getScreenLockState(m[3]);
    }

    /**
     * Captures an instant in-memory SurfaceFlinger screenshot via UiAutomation.takeScreenshot(),
     * downscaling to `maxWidth` (if > 0) and encoding as JPEG/PNG Base64 (~35-55ms total!).
     */
    public String captureScreenshotJson(int maxWidth, int quality, boolean usePng) {
        Bitmap raw = null;
        Bitmap soft = null;
        Bitmap scaled = null;
        try {
            raw = this.uiAutomation.takeScreenshot();
            if (raw == null) {
                return "{\"ok\":false,\"error\":\"UiAutomation.takeScreenshot returned null (secure window FLAG_SECURE or screen off)\"}";
            }
            int origW = raw.getWidth();
            int origH = raw.getHeight();

            Bitmap work = raw;
            if (Build.VERSION.SDK_INT >= 26 && raw.getConfig() == Bitmap.Config.HARDWARE) {
                soft = raw.copy(Bitmap.Config.ARGB_8888, false);
                if (soft != null) work = soft;
            }

            if (maxWidth > 0 && origW > maxWidth) {
                int targetH = Math.max(1, Math.round(((float) origH * (float) maxWidth) / (float) origW));
                scaled = Bitmap.createScaledBitmap(work, maxWidth, targetH, true);
                work = scaled;
            }

            int outW = work.getWidth();
            int outH = work.getHeight();
            ByteArrayOutputStream bos = new ByteArrayOutputStream(65536);
            Bitmap.CompressFormat fmt = usePng ? Bitmap.CompressFormat.PNG : Bitmap.CompressFormat.JPEG;
            int q = Math.max(30, Math.min(100, quality));
            work.compress(fmt, q, bos);
            String b64 = Base64.encodeToString(bos.toByteArray(), Base64.NO_WRAP);

            JsonWriter jw = new JsonWriter(b64.length() + 256);
            jw.beginObj()
                    .kv("ok", true)
                    .kv("origW", origW)
                    .kv("origH", origH)
                    .kv("w", outW)
                    .kv("h", outH)
                    .kv("mime", usePng ? "image/png" : "image/jpeg")
                    .kvAlways("data", b64)
                    .endObj();
            return jw.toString();
        } catch (Throwable t) {
            return new JsonWriter(160)
                    .beginObj()
                    .kv("ok", false)
                    .kvAlways("error", t.getClass().getSimpleName() + ": " + t.getMessage())
                    .endObj()
                    .toString();
        } finally {
            if (scaled != null && scaled != soft && scaled != raw) scaled.recycle();
            if (soft != null && soft != raw) soft.recycle();
            if (raw != null) raw.recycle();
        }
    }

    /**
     * Reads primary clipboard text directly via Binder IClipboard across Android 10..17+.
     */
    public static String getClipboardText() {
        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Object binder = smCls.getMethod("getService", String.class).invoke(null, "clipboard");
            if (binder == null) return "";
            Class<?> stubCls = Class.forName("android.content.IClipboard$Stub");
            Object icb = stubCls.getMethod("asInterface", android.os.IBinder.class).invoke(null, binder);
            if (Process.myUid() != 2000) {
                return "";
            }
            try {
                Runtime.getRuntime().exec(new String[]{"appops", "set", "com.android.shell", "READ_CLIPBOARD", "allow"}).waitFor();
            } catch (Throwable ignored) {}

            ClipData clip = null;
            for (Method m : icb.getClass().getMethods()) {
                if (!"getPrimaryClip".equals(m.getName())) continue;
                Class<?>[] p = m.getParameterTypes();
                Object[] callArgs = buildDynamicBinderArgs(p, null, "com.android.shell");
                if (callArgs == null) continue;
                try {
                    clip = (ClipData) m.invoke(icb, callArgs);
                    if (clip != null) break;
                } catch (Throwable ignored) {}
            }
            if (clip != null && clip.getItemCount() > 0) {
                CharSequence cs = clip.getItemAt(0).getText();
                return cs != null ? cs.toString() : "";
            }
        } catch (Throwable ignored) {}
        return "";
    }

    /**
     * Writes UTF-8 text directly to Android system clipboard via Binder IClipboard across Android 10..17+.
     */
    public static boolean setClipboardText(String text) {
        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Object binder = smCls.getMethod("getService", String.class).invoke(null, "clipboard");
            if (binder == null) return false;
            Class<?> stubCls = Class.forName("android.content.IClipboard$Stub");
            Object icb = stubCls.getMethod("asInterface", android.os.IBinder.class).invoke(null, binder);
            String[] candidatePkgs = Process.myUid() == 0
                    ? new String[]{"root", "com.android.shell"}
                    : new String[]{"com.android.shell"};
            ClipData clip = ClipData.newPlainText("droiddom", text);

            for (String pkg : candidatePkgs) {
                for (Method m : icb.getClass().getMethods()) {
                    if (!"setPrimaryClip".equals(m.getName())) continue;
                    Class<?>[] p = m.getParameterTypes();
                    Object[] callArgs = buildDynamicBinderArgs(p, clip, pkg);
                    if (callArgs == null) continue;
                    try {
                        m.invoke(icb, callArgs);
                        return true;
                    } catch (Throwable ignored) {}
                }
            }
        } catch (Throwable ignored) {}
        return false;
    }

    private static Object[] buildDynamicBinderArgs(Class<?>[] paramTypes, ClipData clip, String callingPkg) {
        Object[] args = new Object[paramTypes.length];
        boolean usedPkg = false;
        for (int i = 0; i < paramTypes.length; i++) {
            Class<?> t = paramTypes[i];
            if (t == ClipData.class) {
                if (clip == null) return null;
                args[i] = clip;
            } else if (t == String.class) {
                if (!usedPkg) {
                    args[i] = callingPkg;
                    usedPkg = true;
                } else {
                    args[i] = null; // attributionTag / source
                }
            } else if (t == int.class) {
                args[i] = 0; // userId=0, deviceId=0 (DEVICE_ID_DEFAULT)
            } else if (t == boolean.class) {
                args[i] = false;
            } else if (t == long.class) {
                args[i] = 0L;
            } else {
                return null;
            }
        }
        return args;
    }

    public static String getCapabilitySummary() {
        return "sdk=" + Build.VERSION.SDK_INT
                + ",release=" + Build.VERSION.RELEASE
                + ",stateDesc=" + (mGetStateDesc != null)
                + ",suppDesc=" + (mGetSupplementalDesc != null)
                + ",checkedTriState=" + (mGetCheckedInt != null)
                + ",expandedState=" + (mGetExpandedState != null)
                + ",fieldRequired=" + (mIsFieldRequired != null)
                + ",dataSensitive=" + (mIsDataSensitive != null)
                + ",virtualNodeId=" + (fSourceNodeId != null)
                + ",multiDisplay=" + (mGetWindowsOnAllDisplays != null);
    }
}

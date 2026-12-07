package dev.droiddom.agent;

import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.UiAutomation;
import android.content.ClipData;
import android.graphics.Bitmap;
import android.graphics.Point;
import android.graphics.Rect;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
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
import java.io.InputStreamReader;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;

/**
 * Self-adapting reflection & hidden-API compatibility bridge for Android 10..17+ (API 29..37+).
 * Includes live IDisplayManager metrics, Chromium/WebView AXTree Bundle extras,
 * Flutter Semantics virtual node detection, multi-display foldable discovery,
 * touch/long-press/swipe injection, and OEM ROM property diagnostics.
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
    private static Method mMotionEventSetDisplayId;
    private static Field fSourceNodeId;

    private static Object sWindowManager;
    private static Method mIsKeyguardLocked;
    private static Method mIsKeyguardSecure;
    private static Object sPowerManager;
    private static Method mIsInteractive;
    private static Object sTrustManager;
    private static Method mIsDeviceLocked;

    // Live DisplayManager / DisplayInfo reflection cache (bypasses stale DisplayManagerGlobal display cache)
    private static Object sDisplayManagerService;
    private static Method mIDmGetDisplayInfo;
    private static Method mIDmGetDisplayIdsNoArg;
    private static Method mIDmGetDisplayIdsBool;

    private static Object sDisplayManagerGlobal;
    private static Method mDmgGetDisplayInfo;
    private static Method mDmgGetDisplayIds;
    private static Method mDmgGetRealDisplay;

    private static Field fDiLogicalWidth;
    private static Field fDiLogicalHeight;
    private static Field fDiRotation;
    private static Field fDiState;
    private static Field fDiLayerStack;
    private static Field fDiLogicalDensityDpi;
    private static Field fDiAddress;
    private static Field fDiUniqueId;

    // Screen power control (Android 10..17+: DisplayControl + SurfaceControl reflection)
    public static final int POWER_MODE_OFF = 0;
    public static final int POWER_MODE_NORMAL = 2;
    private static final long DEFAULT_POWER_OFF_LEASE_MS = 120_000L;
    private static final long MIN_POWER_OFF_LEASE_MS = 15_000L;
    private static final Object DISPLAY_POWER_INIT_LOCK = new Object();
    private static volatile boolean sDisplayPowerInitDone = false;
    private static Class<?> sDisplayControlClass;
    private static Method mDcGetPhysicalDisplayIds;
    private static Method mDcGetPhysicalDisplayToken;
    private static Method mDcSetDisplayPowerMode;
    private static Method mScGetPhysicalDisplayIds;
    private static Method mScGetPhysicalDisplayToken;
    private static Method mScGetInternalDisplayToken;
    private static Method mScGetBuiltInDisplay;
    private static Method mScSetDisplayPowerMode;

    // WindowManager rotation freeze/thaw reflection cache (Android 10..17+)
    private static Method mWmFreezeDisplayRotation3;
    private static Method mWmFreezeDisplayRotation2;
    private static Method mWmFreezeRotation2;
    private static Method mWmFreezeRotation1;
    private static Method mWmThawDisplayRotation2;
    private static Method mWmThawDisplayRotation1;
    private static Method mWmThawRotation1;
    private static Method mWmThawRotation0;

    private static volatile boolean sClipboardAppopsGranted = false;
    private static volatile String sCachedSerialNo = null;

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
            mMotionEventSetDisplayId = MotionEvent.class.getMethod("setDisplayId", int.class);
        } catch (Throwable ignored) {}
        try {
            fSourceNodeId = AccessibilityNodeInfo.class.getDeclaredField("mSourceNodeId");
            fSourceNodeId.setAccessible(true);
        } catch (Throwable ignored) {}

        // DisplayInfo fields (android.view.DisplayInfo)
        try {
            Class<?> diCls = Class.forName("android.view.DisplayInfo");
            fDiLogicalWidth = diCls.getField("logicalWidth");
            fDiLogicalHeight = diCls.getField("logicalHeight");
            fDiRotation = diCls.getField("rotation");
            fDiState = diCls.getField("state");
            try {
                fDiLayerStack = diCls.getField("layerStack");
            } catch (Throwable ignored) {}
            try {
                fDiLogicalDensityDpi = diCls.getField("logicalDensityDpi");
            } catch (Throwable ignored) {}
            try {
                fDiAddress = diCls.getField("address");
            } catch (Throwable ignored) {}
            try {
                fDiUniqueId = diCls.getField("uniqueId");
            } catch (Throwable ignored) {}
        } catch (Throwable ignored) {}

        // DisplayManagerGlobal fallback cache
        try {
            Class<?> dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal");
            sDisplayManagerGlobal = dmgCls.getMethod("getInstance").invoke(null);
            if (sDisplayManagerGlobal != null) {
                try {
                    mDmgGetDisplayInfo = dmgCls.getMethod("getDisplayInfo", int.class);
                } catch (Throwable ignored) {}
                try {
                    mDmgGetDisplayIds = dmgCls.getMethod("getDisplayIds");
                } catch (Throwable ignored) {}
                try {
                    mDmgGetRealDisplay = dmgCls.getMethod("getRealDisplay", int.class);
                } catch (Throwable ignored) {}
            }
        } catch (Throwable ignored) {}

        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Method getSvc = smCls.getMethod("getService", String.class);

            Object dmBinder = getSvc.invoke(null, "display");
            if (dmBinder != null) {
                Class<?> idmStub = Class.forName("android.hardware.display.IDisplayManager$Stub");
                sDisplayManagerService = idmStub.getMethod("asInterface", IBinder.class).invoke(null, dmBinder);
                if (sDisplayManagerService != null) {
                    try {
                        mIDmGetDisplayInfo = sDisplayManagerService.getClass().getMethod("getDisplayInfo", int.class);
                    } catch (Throwable ignored) {}
                    try {
                        mIDmGetDisplayIdsBool = sDisplayManagerService.getClass().getMethod("getDisplayIds", boolean.class);
                    } catch (Throwable ignored) {}
                    try {
                        mIDmGetDisplayIdsNoArg = sDisplayManagerService.getClass().getMethod("getDisplayIds");
                    } catch (Throwable ignored) {}
                }
            }

            Object wmBinder = getSvc.invoke(null, "window");
            if (wmBinder != null) {
                Class<?> iwmStub = Class.forName("android.view.IWindowManager$Stub");
                sWindowManager = iwmStub.getMethod("asInterface", IBinder.class).invoke(null, wmBinder);
                Class<?> wmCls = sWindowManager.getClass();
                try {
                    mIsKeyguardLocked = wmCls.getMethod("isKeyguardLocked");
                } catch (Throwable ignored) {}
                try {
                    mIsKeyguardSecure = wmCls.getMethod("isKeyguardSecure", int.class);
                } catch (Throwable ignored) {}
                try {
                    mWmFreezeDisplayRotation3 = wmCls.getMethod("freezeDisplayRotation", int.class, int.class, String.class);
                } catch (Throwable ignored) {}
                try {
                    mWmFreezeDisplayRotation2 = wmCls.getMethod("freezeDisplayRotation", int.class, int.class);
                } catch (Throwable ignored) {}
                try {
                    mWmFreezeRotation2 = wmCls.getMethod("freezeRotation", int.class, String.class);
                } catch (Throwable ignored) {}
                try {
                    mWmFreezeRotation1 = wmCls.getMethod("freezeRotation", int.class);
                } catch (Throwable ignored) {}
                try {
                    mWmThawDisplayRotation2 = wmCls.getMethod("thawDisplayRotation", int.class, String.class);
                } catch (Throwable ignored) {}
                try {
                    mWmThawDisplayRotation1 = wmCls.getMethod("thawDisplayRotation", int.class);
                } catch (Throwable ignored) {}
                try {
                    mWmThawRotation1 = wmCls.getMethod("thawRotation", String.class);
                } catch (Throwable ignored) {}
                try {
                    mWmThawRotation0 = wmCls.getMethod("thawRotation");
                } catch (Throwable ignored) {}
            }

            Object pmBinder = getSvc.invoke(null, "power");
            if (pmBinder != null) {
                Class<?> ipmStub = Class.forName("android.os.IPowerManager$Stub");
                sPowerManager = ipmStub.getMethod("asInterface", IBinder.class).invoke(null, pmBinder);
                mIsInteractive = sPowerManager.getClass().getMethod("isInteractive");
            }

            Object tmBinder = getSvc.invoke(null, "trust");
            if (tmBinder != null) {
                Class<?> itmStub = Class.forName("android.app.trust.ITrustManager$Stub");
                sTrustManager = itmStub.getMethod("asInterface", IBinder.class).invoke(null, tmBinder);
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
    private final Handler binderHandler;
    private final UiAutomation uiAutomation;
    private final boolean nonToolMode;

    private volatile int lastActiveDisplayId = 0;

    // Display power state tracking (per-display set + renewable safety lease)
    private final Object displayPowerLock = new Object();
    private final Set<Integer> poweredOffDisplays = new LinkedHashSet<>();
    private final long powerOffLeaseMs = parsePowerOffLeaseMs();
    private volatile long powerOffLeaseDeadlineMs = 0L;
    private volatile String lastDisplayPowerError = null;
    private volatile String lastRotateError = null;

    // Stateful live touch tracking for `touch down/move/up/cancel`
    private final Object touchStateLock = new Object();
    private long activeTouchDownTime = -1L;
    private int activeTouchDisplayId = 0;
    private float lastTouchX = 0.0f;
    private float lastTouchY = 0.0f;

    public CompatBridge(boolean nonToolMode) throws Exception {
        this.nonToolMode = nonToolMode;
        hardenDaemonProcess();

        if (Looper.getMainLooper() == null) {
            Looper.prepareMainLooper();
        }
        this.handlerThread = new HandlerThread("DroidDomBinderThread");
        this.handlerThread.start();
        this.binderHandler = new Handler(this.handlerThread.getLooper());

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
            // Narrow event mask and feedback type to avoid continuous system-wide A11y battery drain.
            // Snapshot reads clear the local A11y cache explicitly on demand for fresh trees.
            info.eventTypes = AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED
                    | AccessibilityEvent.TYPE_WINDOWS_CHANGED;
            info.feedbackType = AccessibilityServiceInfo.FEEDBACK_GENERIC;
            info.notificationTimeout = 100;
            info.flags = (info.flags & ~FLAG_REQUEST_ENHANCED_WEB_ACCESSIBILITY)
                    | AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
                    | AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS
                    | AccessibilityServiceInfo.FLAG_REPORT_VIEW_IDS;
            this.uiAutomation.setServiceInfo(info);
        }
    }

    public UiAutomation getUiAutomation() {
        return this.uiAutomation;
    }

    public Handler getBinderHandler() {
        return this.binderHandler;
    }

    static Object getWindowManagerService() {
        return sWindowManager;
    }

    static Object getDisplayManagerGlobal() {
        return sDisplayManagerGlobal;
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
        restoreDisplayPowerIfOff();
        try {
            Method disconnect = UiAutomation.class.getMethod("disconnect");
            disconnect.invoke(this.uiAutomation);
        } catch (Throwable ignored) {}
        this.handlerThread.quitSafely();
    }

    public int[] getDisplayIds() {
        // 1. Live Binder IDisplayManager query
        if (sDisplayManagerService != null) {
            if (mIDmGetDisplayIdsBool != null) {
                try {
                    int[] ids = (int[]) mIDmGetDisplayIdsBool.invoke(sDisplayManagerService, false);
                    if (ids != null && ids.length > 0) return ids;
                } catch (Throwable ignored) {}
            }
            if (mIDmGetDisplayIdsNoArg != null) {
                try {
                    int[] ids = (int[]) mIDmGetDisplayIdsNoArg.invoke(sDisplayManagerService);
                    if (ids != null && ids.length > 0) return ids;
                } catch (Throwable ignored) {}
            }
        }
        // 2. Fallback: DisplayManagerGlobal
        if (sDisplayManagerGlobal != null && mDmgGetDisplayIds != null) {
            try {
                int[] ids = (int[]) mDmgGetDisplayIds.invoke(sDisplayManagerGlobal);
                if (ids != null && ids.length > 0) return ids;
            } catch (Throwable ignored) {}
        }
        return new int[]{0};
    }

    public int resolveActiveDisplayId(int requestedDisplayId) {
        if (requestedDisplayId >= 0) {
            this.lastActiveDisplayId = requestedDisplayId;
            return requestedDisplayId;
        }
        int[] ids = getDisplayIds();
        for (int id : ids) {
            int[] m = getDisplayMetrics(id);
            if (m[3] == Display.STATE_ON) {
                this.lastActiveDisplayId = id;
                return id;
            }
        }
        int fallback = ids.length > 0 ? ids[0] : 0;
        this.lastActiveDisplayId = fallback;
        return fallback;
    }

    /**
     * Queries fresh display metrics bypassing DisplayManagerGlobal's stale client cache.
     * Returns int[]{logicalWidth, logicalHeight, rotation, state, layerStack, logicalDensityDpi}.
     */
    public int[] getDisplayMetrics(int displayId) {
        // Path 1: Live Binder IDisplayManager.getDisplayInfo(displayId)
        if (sDisplayManagerService != null && mIDmGetDisplayInfo != null) {
            try {
                Object di = mIDmGetDisplayInfo.invoke(sDisplayManagerService, displayId);
                int[] parsed = extractDisplayInfo(di);
                if (parsed != null) return parsed;
            } catch (Throwable ignored) {}
        }

        // Path 2: DisplayManagerGlobal.getDisplayInfo(displayId)
        if (sDisplayManagerGlobal != null && mDmgGetDisplayInfo != null) {
            try {
                Object di = mDmgGetDisplayInfo.invoke(sDisplayManagerGlobal, displayId);
                int[] parsed = extractDisplayInfo(di);
                if (parsed != null) return parsed;
            } catch (Throwable ignored) {}
        }

        // Path 3: DisplayManagerGlobal.getRealDisplay(displayId)
        if (sDisplayManagerGlobal != null && mDmgGetRealDisplay != null) {
            try {
                Display display = (Display) mDmgGetRealDisplay.invoke(sDisplayManagerGlobal, displayId);
                if (display != null) {
                    Point pt = new Point();
                    display.getRealSize(pt);
                    if (pt.x > 0 && pt.y > 0) {
                        return new int[]{
                                pt.x,
                                pt.y,
                                display.getRotation(),
                                display.getState(),
                                displayId,
                                420
                        };
                    }
                }
            } catch (Throwable ignored) {}
        }

        return new int[]{1080, 2400, 0, Display.STATE_UNKNOWN, 0, 420};
    }

    private static int[] extractDisplayInfo(Object di) {
        if (di == null || fDiLogicalWidth == null || fDiLogicalHeight == null
                || fDiRotation == null || fDiState == null) {
            return null;
        }
        try {
            int w = fDiLogicalWidth.getInt(di);
            int h = fDiLogicalHeight.getInt(di);
            if (w <= 0 || h <= 0) return null;
            int rot = fDiRotation.getInt(di);
            int state = fDiState.getInt(di);
            int layerStack = fDiLayerStack != null ? fDiLayerStack.getInt(di) : 0;
            int densityDpi = fDiLogicalDensityDpi != null ? fDiLogicalDensityDpi.getInt(di) : 420;
            return new int[]{w, h, rot, state, layerStack, densityDpi};
        } catch (Throwable ignored) {
            return null;
        }
    }

    public List<AccessibilityWindowInfo> getInteractiveWindows(int targetDisplayId) {
        return getInteractiveWindows(targetDisplayId, true);
    }

    @SuppressWarnings("unchecked")
    public List<AccessibilityWindowInfo> getInteractiveWindows(int targetDisplayId, boolean clearCache) {
        if (clearCache) {
            clearAccessibilityCache();
        }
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

    /**
     * Reads device serial number (`ro.serialno`) with fallback to `ro.boot.serialno` and `/system/bin/getprop`.
     */
    public static String getSerialNo() {
        String cached = sCachedSerialNo;
        if (cached != null) return cached;

        String serial = getSysProp("ro.serialno", "").trim();
        if (serial.isEmpty()) {
            serial = getSysProp("ro.boot.serialno", "").trim();
        }
        if (serial.isEmpty()) {
            try {
                java.lang.Process p = Runtime.getRuntime().exec(new String[]{"/system/bin/getprop", "ro.serialno"});
                try (BufferedReader br = new BufferedReader(
                        new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                    String line = br.readLine();
                    if (line != null) serial = line.trim();
                }
                p.waitFor();
            } catch (Throwable ignored) {}
        }
        if (!serial.isEmpty()) {
            sCachedSerialNo = serial;
        }
        return serial;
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

    private static void applyDisplayId(MotionEvent ev, int dispId) {
        if (dispId > 0 && mMotionEventSetDisplayId != null) {
            try {
                mMotionEventSetDisplayId.invoke(ev, dispId);
            } catch (Throwable ignored) {}
        }
    }

    public boolean injectTap(float x, float y) {
        return injectTap(x, y, this.lastActiveDisplayId);
    }

    public boolean injectTap(float x, float y, int dispId) {
        long now = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(now, now, MotionEvent.ACTION_DOWN, x, y, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(down, dispId);
        boolean ok1 = this.uiAutomation.injectInputEvent(down, true);
        down.recycle();

        long upTime = Math.max(now, SystemClock.uptimeMillis());
        MotionEvent up = MotionEvent.obtain(now, upTime, MotionEvent.ACTION_UP, x, y, 0);
        up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(up, dispId);
        boolean ok2 = this.uiAutomation.injectInputEvent(up, true);
        up.recycle();
        return ok1 && ok2;
    }

    public boolean injectLongPress(int x, int y, int durationMs) {
        return injectLongPress((float) x, (float) y, durationMs, this.lastActiveDisplayId);
    }

    public boolean injectLongPress(float x, float y, int durationMs, int dispId) {
        int clampedMs = Math.max(100, Math.min(5000, durationMs));
        long downTime = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, x, y, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(down, dispId);
        if (!this.uiAutomation.injectInputEvent(down, true)) {
            down.recycle();
            return false;
        }
        down.recycle();

        boolean interrupted = false;
        try {
            Thread.sleep(clampedMs);
        } catch (InterruptedException e) {
            interrupted = true;
            Thread.currentThread().interrupt();
        }

        long endTime = Math.max(downTime + 1, SystemClock.uptimeMillis());
        int endAction = interrupted ? MotionEvent.ACTION_CANCEL : MotionEvent.ACTION_UP;
        MotionEvent end = MotionEvent.obtain(downTime, endTime, endAction, x, y, 0);
        end.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(end, dispId);
        boolean ok = this.uiAutomation.injectInputEvent(end, true);
        end.recycle();
        return !interrupted && ok;
    }

    public boolean injectSwipe(float x1, float y1, float x2, float y2, int durationMs) {
        return injectSwipe(x1, y1, x2, y2, durationMs, this.lastActiveDisplayId);
    }

    public boolean injectSwipe(float x1, float y1, float x2, float y2, int durationMs, int dispId) {
        int clampedMs = Math.max(30, Math.min(5000, durationMs));
        int steps = Math.max(4, Math.min(200, clampedMs / 12));
        long downTime = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, x1, y1, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(down, dispId);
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
                Thread.sleep(Math.max(1, clampedMs / steps));
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                MotionEvent cancel = MotionEvent.obtain(downTime, SystemClock.uptimeMillis(),
                        MotionEvent.ACTION_CANCEL, cx, cy, 0);
                cancel.setSource(InputDevice.SOURCE_TOUCHSCREEN);
                applyDisplayId(cancel, dispId);
                this.uiAutomation.injectInputEvent(cancel, true);
                cancel.recycle();
                return false;
            }
            long evTime = Math.max(downTime, SystemClock.uptimeMillis());
            MotionEvent move = MotionEvent.obtain(downTime, evTime, MotionEvent.ACTION_MOVE, cx, cy, 0);
            move.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            applyDisplayId(move, dispId);
            this.uiAutomation.injectInputEvent(move, false);
            move.recycle();
        }

        long upTime = Math.max(downTime, SystemClock.uptimeMillis());
        MotionEvent up = MotionEvent.obtain(downTime, upTime, MotionEvent.ACTION_UP, x2, y2, 0);
        up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(up, dispId);
        boolean ok = this.uiAutomation.injectInputEvent(up, true);
        up.recycle();
        return ok;
    }

    /**
     * Live pointer event injection supporting down / move / up / cancel with clean downTime tracking.
     */
    public boolean injectTouch(String action, int x, int y) {
        return injectTouch(action, (float) x, (float) y, this.lastActiveDisplayId);
    }

    public boolean injectTouch(String action, float x, float y, int dispId) {
        if (action == null) return false;
        String act = action.trim().toLowerCase(Locale.ROOT);
        synchronized (touchStateLock) {
            long now = SystemClock.uptimeMillis();
            switch (act) {
                case "down": {
                    if (activeTouchDownTime >= 0L) {
                        MotionEvent prevCancel = MotionEvent.obtain(
                                activeTouchDownTime, Math.max(activeTouchDownTime, now),
                                MotionEvent.ACTION_CANCEL, lastTouchX, lastTouchY, 0);
                        prevCancel.setSource(InputDevice.SOURCE_TOUCHSCREEN);
                        applyDisplayId(prevCancel, activeTouchDisplayId);
                        this.uiAutomation.injectInputEvent(prevCancel, true);
                        prevCancel.recycle();
                    }
                    activeTouchDownTime = SystemClock.uptimeMillis();
                    activeTouchDisplayId = dispId;
                    lastTouchX = x;
                    lastTouchY = y;
                    MotionEvent down = MotionEvent.obtain(
                            activeTouchDownTime, activeTouchDownTime, MotionEvent.ACTION_DOWN, x, y, 0);
                    down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
                    applyDisplayId(down, activeTouchDisplayId);
                    boolean ok = this.uiAutomation.injectInputEvent(down, true);
                    down.recycle();
                    if (!ok) {
                        activeTouchDownTime = -1L;
                    }
                    return ok;
                }
                case "move": {
                    if (activeTouchDownTime < 0L) {
                        return false;
                    }
                    lastTouchX = x;
                    lastTouchY = y;
                    MotionEvent move = MotionEvent.obtain(
                            activeTouchDownTime, Math.max(activeTouchDownTime, now),
                            MotionEvent.ACTION_MOVE, x, y, 0);
                    move.setSource(InputDevice.SOURCE_TOUCHSCREEN);
                    applyDisplayId(move, activeTouchDisplayId);
                    boolean ok = this.uiAutomation.injectInputEvent(move, false);
                    move.recycle();
                    return ok;
                }
                case "up": {
                    if (activeTouchDownTime < 0L) {
                        return false;
                    }
                    long downTime = activeTouchDownTime;
                    int targetDisp = activeTouchDisplayId;
                    activeTouchDownTime = -1L;
                    lastTouchX = x;
                    lastTouchY = y;
                    MotionEvent up = MotionEvent.obtain(
                            downTime, Math.max(downTime, now), MotionEvent.ACTION_UP, x, y, 0);
                    up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
                    applyDisplayId(up, targetDisp);
                    boolean ok = this.uiAutomation.injectInputEvent(up, true);
                    up.recycle();
                    return ok;
                }
                case "cancel": {
                    if (activeTouchDownTime < 0L) {
                        return true;
                    }
                    long downTime = activeTouchDownTime;
                    int targetDisp = activeTouchDisplayId;
                    activeTouchDownTime = -1L;
                    MotionEvent cancel = MotionEvent.obtain(
                            downTime, Math.max(downTime, now), MotionEvent.ACTION_CANCEL, x, y, 0);
                    cancel.setSource(InputDevice.SOURCE_TOUCHSCREEN);
                    applyDisplayId(cancel, targetDisp);
                    boolean ok = this.uiAutomation.injectInputEvent(cancel, true);
                    cancel.recycle();
                    return ok;
                }
                default:
                    return false;
            }
        }
    }

    public boolean injectKeyCode(int keyCode) {
        long now = SystemClock.uptimeMillis();
        KeyEvent down = new KeyEvent(now, now, KeyEvent.ACTION_DOWN, keyCode, 0, 0,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD);
        boolean ok1 = this.uiAutomation.injectInputEvent(down, true);
        KeyEvent up = new KeyEvent(now, Math.max(now, SystemClock.uptimeMillis()), KeyEvent.ACTION_UP, keyCode, 0, 0,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD);
        boolean ok2 = this.uiAutomation.injectInputEvent(up, true);
        return ok1 && ok2;
    }

    /**
     * Injects UTF-8 text at the current cursor position (used by Live Deck keyboard / IME / paste).
     * Uses virtual KeyEvents for pure ASCII chunks (fast, preserves clipboard) and falls back to
     * clipboard + KEYCODE_PASTE (279) for Unicode/CJK/emoji/newlines, or focused editable node append.
     */
    public boolean injectTextAtFocus(String text) {
        if (text == null || text.isEmpty()) return true;

        // Fast path for short printable ASCII via KeyCharacterMap (does not clobber user clipboard)
        boolean allPrintableAscii = text.length() <= 32;
        if (allPrintableAscii) {
            for (int i = 0; i < text.length(); i++) {
                char c = text.charAt(i);
                if (c < 0x20 || c > 0x7E) {
                    allPrintableAscii = false;
                    break;
                }
            }
        }
        if (allPrintableAscii) {
            try {
                KeyCharacterMap kcm = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);
                KeyEvent[] events = kcm.getEvents(text.toCharArray());
                if (events != null && events.length > 0) {
                    boolean allOk = true;
                    for (KeyEvent ev : events) {
                        if (!this.uiAutomation.injectInputEvent(ev, true)) {
                            allOk = false;
                        }
                    }
                    if (allOk) return true;
                }
            } catch (Throwable ignored) {}
        }

        // Universal Unicode / CJK / IME / multiline path: clipboard + KEYCODE_PASTE (279)
        if (setClipboardText(text)) {
            if (injectKeyCode(279)) { // KeyEvent.KEYCODE_PASTE
                return true;
            }
        }

        // Final fallback: find currently input-focused editable node and append via ACTION_SET_TEXT
        try {
            AccessibilityNodeInfo focused = this.uiAutomation.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
            if (focused != null && focused.isEditable()) {
                CharSequence existing = focused.getText();
                String combined = (existing != null ? existing.toString() : "") + text;
                Bundle args = new Bundle();
                args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, combined);
                return focused.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
            }
        } catch (Throwable ignored) {}

        return false;
    }

    /**
     * Supports Native EditText, Jetpack Compose BasicTextField, Flutter EditableText, and WebView <input>.
     * If direct ACTION_SET_TEXT returns false (common on unfocused Flutter/WebView virtual inputs),
     * clicks/focuses the element first to materialize the InputConnection, waits 45ms, and retries.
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

    public boolean isInteractive() {
        return isScreenInteractive();
    }

    public boolean isScreenPowerOff() {
        synchronized (displayPowerLock) {
            return !this.poweredOffDisplays.isEmpty();
        }
    }

    private static long parsePowerOffLeaseMs() {
        String raw = System.getenv("DROIDDOM_SCREEN_POWER_LEASE_SEC");
        if (raw == null || raw.trim().isEmpty()) {
            return DEFAULT_POWER_OFF_LEASE_MS;
        }
        try {
            long sec = Long.parseLong(raw.trim());
            if (sec <= 0L) return 0L;
            return Math.max(MIN_POWER_OFF_LEASE_MS, sec * 1000L);
        } catch (NumberFormatException ignored) {
            return DEFAULT_POWER_OFF_LEASE_MS;
        }
    }

    public void renewDisplayPowerLease() {
        synchronized (displayPowerLock) {
            if (!this.poweredOffDisplays.isEmpty()) {
                renewDisplayPowerLeaseLocked();
            }
        }
    }

    private void renewDisplayPowerLeaseLocked() {
        if (this.powerOffLeaseMs > 0L) {
            this.powerOffLeaseDeadlineMs = SystemClock.elapsedRealtime() + this.powerOffLeaseMs;
        } else {
            this.powerOffLeaseDeadlineMs = 0L;
        }
    }

    public boolean isDisplayPowerLeaseExpired() {
        synchronized (displayPowerLock) {
            if (this.poweredOffDisplays.isEmpty()) return false;
            long deadline = this.powerOffLeaseDeadlineMs;
            return deadline > 0L && SystemClock.elapsedRealtime() >= deadline;
        }
    }

    public String getLastDisplayPowerError() {
        return this.lastDisplayPowerError;
    }

    public String getLastRotateError() {
        return this.lastRotateError;
    }

    private static Method findMethodAccessible(Class<?> cls, String name, Class<?>... params) {
        if (cls == null) return null;
        try {
            Method m = cls.getMethod(name, params);
            m.setAccessible(true);
            return m;
        } catch (Throwable ignored) {}
        try {
            Method m = cls.getDeclaredMethod(name, params);
            m.setAccessible(true);
            return m;
        } catch (Throwable ignored) {}
        return null;
    }

    private static String describeThrowableShort(Throwable t) {
        Throwable root = t;
        while (root instanceof java.lang.reflect.InvocationTargetException && root.getCause() != null) {
            root = root.getCause();
        }
        String msg = root.getMessage();
        return root.getClass().getSimpleName() + (msg != null && !msg.isEmpty() ? ": " + msg : "");
    }

    private static void loadAndroidServersLibrary(Class<?> displayControlCls) {
        Runtime rt = Runtime.getRuntime();
        // Path 1 (scrcpy Android 14..17): Runtime.loadLibrary0(Class<?>, String)
        try {
            Method m = Runtime.class.getDeclaredMethod("loadLibrary0", Class.class, String.class);
            m.setAccessible(true);
            m.invoke(rt, displayControlCls, "android_servers");
            return;
        } catch (Throwable ignored) {}
        // Path 2: Runtime.loadLibrary0(ClassLoader, String)
        try {
            Method m = Runtime.class.getDeclaredMethod("loadLibrary0", ClassLoader.class, String.class);
            m.setAccessible(true);
            m.invoke(rt, displayControlCls.getClassLoader(), "android_servers");
            return;
        } catch (Throwable ignored) {}
        // Path 3: Runtime.loadLibrary0(ClassLoader, Class<?>, String)
        try {
            Method m = Runtime.class.getDeclaredMethod(
                    "loadLibrary0", ClassLoader.class, Class.class, String.class);
            m.setAccessible(true);
            m.invoke(rt, displayControlCls.getClassLoader(), displayControlCls, "android_servers");
            return;
        } catch (Throwable ignored) {}
        // Path 4: direct System.loadLibrary fallback
        try {
            System.loadLibrary("android_servers");
        } catch (Throwable ignored) {}
    }

    private static Class<?> loadDisplayControlClass() {
        // 1. Already visible in system/boot classloader
        try {
            Class<?> dcCls = Class.forName("com.android.server.display.DisplayControl");
            loadAndroidServersLibrary(dcCls);
            return dcCls;
        } catch (Throwable ignored) {}

        // 2. Android 14..17 (API 34+): ClassLoaderFactory.createClassLoader for /system/framework/services.jar
        //    with isBundledApp=true so libandroid_servers.so linker namespace resolves cleanly.
        try {
            Class<?> clfCls = Class.forName("com.android.internal.os.ClassLoaderFactory");
            Method createCl = clfCls.getDeclaredMethod(
                    "createClassLoader",
                    String.class, String.class, String.class,
                    ClassLoader.class, int.class, boolean.class, String.class
            );
            createCl.setAccessible(true);
            ClassLoader cl = (ClassLoader) createCl.invoke(
                    null,
                    "/system/framework/services.jar",
                    null,
                    null,
                    ClassLoader.getSystemClassLoader(),
                    0,
                    true,
                    null
            );
            if (cl != null) {
                Class<?> dcCls = cl.loadClass("com.android.server.display.DisplayControl");
                loadAndroidServersLibrary(dcCls);
                return dcCls;
            }
        } catch (Throwable ignored) {}

        // 3. Fallback: dalvik.system.PathClassLoader("/system/framework/services.jar", systemClassLoader)
        try {
            Class<?> pclCls = Class.forName("dalvik.system.PathClassLoader");
            Constructor<?> ctor = pclCls.getConstructor(String.class, ClassLoader.class);
            ClassLoader cl = (ClassLoader) ctor.newInstance(
                    "/system/framework/services.jar",
                    ClassLoader.getSystemClassLoader()
            );
            Class<?> dcCls = cl.loadClass("com.android.server.display.DisplayControl");
            loadAndroidServersLibrary(dcCls);
            return dcCls;
        } catch (Throwable ignored) {}

        return null;
    }

    private static void ensureDisplayPowerReflection() {
        if (sDisplayPowerInitDone) return;
        synchronized (DISPLAY_POWER_INIT_LOCK) {
            if (sDisplayPowerInitDone) return;
            try {
                Class<?> scCls = Class.forName("android.view.SurfaceControl");
                mScSetDisplayPowerMode = findMethodAccessible(scCls, "setDisplayPowerMode", IBinder.class, int.class);
                mScGetPhysicalDisplayIds = findMethodAccessible(scCls, "getPhysicalDisplayIds");
                mScGetPhysicalDisplayToken = findMethodAccessible(scCls, "getPhysicalDisplayToken", long.class);
                mScGetInternalDisplayToken = findMethodAccessible(scCls, "getInternalDisplayToken");
                mScGetBuiltInDisplay = findMethodAccessible(scCls, "getBuiltInDisplay", int.class);
            } catch (Throwable ignored) {}

            // On Android 14+ (API 34+), or if SurfaceControl lacks physical token methods, load DisplayControl
            if (Build.VERSION.SDK_INT >= 34
                    || (mScGetPhysicalDisplayIds == null && mScGetInternalDisplayToken == null)) {
                Class<?> dcCls = loadDisplayControlClass();
                if (dcCls != null) {
                    sDisplayControlClass = dcCls;
                    mDcGetPhysicalDisplayIds = findMethodAccessible(dcCls, "getPhysicalDisplayIds");
                    mDcGetPhysicalDisplayToken = findMethodAccessible(dcCls, "getPhysicalDisplayToken", long.class);
                    mDcSetDisplayPowerMode = findMethodAccessible(dcCls, "setDisplayPowerMode", IBinder.class, int.class);
                }
            }
            sDisplayPowerInitDone = true;
        }
    }

    private static Object getRawDisplayInfo(int displayId) {
        if (sDisplayManagerService != null && mIDmGetDisplayInfo != null) {
            try {
                Object di = mIDmGetDisplayInfo.invoke(sDisplayManagerService, displayId);
                if (di != null) return di;
            } catch (Throwable ignored) {}
        }
        if (sDisplayManagerGlobal != null && mDmgGetDisplayInfo != null) {
            try {
                Object di = mDmgGetDisplayInfo.invoke(sDisplayManagerGlobal, displayId);
                if (di != null) return di;
            } catch (Throwable ignored) {}
        }
        return null;
    }

    private static Long extractPhysicalDisplayIdFromInfo(int displayId) {
        Object di = getRawDisplayInfo(displayId);
        if (di == null) return null;
        if (fDiAddress != null) {
            try {
                Object addr = fDiAddress.get(di);
                if (addr != null) {
                    Method getPhysId = findMethodAccessible(addr.getClass(), "getPhysicalDisplayId");
                    if (getPhysId != null) {
                        Object val = getPhysId.invoke(addr);
                        if (val instanceof Long) return (Long) val;
                    }
                }
            } catch (Throwable ignored) {}
        }
        if (fDiUniqueId != null) {
            try {
                Object uidObj = fDiUniqueId.get(di);
                if (uidObj instanceof String) {
                    String uid = (String) uidObj;
                    if (uid.startsWith("local:")) {
                        return Long.parseLong(uid.substring(6).trim());
                    }
                }
            } catch (Throwable ignored) {}
        }
        return null;
    }

    public static long[] getPhysicalDisplayIds() {
        ensureDisplayPowerReflection();
        Method first = Build.VERSION.SDK_INT >= 34 ? mDcGetPhysicalDisplayIds : mScGetPhysicalDisplayIds;
        Method second = Build.VERSION.SDK_INT >= 34 ? mScGetPhysicalDisplayIds : mDcGetPhysicalDisplayIds;
        if (first != null) {
            try {
                Object r = first.invoke(null);
                if (r instanceof long[] && ((long[]) r).length > 0) return (long[]) r;
            } catch (Throwable ignored) {}
        }
        if (second != null) {
            try {
                Object r = second.invoke(null);
                if (r instanceof long[] && ((long[]) r).length > 0) return (long[]) r;
            } catch (Throwable ignored) {}
        }
        return null;
    }

    private static IBinder getPhysicalDisplayTokenById(long physicalDisplayId) {
        ensureDisplayPowerReflection();
        Method first = Build.VERSION.SDK_INT >= 34 ? mDcGetPhysicalDisplayToken : mScGetPhysicalDisplayToken;
        Method second = Build.VERSION.SDK_INT >= 34 ? mScGetPhysicalDisplayToken : mDcGetPhysicalDisplayToken;
        if (first != null) {
            try {
                Object tok = first.invoke(null, physicalDisplayId);
                if (tok instanceof IBinder) return (IBinder) tok;
            } catch (Throwable ignored) {}
        }
        if (second != null) {
            try {
                Object tok = second.invoke(null, physicalDisplayId);
                if (tok instanceof IBinder) return (IBinder) tok;
            } catch (Throwable ignored) {}
        }
        return null;
    }

    public static IBinder resolvePhysicalDisplayToken(int displayId) {
        ensureDisplayPowerReflection();
        // 1. Exact physical ID mapped from live DisplayInfo (REQUIRED for non-default displayId > 0)
        Long physId = extractPhysicalDisplayIdFromInfo(displayId);
        if (physId != null) {
            IBinder tok = getPhysicalDisplayTokenById(physId);
            if (tok != null) return tok;
            if (displayId > 0) {
                return null;
            }
        } else if (displayId > 0) {
            // Never guess ids[displayId] or ids[0] for an unmapped non-default display
            return null;
        }
        // 2. Default display (displayId <= 0): enumerate physical display IDs
        long[] ids = getPhysicalDisplayIds();
        if (ids != null && ids.length > 0) {
            IBinder tok = getPhysicalDisplayTokenById(ids[0]);
            if (tok != null) return tok;
        }
        // 3. Android 10..13 fallback: SurfaceControl.getInternalDisplayToken()
        if (mScGetInternalDisplayToken != null) {
            try {
                Object tok = mScGetInternalDisplayToken.invoke(null);
                if (tok instanceof IBinder) return (IBinder) tok;
            } catch (Throwable ignored) {}
        }
        // 4. Legacy fallback: SurfaceControl.getBuiltInDisplay(0)
        if (mScGetBuiltInDisplay != null) {
            try {
                Object tok = mScGetBuiltInDisplay.invoke(null, 0);
                if (tok instanceof IBinder) return (IBinder) tok;
            } catch (Throwable ignored) {}
        }
        return null;
    }

    private static void invokeSetDisplayPowerModeRaw(IBinder token, int mode) throws Exception {
        ensureDisplayPowerReflection();
        if (mScSetDisplayPowerMode != null) {
            mScSetDisplayPowerMode.invoke(null, token, mode);
            return;
        }
        if (mDcSetDisplayPowerMode != null) {
            mDcSetDisplayPowerMode.invoke(null, token, mode);
            return;
        }
        throw new UnsupportedOperationException("setDisplayPowerMode method not found on SurfaceControl or DisplayControl");
    }

    /**
     * Toggles physical panel power mode (POWER_MODE_OFF=0 / POWER_MODE_NORMAL=2) while keeping
     * Android interactive and SurfaceFlinger VirtualDisplay mirroring active.
     * Tracks powered-off panels in poweredOffDisplays and removes entries ONLY on confirmed restore.
     */
    public boolean setDisplayPowerMode(int displayId, boolean on) {
        synchronized (displayPowerLock) {
            ensureDisplayPowerReflection();
            if (on && displayId < 0) {
                if (!this.poweredOffDisplays.isEmpty()) {
                    return restoreAllPoweredOffDisplays();
                }
                int targetDisp = resolveActiveDisplayId(-1);
                return setSingleDisplayPowerModeLocked(targetDisp, true);
            }
            int targetDisp = displayId >= 0 ? displayId : resolveActiveDisplayId(-1);
            return setSingleDisplayPowerModeLocked(targetDisp, on);
        }
    }

    private boolean setSingleDisplayPowerModeLocked(int targetDisp, boolean on) {
        IBinder token = resolvePhysicalDisplayToken(targetDisp);
        if (token == null) {
            if (targetDisp > 0) {
                this.lastDisplayPowerError = "No exact physical display mapping found for non-default display "
                        + targetDisp + " (sdk=" + Build.VERSION.SDK_INT + ")";
            } else {
                this.lastDisplayPowerError = "Cannot resolve physical display token for display "
                        + targetDisp + " (sdk=" + Build.VERSION.SDK_INT
                        + ", dc=" + (sDisplayControlClass != null) + ")";
            }
            return false;
        }
        int mode = on ? POWER_MODE_NORMAL : POWER_MODE_OFF;
        try {
            invokeSetDisplayPowerModeRaw(token, mode);
            this.lastDisplayPowerError = null;
            if (!on) {
                this.poweredOffDisplays.add(targetDisp);
                renewDisplayPowerLeaseLocked();
            } else {
                this.poweredOffDisplays.remove(targetDisp);
                if (this.poweredOffDisplays.isEmpty()) {
                    this.powerOffLeaseDeadlineMs = 0L;
                }
            }
            return true;
        } catch (Throwable t) {
            this.lastDisplayPowerError = "setDisplayPowerMode(" + (on ? "on" : "off")
                    + ", display=" + targetDisp + ") failed: " + describeThrowableShort(t);
            return false;
        }
    }

    /**
     * Restores every display currently tracked in poweredOffDisplays.
     * Entries are removed ONLY when setDisplayPowerMode(id, true) succeeds.
     * Returns true iff all tracked displays were restored cleanly.
     */
    public boolean restoreAllPoweredOffDisplays() {
        synchronized (displayPowerLock) {
            if (this.poweredOffDisplays.isEmpty()) {
                this.powerOffLeaseDeadlineMs = 0L;
                return true;
            }
            List<Integer> snapshot = new ArrayList<>(this.poweredOffDisplays);
            String firstErr = null;
            for (int dispId : snapshot) {
                if (!setSingleDisplayPowerModeLocked(dispId, true)) {
                    if (firstErr == null) {
                        firstErr = this.lastDisplayPowerError;
                    }
                }
            }
            if (firstErr != null) {
                this.lastDisplayPowerError = firstErr;
            }
            if (this.poweredOffDisplays.isEmpty()) {
                this.powerOffLeaseDeadlineMs = 0L;
                return true;
            }
            return false;
        }
    }

    /**
     * Safety guarantee alias: restores all currently tracked powered-off displays.
     * Safe to invoke multiple times from quit handler, close(), mirror EOF, lease watchdog, and shutdown hook.
     */
    public void restoreDisplayPowerIfOff() {
        restoreAllPoweredOffDisplays();
    }

    /**
     * Controls screen rotation across Android 10..17+:
     * mode = "toggle" | "0" | "90" | "180" | "270" | "auto".
     * Returns resulting rotation index (0..3) on success, or -1 on failure.
     */
    public int rotateScreen(String mode) {
        if (mode == null || mode.trim().isEmpty()) {
            this.lastRotateError = "Empty rotate mode";
            return -1;
        }
        String norm = mode.trim().toLowerCase(Locale.ROOT);
        int dispId = resolveActiveDisplayId(-1);
        if ("auto".equals(norm)) {
            if (!thawDisplayRotation(dispId)) {
                this.lastRotateError = "Failed to thaw rotation on display " + dispId;
                return -1;
            }
            this.lastRotateError = null;
            int[] metrics = getDisplayMetrics(dispId);
            return metrics[2] & 3;
        }

        int targetRot;
        switch (norm) {
            case "toggle": {
                int[] metrics = getDisplayMetrics(dispId);
                targetRot = (metrics[2] + 1) & 3;
                break;
            }
            case "0":
                targetRot = 0;
                break;
            case "90":
                targetRot = 1;
                break;
            case "180":
                targetRot = 2;
                break;
            case "270":
                targetRot = 3;
                break;
            default:
                this.lastRotateError = "Invalid rotate mode '" + mode + "' (expected toggle|0|90|180|270|auto)";
                return -1;
        }

        if (!freezeDisplayRotation(dispId, targetRot)) {
            this.lastRotateError = "Failed to freeze rotation=" + targetRot + " on display " + dispId;
            return -1;
        }
        this.lastRotateError = null;
        return targetRot;
    }

    private static boolean freezeDisplayRotation(int dispId, int rotation) {
        if (sWindowManager != null) {
            if (mWmFreezeDisplayRotation3 != null) {
                try {
                    mWmFreezeDisplayRotation3.invoke(sWindowManager, dispId, rotation, "droiddom");
                    return true;
                } catch (Throwable ignored) {}
            }
            if (mWmFreezeDisplayRotation2 != null) {
                try {
                    mWmFreezeDisplayRotation2.invoke(sWindowManager, dispId, rotation);
                    return true;
                } catch (Throwable ignored) {}
            }
            if (dispId == 0 && mWmFreezeRotation2 != null) {
                try {
                    mWmFreezeRotation2.invoke(sWindowManager, rotation, "droiddom");
                    return true;
                } catch (Throwable ignored) {}
            }
            if (dispId == 0 && mWmFreezeRotation1 != null) {
                try {
                    mWmFreezeRotation1.invoke(sWindowManager, rotation);
                    return true;
                } catch (Throwable ignored) {}
            }
        }
        if (dispId > 0) {
            if (runQuietCmd(new String[]{"wm", "user-rotation", "-d", String.valueOf(dispId), "lock", String.valueOf(rotation)})) {
                return true;
            }
        }
        return runQuietCmd(new String[]{"wm", "user-rotation", "lock", String.valueOf(rotation)});
    }

    private static boolean thawDisplayRotation(int dispId) {
        if (sWindowManager != null) {
            if (mWmThawDisplayRotation2 != null) {
                try {
                    mWmThawDisplayRotation2.invoke(sWindowManager, dispId, "droiddom");
                    return true;
                } catch (Throwable ignored) {}
            }
            if (mWmThawDisplayRotation1 != null) {
                try {
                    mWmThawDisplayRotation1.invoke(sWindowManager, dispId);
                    return true;
                } catch (Throwable ignored) {}
            }
            if (dispId == 0 && mWmThawRotation1 != null) {
                try {
                    mWmThawRotation1.invoke(sWindowManager, "droiddom");
                    return true;
                } catch (Throwable ignored) {}
            }
            if (dispId == 0 && mWmThawRotation0 != null) {
                try {
                    mWmThawRotation0.invoke(sWindowManager);
                    return true;
                } catch (Throwable ignored) {}
            }
        }
        if (dispId > 0) {
            if (runQuietCmd(new String[]{"wm", "user-rotation", "-d", String.valueOf(dispId), "free"})) {
                return true;
            }
        }
        return runQuietCmd(new String[]{"wm", "user-rotation", "free"});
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
     * Returns one of: AWAKE_UNLOCKED, LOCKED_PIN, LOCKED_SWIPE, SCREEN_DOZING_OR_OFF, SCREEN_OFF_LOCKED_PIN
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
        restoreDisplayPowerIfOff();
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
            List<AccessibilityWindowInfo> wins = getInteractiveWindows(-1, true);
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
     * Includes live `physW`, `physH`, and `rotation` for exact coordinate mapping.
     */
    public String captureScreenshotJson(int maxWidth, int quality, boolean usePng) {
        Bitmap raw = null;
        Bitmap soft = null;
        Bitmap scaled = null;
        try {
            int activeDisp = resolveActiveDisplayId(-1);
            int[] metrics = getDisplayMetrics(activeDisp);

            raw = this.uiAutomation.takeScreenshot();
            if (raw == null) {
                return "{\"ok\":false,\"error\":\"UiAutomation.takeScreenshot returned null (secure window FLAG_SECURE or screen off)\"}";
            }
            int origW = raw.getWidth();
            int origH = raw.getHeight();
            int physW = metrics[0] > 0 ? metrics[0] : origW;
            int physH = metrics[1] > 0 ? metrics[1] : origH;
            int rotation = metrics[2];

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

            JsonWriter jw = new JsonWriter(b64.length() + 320);
            jw.beginObj()
                    .kv("ok", true)
                    .kv("origW", origW)
                    .kv("origH", origH)
                    .kv("physW", physW)
                    .kv("physH", physH)
                    .kv("rotation", rotation)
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
     * Grants READ_CLIPBOARD appops at most once per daemon lifetime (avoids spawning `appops` on every read).
     */
    private static void ensureClipboardAppopsOnce() {
        if (sClipboardAppopsGranted) return;
        synchronized (CompatBridge.class) {
            if (sClipboardAppopsGranted) return;
            sClipboardAppopsGranted = true;
            int uid = Process.myUid();
            if (uid == 0) {
                runQuietCmd(new String[]{"cmd", "appops", "set", "--uid", "0", "READ_CLIPBOARD", "allow"});
                runQuietCmd(new String[]{"cmd", "appops", "set", "com.android.shell", "READ_CLIPBOARD", "allow"});
            } else if (uid == 2000) {
                if (!runQuietCmd(new String[]{"cmd", "appops", "set", "com.android.shell", "READ_CLIPBOARD", "allow"})) {
                    runQuietCmd(new String[]{"appops", "set", "com.android.shell", "READ_CLIPBOARD", "allow"});
                }
            }
        }
    }

    private static boolean runQuietCmd(String[] cmd) {
        try {
            java.lang.Process p = Runtime.getRuntime().exec(cmd);
            return p.waitFor() == 0;
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static String[] clipboardCandidatePackages() {
        return Process.myUid() == 0
                ? new String[]{"root", "android", "com.android.shell"}
                : new String[]{"com.android.shell"};
    }

    /**
     * Reads primary clipboard text directly via Binder IClipboard across Android 10..17+
     * for both uid=2000 (com.android.shell) and uid=0 (root).
     */
    public static String getClipboardText() {
        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Object binder = smCls.getMethod("getService", String.class).invoke(null, "clipboard");
            if (binder == null) return "";
            Class<?> stubCls = Class.forName("android.content.IClipboard$Stub");
            Object icb = stubCls.getMethod("asInterface", IBinder.class).invoke(null, binder);

            ensureClipboardAppopsOnce();

            ClipData clip = null;
            for (String pkg : clipboardCandidatePackages()) {
                for (Method m : icb.getClass().getMethods()) {
                    if (!"getPrimaryClip".equals(m.getName())) continue;
                    Class<?>[] p = m.getParameterTypes();
                    Object[] callArgs = buildDynamicBinderArgs(p, null, pkg);
                    if (callArgs == null) continue;
                    try {
                        clip = (ClipData) m.invoke(icb, callArgs);
                        if (clip != null) break;
                    } catch (Throwable ignored) {}
                }
                if (clip != null) break;
            }
            if (clip != null && clip.getItemCount() > 0) {
                ClipData.Item item = clip.getItemAt(0);
                CharSequence cs = item.getText();
                if (cs != null) return cs.toString();
                String html = item.getHtmlText();
                return html != null ? html : "";
            }
        } catch (Throwable ignored) {}
        return "";
    }

    /**
     * Writes UTF-8 text directly to Android system clipboard via Binder IClipboard across Android 10..17+
     * for both uid=2000 (com.android.shell) and uid=0 (root).
     */
    public static boolean setClipboardText(String text) {
        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Object binder = smCls.getMethod("getService", String.class).invoke(null, "clipboard");
            if (binder == null) return false;
            Class<?> stubCls = Class.forName("android.content.IClipboard$Stub");
            Object icb = stubCls.getMethod("asInterface", IBinder.class).invoke(null, binder);

            ClipData clip = ClipData.newPlainText("droiddom", text == null ? "" : text);

            for (String pkg : clipboardCandidatePackages()) {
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
                + ",liveDisplayInfo=" + (sDisplayManagerService != null && mIDmGetDisplayInfo != null)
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

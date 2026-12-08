package dev.droiddom.agent;

import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.UiAutomation;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Point;
import android.graphics.Rect;
import android.media.MediaScannerConnection;
import android.net.Uri;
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
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;

import org.json.JSONObject;

import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.io.FileReader;
import java.io.InputStream;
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
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;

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
    private static Method mKeyEventSetDisplayId;
    private static Method mWinGetDisplayId;
    private static Field fSourceNodeId;

    private static Object sWindowManager;
    private static Method mIsKeyguardLocked;
    private static Method mIsKeyguardSecure;
    private static volatile Object sPowerManager;
    private static volatile Method mIsInteractive;
    private static volatile Method mPmWakeUp4;
    private static volatile Method mPmWakeUp3;
    private static final int WAKE_REASON_APPLICATION = 2;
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
    private static Field fDiType;
    private static Field fDiName;

    // Screen power control (Android 10..17+: DisplayControl + SurfaceControl reflection)
    public static final int POWER_MODE_OFF = 0;
    public static final int POWER_MODE_NORMAL = 2;
    private static final int DISPLAY_TYPE_VIRTUAL = 5;
    private static final String MIRROR_VIRTUAL_DISPLAY_NAME = "droiddom-live";
    private static final long DEFAULT_POWER_OFF_LEASE_MS = 120_000L;
    private static final long MIN_POWER_OFF_LEASE_MS = 15_000L;
    private static final Object DISPLAY_POWER_INIT_LOCK = new Object();
    private static volatile boolean sDisplayPowerInitDone = false;
    private static volatile boolean sDisplayControlLoadAttempted = false;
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
    private static Method mWmIsDisplayRotationFrozen;
    private static Method mWmIsRotationFrozen;

    // Daemon-wide lock serializing clip_get, clip_set, and injectTextAtFocus paste transactions
    private static final Object CLIPBOARD_LOCK = new Object();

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
            mKeyEventSetDisplayId = KeyEvent.class.getMethod("setDisplayId", int.class);
        } catch (Throwable ignored) {
            try {
                mKeyEventSetDisplayId = InputEvent.class.getMethod("setDisplayId", int.class);
            } catch (Throwable ignored2) {}
        }
        try {
            mWinGetDisplayId = AccessibilityWindowInfo.class.getMethod("getDisplayId");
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
            try {
                fDiType = diCls.getField("type");
            } catch (Throwable ignored) {}
            try {
                fDiName = diCls.getField("name");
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
                try {
                    mWmIsDisplayRotationFrozen = wmCls.getMethod("isDisplayRotationFrozen", int.class);
                } catch (Throwable ignored) {}
                try {
                    mWmIsRotationFrozen = wmCls.getMethod("isRotationFrozen");
                } catch (Throwable ignored) {}
            }

            Object pmBinder = getSvc.invoke(null, "power");
            if (pmBinder != null) {
                Class<?> ipmStub = Class.forName("android.os.IPowerManager$Stub");
                sPowerManager = ipmStub.getMethod("asInterface", IBinder.class).invoke(null, pmBinder);
                if (sPowerManager != null) {
                    Class<?> pmCls = sPowerManager.getClass();
                    try {
                        mIsInteractive = pmCls.getMethod("isInteractive");
                    } catch (Throwable ignored) {}
                    try {
                        mPmWakeUp4 = pmCls.getMethod("wakeUp", long.class, int.class, String.class, String.class);
                    } catch (Throwable ignored) {}
                    try {
                        mPmWakeUp3 = pmCls.getMethod("wakeUp", long.class, String.class, String.class);
                    } catch (Throwable ignored) {}
                }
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

    public static final class ClipboardReadResult {
        public final boolean ok;
        public final String text;
        public final long timestamp;
        public final boolean hasNonText;
        public final String label;
        public final ClipData rawClip;
        public final String err;

        private ClipboardReadResult(
                boolean ok,
                String text,
                long timestamp,
                boolean hasNonText,
                String label,
                ClipData rawClip,
                String err
        ) {
            this.ok = ok;
            this.text = text != null ? text : "";
            this.timestamp = timestamp;
            this.hasNonText = hasNonText;
            this.label = label != null ? label : "";
            this.rawClip = rawClip;
            this.err = err;
        }

        public static ClipboardReadResult success(String text) {
            return new ClipboardReadResult(true, text, 0L, false, "", null, null);
        }

        public static ClipboardReadResult success(
                String text,
                long timestamp,
                boolean hasNonText,
                String label,
                ClipData rawClip
        ) {
            return new ClipboardReadResult(true, text, timestamp, hasNonText, label, rawClip, null);
        }

        public static ClipboardReadResult failure(String err) {
            return new ClipboardReadResult(false, "", 0L, false, "", null,
                    (err != null && !err.isEmpty()) ? err : "CLIPBOARD_READ_FAILED");
        }
    }

    public static final class MediaScanResult {
        public final boolean scanned;
        public final String uri;
        public final String err;

        public MediaScanResult(boolean scanned, String uri, String err) {
            this.scanned = scanned;
            this.uri = uri != null ? uri : "";
            this.err = err;
        }
    }

    public static final class WakeResult {
        public final boolean ok;
        public final boolean wakeRequested;
        public final boolean interactive;
        public final boolean displayOn;
        public final String screenState;
        public final String err;

        public WakeResult(
                boolean ok,
                boolean wakeRequested,
                boolean interactive,
                boolean displayOn,
                String screenState,
                String err
        ) {
            this.ok = ok;
            this.wakeRequested = wakeRequested;
            this.interactive = interactive;
            this.displayOn = displayOn;
            this.screenState = screenState != null ? screenState : "SCREEN_DOZING_OR_OFF";
            this.err = err;
        }
    }

    private static final class PhysicalDisplayTarget {
        final String key;
        final Long physicalId;
        final IBinder token;
        final int logicalDisplayId;

        PhysicalDisplayTarget(String key, Long physicalId, IBinder token, int logicalDisplayId) {
            this.key = key;
            this.physicalId = physicalId;
            this.token = token;
            this.logicalDisplayId = logicalDisplayId;
        }
    }

    private final HandlerThread handlerThread;
    private final Handler binderHandler;
    private final UiAutomation uiAutomation;
    private final boolean nonToolMode;

    private volatile int lastActiveDisplayId = 0;

    // Display power state tracking (exact physical panel identity map + renewable safety lease)
    private final Object displayPowerLock = new Object();
    private final Map<String, PhysicalDisplayTarget> poweredOffPanels = new LinkedHashMap<>();
    private final long powerOffLeaseMs = parsePowerOffLeaseMs();
    private volatile long powerOffLeaseDeadlineMs = 0L;
    private volatile String lastDisplayPowerError = null;
    private volatile String lastRotateError = null;

    // Rotation freeze ownership tracking so DroidDOM restores auto-rotate on exit
    private final Object rotationLock = new Object();
    private final Set<Integer> frozenRotationDisplays = new LinkedHashSet<>();
    private volatile boolean rotationFrozenByDroidDom = false;

    // Atomic input preemption state for sub-millisecond automated gesture cancellation (X-BUG-P1-05)
    private final AtomicLong inputEpoch = new AtomicLong(0L);
    private final AtomicBoolean abortGesture = new AtomicBoolean(false);
    private final Object activeGestureLock = new Object();
    private boolean autoGestureActive = false;
    private boolean autoGestureCancelEmitted = false;
    private long autoGestureDownTime = -1L;
    private int autoGestureDisplayId = 0;
    private float autoGestureLastX = 0.0f;
    private float autoGestureLastY = 0.0f;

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
        restoreRotationIfFrozenByDroidDom();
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

    public boolean hasDisplay(int displayId) {
        if (displayId < 0) return false;
        int[] ids = getDisplayIds();
        for (int id : ids) {
            if (id == displayId) return true;
        }
        return false;
    }

    private static boolean isMirrorVirtualDisplay(int displayId) {
        Object di = getRawDisplayInfo(displayId);
        if (di == null) return false;
        if (fDiName != null) {
            try {
                Object name = fDiName.get(di);
                if (MIRROR_VIRTUAL_DISPLAY_NAME.equals(name)) {
                    return true;
                }
            } catch (Throwable ignored) {}
        }
        return false;
    }

    private static boolean isVirtualDisplay(int displayId) {
        Object di = getRawDisplayInfo(displayId);
        if (di == null) return false;
        if (fDiType != null) {
            try {
                return fDiType.getInt(di) == DISPLAY_TYPE_VIRTUAL;
            } catch (Throwable ignored) {}
        }
        return false;
    }

    public int resolveActiveDisplayId(int requestedDisplayId) {
        if (requestedDisplayId >= 0) {
            if (!hasDisplay(requestedDisplayId)) {
                return -1;
            }
            this.lastActiveDisplayId = requestedDisplayId;
            return requestedDisplayId;
        }
        int[] ids = getDisplayIds();
        int firstNonVirtual = -1;
        int firstNonMirror = -1;
        // Pass 1: prefer a non-virtual physical display that is STATE_ON
        for (int id : ids) {
            if (isMirrorVirtualDisplay(id)) continue;
            if (firstNonMirror < 0) firstNonMirror = id;
            boolean virtualDisp = isVirtualDisplay(id);
            if (!virtualDisp && firstNonVirtual < 0) firstNonVirtual = id;
            if (!virtualDisp) {
                int[] m = getDisplayMetrics(id);
                if (m[3] == Display.STATE_ON) {
                    this.lastActiveDisplayId = id;
                    return id;
                }
            }
        }
        // Pass 2: fallback to any non-virtual display (e.g., display 0 when phone is sleeping)
        if (firstNonVirtual >= 0) {
            this.lastActiveDisplayId = firstNonVirtual;
            return firstNonVirtual;
        }
        // Pass 3: any non-mirror display
        int fallback = firstNonMirror >= 0 ? firstNonMirror : (ids.length > 0 ? ids[0] : 0);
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

    public static int getWindowDisplayId(AccessibilityWindowInfo win) {
        if (win == null || mWinGetDisplayId == null) return -1;
        try {
            Object v = mWinGetDisplayId.invoke(win);
            if (v instanceof Integer) return (Integer) v;
        } catch (Throwable ignored) {}
        return -1;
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
        boolean queriedAllDisplays = false;
        if (mGetWindowsOnAllDisplays != null) {
            try {
                Object raw = mGetWindowsOnAllDisplays.invoke(this.uiAutomation);
                if (raw instanceof SparseArray) {
                    queriedAllDisplays = true;
                    SparseArray<List<AccessibilityWindowInfo>> perDisplay =
                            (SparseArray<List<AccessibilityWindowInfo>>) raw;
                    if (targetDisplayId >= 0) {
                        for (int i = 0; i < perDisplay.size(); i++) {
                            int dispKey = perDisplay.keyAt(i);
                            List<AccessibilityWindowInfo> list = perDisplay.valueAt(i);
                            if (list == null) continue;
                            if (dispKey == targetDisplayId) {
                                result.addAll(list);
                            } else {
                                TreeCollector.safeRecycleWindows(list);
                            }
                        }
                    } else {
                        for (int i = 0; i < perDisplay.size(); i++) {
                            List<AccessibilityWindowInfo> list = perDisplay.valueAt(i);
                            if (list != null) result.addAll(list);
                        }
                    }
                }
            } catch (Throwable ignored) {}
        }
        // Only fall back to global getWindows() when getWindowsOnAllDisplays wasn't used
        // (or when requesting all displays < 0). NEVER fall back to global tree for a missing/empty explicit displayId!
        if (result.isEmpty() && (!queriedAllDisplays || targetDisplayId < 0)) {
            try {
                List<AccessibilityWindowInfo> list = this.uiAutomation.getWindows();
                if (list != null) {
                    if (targetDisplayId < 0) {
                        result.addAll(list);
                    } else {
                        for (AccessibilityWindowInfo w : list) {
                            int wDisp = getWindowDisplayId(w);
                            if (wDisp == targetDisplayId || (wDisp < 0 && targetDisplayId == 0)) {
                                result.add(w);
                            } else {
                                TreeCollector.safeRecycleWindow(w);
                            }
                        }
                    }
                }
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
            java.lang.Process p = null;
            try {
                ProcessBuilder pb = new ProcessBuilder("/system/bin/getprop", "ro.serialno");
                pb.redirectError(new File("/dev/null"));
                p = pb.start();
                try {
                    p.getOutputStream().close();
                } catch (Throwable ignored) {}
                if (p.waitFor(2L, TimeUnit.SECONDS)) {
                    try (BufferedReader br = new BufferedReader(
                            new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                        String line = br.readLine();
                        if (line != null) serial = line.trim();
                    }
                } else {
                    p.destroyForcibly();
                    try {
                        p.waitFor(200L, TimeUnit.MILLISECONDS);
                    } catch (Throwable ignored) {}
                }
            } catch (Throwable ignored) {
                if (p != null) {
                    try {
                        p.destroyForcibly();
                    } catch (Throwable ignored2) {}
                }
            }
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
        if (dispId >= 0 && mMotionEventSetDisplayId != null) {
            try {
                mMotionEventSetDisplayId.invoke(ev, dispId);
            } catch (Throwable ignored) {}
        }
    }

    private static void applyDisplayId(KeyEvent ev, int dispId) {
        if (dispId >= 0 && mKeyEventSetDisplayId != null) {
            try {
                mKeyEventSetDisplayId.invoke(ev, dispId);
            } catch (Throwable ignored) {}
        }
    }

    public boolean injectTap(float x, float y) {
        return injectTap(x, y, this.lastActiveDisplayId);
    }

    public boolean injectTap(float x, float y, int dispId) {
        int targetDisp = dispId >= 0 ? dispId : this.lastActiveDisplayId;
        long now = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(now, now, MotionEvent.ACTION_DOWN, x, y, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(down, targetDisp);
        boolean ok1 = this.uiAutomation.injectInputEvent(down, true);
        down.recycle();

        long upTime = Math.max(now, SystemClock.uptimeMillis());
        MotionEvent up = MotionEvent.obtain(now, upTime, MotionEvent.ACTION_UP, x, y, 0);
        up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(up, targetDisp);
        boolean ok2 = this.uiAutomation.injectInputEvent(up, true);
        up.recycle();
        return ok1 && ok2;
    }

    public static final int SET_TEXT_OK = 1;
    public static final int SET_TEXT_FAILED = 0;
    public static final int SET_TEXT_STALE = -1;

    public long getInputEpoch() {
        return this.inputEpoch.get();
    }

    public boolean isAbortGesture() {
        return this.abortGesture.get();
    }

    /**
     * Immediately preempts any in-flight automated multi-step gesture (`swipe` / `long_press`):
     * increments atomic inputEpoch, sets abortGesture=true, wakes sleeping gesture loops in <1ms,
     * and emits MotionEvent.ACTION_CANCEL if an automated touch gesture is currently active.
     */
    public long abortInput() {
        long newEpoch = this.inputEpoch.incrementAndGet();
        this.abortGesture.set(true);
        long cancelDownTime = -1L;
        int cancelDispId = 0;
        float cancelX = 0.0f;
        float cancelY = 0.0f;
        boolean shouldEmitCancel = false;
        synchronized (activeGestureLock) {
            if (autoGestureActive && !autoGestureCancelEmitted && autoGestureDownTime >= 0L) {
                shouldEmitCancel = true;
                autoGestureCancelEmitted = true;
                cancelDownTime = autoGestureDownTime;
                cancelDispId = autoGestureDisplayId;
                cancelX = autoGestureLastX;
                cancelY = autoGestureLastY;
            }
            activeGestureLock.notifyAll();
        }
        if (shouldEmitCancel) {
            emitTouchCancelEvent(cancelDownTime, cancelX, cancelY, cancelDispId);
        }
        return newEpoch;
    }

    /**
     * Preempts an active automated gesture when an explicit human touch-down arrives,
     * ensuring the automated swipe/long-press releases INPUT_LOCK in <1ms.
     */
    public boolean preemptActiveAutomatedGesture() {
        boolean active;
        synchronized (activeGestureLock) {
            active = autoGestureActive;
        }
        if (active) {
            abortInput();
            return true;
        }
        return false;
    }

    private void emitTouchCancelEvent(long downTime, float x, float y, int dispId) {
        long evTime = Math.max(downTime, SystemClock.uptimeMillis());
        MotionEvent cancel = MotionEvent.obtain(downTime, evTime, MotionEvent.ACTION_CANCEL, x, y, 0);
        cancel.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(cancel, dispId);
        try {
            this.uiAutomation.injectInputEvent(cancel, true);
        } finally {
            cancel.recycle();
        }
    }

    private long beginAutomatedGesture() {
        synchronized (activeGestureLock) {
            this.abortGesture.set(false);
            return this.inputEpoch.get();
        }
    }

    private boolean isGestureAborted(long expectedEpoch) {
        return this.abortGesture.get() || this.inputEpoch.get() != expectedEpoch;
    }

    private boolean registerAutomatedGestureDown(long downTime, int dispId, float x, float y, long expectedEpoch) {
        synchronized (activeGestureLock) {
            if (isGestureAborted(expectedEpoch)) {
                autoGestureActive = false;
                autoGestureCancelEmitted = true;
                autoGestureDownTime = -1L;
                return false;
            }
            autoGestureActive = true;
            autoGestureCancelEmitted = false;
            autoGestureDownTime = downTime;
            autoGestureDisplayId = dispId;
            autoGestureLastX = x;
            autoGestureLastY = y;
            return true;
        }
    }

    private boolean sleepInterruptibleForGesture(long durationMs, long expectedEpoch) {
        if (durationMs <= 0L) {
            return !isGestureAborted(expectedEpoch);
        }
        long deadline = SystemClock.uptimeMillis() + durationMs;
        synchronized (activeGestureLock) {
            while (!isGestureAborted(expectedEpoch) && !autoGestureCancelEmitted) {
                long rem = deadline - SystemClock.uptimeMillis();
                if (rem <= 0L) {
                    return true;
                }
                try {
                    activeGestureLock.wait(rem);
                } catch (InterruptedException ie) {
                    Thread.currentThread().interrupt();
                    return false;
                }
            }
            return false;
        }
    }

    private void cancelAutomatedGestureIfNeeded(long downTime, float x, float y, int dispId) {
        boolean needCancel;
        synchronized (activeGestureLock) {
            needCancel = !autoGestureCancelEmitted;
            autoGestureCancelEmitted = true;
            autoGestureActive = false;
            autoGestureDownTime = -1L;
        }
        if (needCancel) {
            emitTouchCancelEvent(downTime, x, y, dispId);
        }
    }

    public boolean injectLongPress(int x, int y, int durationMs) {
        return injectLongPress((float) x, (float) y, durationMs, this.lastActiveDisplayId);
    }

    public boolean injectLongPress(float x, float y, int durationMs, int dispId) {
        int targetDisp = dispId >= 0 ? dispId : this.lastActiveDisplayId;
        int clampedMs = Math.max(100, Math.min(5000, durationMs));
        long myEpoch = beginAutomatedGesture();

        long downTime = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, x, y, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(down, targetDisp);
        if (!this.uiAutomation.injectInputEvent(down, true)) {
            down.recycle();
            return false;
        }
        down.recycle();

        if (!registerAutomatedGestureDown(downTime, targetDisp, x, y, myEpoch)) {
            emitTouchCancelEvent(downTime, x, y, targetDisp);
            return false;
        }

        boolean sleptCleanly = sleepInterruptibleForGesture(clampedMs, myEpoch);
        boolean shouldFinishUp;
        boolean needCancel = false;
        synchronized (activeGestureLock) {
            if (!sleptCleanly || isGestureAborted(myEpoch) || autoGestureCancelEmitted) {
                shouldFinishUp = false;
                needCancel = !autoGestureCancelEmitted;
                autoGestureCancelEmitted = true;
            } else {
                shouldFinishUp = true;
            }
            autoGestureActive = false;
            autoGestureDownTime = -1L;
        }
        if (!shouldFinishUp) {
            if (needCancel) {
                emitTouchCancelEvent(downTime, x, y, targetDisp);
            }
            return false;
        }

        long endTime = Math.max(downTime + 1, SystemClock.uptimeMillis());
        MotionEvent end = MotionEvent.obtain(downTime, endTime, MotionEvent.ACTION_UP, x, y, 0);
        end.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(end, targetDisp);
        boolean ok = this.uiAutomation.injectInputEvent(end, true);
        end.recycle();
        return ok;
    }

    public boolean injectSwipe(float x1, float y1, float x2, float y2, int durationMs) {
        return injectSwipe(x1, y1, x2, y2, durationMs, this.lastActiveDisplayId);
    }

    public boolean injectSwipe(float x1, float y1, float x2, float y2, int durationMs, int dispId) {
        int targetDisp = dispId >= 0 ? dispId : this.lastActiveDisplayId;
        int clampedMs = Math.max(30, Math.min(5000, durationMs));
        int steps = Math.max(4, Math.min(200, clampedMs / 12));
        long myEpoch = beginAutomatedGesture();

        long downTime = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, x1, y1, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(down, targetDisp);
        if (!this.uiAutomation.injectInputEvent(down, true)) {
            down.recycle();
            return false;
        }
        down.recycle();

        if (!registerAutomatedGestureDown(downTime, targetDisp, x1, y1, myEpoch)) {
            emitTouchCancelEvent(downTime, x1, y1, targetDisp);
            return false;
        }

        float lastX = x1;
        float lastY = y1;
        long stepSleepMs = Math.max(1L, clampedMs / steps);
        for (int i = 1; i <= steps; i++) {
            if (isGestureAborted(myEpoch)) {
                cancelAutomatedGestureIfNeeded(downTime, lastX, lastY, targetDisp);
                return false;
            }
            float t = (float) i / (float) steps;
            float eased = 1.0f - (1.0f - t) * (1.0f - t);
            float cx = x1 + (x2 - x1) * eased;
            float cy = y1 + (y2 - y1) * eased;
            if (!sleepInterruptibleForGesture(stepSleepMs, myEpoch)) {
                cancelAutomatedGestureIfNeeded(downTime, lastX, lastY, targetDisp);
                return false;
            }
            boolean abortNow = false;
            boolean needCancelNow = false;
            synchronized (activeGestureLock) {
                if (isGestureAborted(myEpoch) || autoGestureCancelEmitted) {
                    abortNow = true;
                    needCancelNow = !autoGestureCancelEmitted;
                    autoGestureCancelEmitted = true;
                    autoGestureActive = false;
                    autoGestureDownTime = -1L;
                } else {
                    autoGestureLastX = cx;
                    autoGestureLastY = cy;
                }
            }
            if (abortNow) {
                if (needCancelNow) {
                    emitTouchCancelEvent(downTime, lastX, lastY, targetDisp);
                }
                return false;
            }
            lastX = cx;
            lastY = cy;
            long evTime = Math.max(downTime, SystemClock.uptimeMillis());
            MotionEvent move = MotionEvent.obtain(downTime, evTime, MotionEvent.ACTION_MOVE, cx, cy, 0);
            move.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            applyDisplayId(move, targetDisp);
            this.uiAutomation.injectInputEvent(move, false);
            move.recycle();
        }

        boolean shouldFinishUp;
        boolean needCancel = false;
        synchronized (activeGestureLock) {
            if (isGestureAborted(myEpoch) || autoGestureCancelEmitted) {
                shouldFinishUp = false;
                needCancel = !autoGestureCancelEmitted;
                autoGestureCancelEmitted = true;
            } else {
                shouldFinishUp = true;
            }
            autoGestureActive = false;
            autoGestureDownTime = -1L;
        }
        if (!shouldFinishUp) {
            if (needCancel) {
                emitTouchCancelEvent(downTime, lastX, lastY, targetDisp);
            }
            return false;
        }

        long upTime = Math.max(downTime, SystemClock.uptimeMillis());
        MotionEvent up = MotionEvent.obtain(downTime, upTime, MotionEvent.ACTION_UP, x2, y2, 0);
        up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        applyDisplayId(up, targetDisp);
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
        return injectKeyCode(keyCode, 0, -1);
    }

    public boolean injectKeyCode(int keyCode, int metaState) {
        return injectKeyCode(keyCode, metaState, -1);
    }

    public boolean injectKeyCode(int keyCode, int metaState, int dispId) {
        int normalizedMeta = metaState != 0 ? KeyEvent.normalizeMetaState(metaState) : 0;
        long downTime = SystemClock.uptimeMillis();
        KeyEvent down = new KeyEvent(downTime, downTime, KeyEvent.ACTION_DOWN, keyCode, 0, normalizedMeta,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD);
        applyDisplayId(down, dispId);
        boolean ok1 = this.uiAutomation.injectInputEvent(down, true);
        KeyEvent up = new KeyEvent(downTime, Math.max(downTime, SystemClock.uptimeMillis()), KeyEvent.ACTION_UP,
                keyCode, 0, normalizedMeta, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD);
        applyDisplayId(up, dispId);
        boolean ok2 = this.uiAutomation.injectInputEvent(up, true);
        return ok1 && ok2;
    }

    /**
     * Injects UTF-8 text at the current cursor position (used by Live Deck keyboard / IME / paste).
     * Uses virtual KeyEvents for pure ASCII chunks (fast, preserves clipboard; aborts on first
     * rejected event without duplicating prefixes), falls back to clipboard + KEYCODE_PASTE (279)
     * while preserving & restoring prior clipboard text, or inserts at the current selection in
     * the focused editable node.
     */
    public boolean injectTextAtFocus(String text) {
        if (text == null || text.isEmpty()) return true;

        int targetDisp = resolveActiveDisplayId(-1);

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
                    boolean anyCharInjected = false;
                    boolean rejected = false;
                    List<KeyEvent> heldModifiers = new ArrayList<>(4);
                    for (KeyEvent ev : events) {
                        applyDisplayId(ev, targetDisp);
                        if (!this.uiAutomation.injectInputEvent(ev, true)) {
                            rejected = true;
                            break;
                        }
                        int kc = ev.getKeyCode();
                        if (KeyEvent.isModifierKey(kc)) {
                            if (ev.getAction() == KeyEvent.ACTION_DOWN) {
                                heldModifiers.add(ev);
                            } else if (ev.getAction() == KeyEvent.ACTION_UP) {
                                for (int m = heldModifiers.size() - 1; m >= 0; m--) {
                                    if (heldModifiers.get(m).getKeyCode() == kc) {
                                        heldModifiers.remove(m);
                                        break;
                                    }
                                }
                            }
                        } else {
                            anyCharInjected = true;
                        }
                    }
                    if (!rejected) {
                        return true;
                    }
                    // Release any held modifier keys before returning or falling back
                    for (int m = heldModifiers.size() - 1; m >= 0; m--) {
                        KeyEvent downMod = heldModifiers.get(m);
                        long upNow = Math.max(downMod.getDownTime(), SystemClock.uptimeMillis());
                        KeyEvent upMod = new KeyEvent(downMod.getDownTime(), upNow, KeyEvent.ACTION_UP,
                                downMod.getKeyCode(), 0, 0, downMod.getDeviceId(), downMod.getScanCode(),
                                downMod.getFlags(), downMod.getSource());
                        applyDisplayId(upMod, targetDisp);
                        try {
                            this.uiAutomation.injectInputEvent(upMod, true);
                        } catch (Throwable ignored2) {}
                    }
                    if (anyCharInjected) {
                        // At least one character was injected; abort instead of replaying full text via paste
                        return false;
                    }
                }
            } catch (Throwable ignored) {}
        }

        // Universal Unicode / CJK / IME / multiline path serialized on CLIPBOARD_LOCK:
        // save full ClipData -> set temp payload -> KEYCODE_PASTE (explicit displayId) -> conditional restore
        synchronized (CLIPBOARD_LOCK) {
            ClipboardReadResult priorClip = getClipboardDetailedLocked();
            boolean hadPriorContent = priorClip.ok
                    && (priorClip.rawClip != null || !priorClip.text.isEmpty() || priorClip.hasNonText);
            boolean shouldAttemptRestore = priorClip.ok
                    && (priorClip.rawClip != null
                        || (!priorClip.hasNonText && !text.equals(priorClip.text)));
            String tempLabel = "droiddom_paste_" + SystemClock.elapsedRealtimeNanos();
            ClipData tempClip = ClipData.newPlainText(tempLabel, text);
            if (setPrimaryClipLocked(tempClip)) {
                boolean pasted = false;
                try {
                    pasted = injectKeyCode(279, 0, targetDisp); // KeyEvent.KEYCODE_PASTE
                    if (pasted && shouldAttemptRestore) {
                        // Brief settle so the target app finishes reading clipboard asynchronously
                        sleepQuietly(120L);
                    }
                } finally {
                    if (shouldAttemptRestore) {
                        // Restore ONLY if current clipboard still holds our temporary paste payload
                        // so concurrent user copies are never clobbered, and NEVER wipe non-text with "".
                        ClipboardReadResult currentClip = getClipboardDetailedLocked();
                        boolean stillOurs = currentClip.ok
                                && !currentClip.hasNonText
                                && text.equals(currentClip.text)
                                && (tempLabel.equals(currentClip.label)
                                    || currentClip.label.isEmpty());
                        if (stillOurs) {
                            if (priorClip.rawClip != null) {
                                setPrimaryClipLocked(priorClip.rawClip);
                            } else if (!priorClip.hasNonText) {
                                if (!priorClip.text.isEmpty()) {
                                    setClipboardTextLocked(priorClip.text);
                                } else if (!hadPriorContent) {
                                    clearPrimaryClipOrEmptyLocked();
                                }
                            }
                        }
                    }
                }
                if (pasted) {
                    return true;
                }
            }
        }

        // Final fallback: find currently input-focused editable node and insert at current selection
        AccessibilityNodeInfo focused = null;
        try {
            focused = this.uiAutomation.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
            if (focused != null && focused.isEditable()) {
                CharSequence existing = focused.getText();
                String cur = existing != null ? existing.toString() : "";
                int len = cur.length();
                int selStart = focused.getTextSelectionStart();
                int selEnd = focused.getTextSelectionEnd();
                String updated;
                int newCaret;
                if (selStart >= 0 && selEnd >= 0) {
                    int lo = Math.max(0, Math.min(len, Math.min(selStart, selEnd)));
                    int hi = Math.max(0, Math.min(len, Math.max(selStart, selEnd)));
                    updated = cur.substring(0, lo) + text + cur.substring(hi);
                    newCaret = lo + text.length();
                } else if (selStart >= 0 && selStart <= len) {
                    updated = cur.substring(0, selStart) + text + cur.substring(selStart);
                    newCaret = selStart + text.length();
                } else {
                    updated = cur + text;
                    newCaret = updated.length();
                }
                Bundle args = new Bundle();
                args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, updated);
                boolean setOk = focused.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
                if (setOk) {
                    try {
                        Bundle selArgs = new Bundle();
                        selArgs.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, newCaret);
                        selArgs.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, newCaret);
                        focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, selArgs);
                    } catch (Throwable ignored2) {}
                }
                return setOk;
            }
        } catch (Throwable ignored) {
        } finally {
            TreeCollector.safeRecycle(focused);
        }

        return false;
    }

    /**
     * Supports Native EditText, Jetpack Compose BasicTextField, Flutter EditableText, and WebView <input>.
     * If direct ACTION_SET_TEXT returns false (common on unfocused Flutter/WebView virtual inputs),
     * clicks/focuses the element first to materialize the InputConnection, waits 45ms, and retries.
     */
    public boolean setNodeTextSmart(AccessibilityNodeInfo node, String text) {
        return setNodeTextSmart(node, text, this.lastActiveDisplayId);
    }

    public boolean setNodeTextSmart(AccessibilityNodeInfo node, String text, int dispId) {
        return setNodeTextSmartChecked(node, text, dispId, null, null, 0L, null) == SET_TEXT_OK;
    }

    /**
     * Epoch-fenced variant of setNodeTextSmart: before falling back to coordinate injectTap or retrying
     * ACTION_SET_TEXT, re-verifies under synchronized(collector) that snapshot epoch & display still match.
     * Returns SET_TEXT_OK (1), SET_TEXT_FAILED (0), or SET_TEXT_STALE (-1).
     */
    public int setNodeTextSmartChecked(
            AccessibilityNodeInfo node,
            String text,
            int dispId,
            TreeCollector.LiveNode liveNode,
            TreeCollector collector,
            long expectedEpoch,
            Object inputLock
    ) {
        Bundle args = new Bundle();
        args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text);
        node.performAction(AccessibilityNodeInfo.ACTION_FOCUS);
        if (node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)) {
            return SET_TEXT_OK;
        }
        // Re-verify epoch/display before fallback click or coordinate tap
        if (collector != null && expectedEpoch > 0L) {
            synchronized (collector) {
                if (collector.getEpoch() != expectedEpoch
                        || (liveNode != null && !collector.isDisplayCurrent(liveNode))) {
                    return SET_TEXT_STALE;
                }
            }
        }
        // Fallback for Flutter TextInputPlugin & Chromium WebView inputs that require active focus first
        if (!node.performAction(AccessibilityNodeInfo.ACTION_CLICK)) {
            Rect r = new Rect();
            node.getBoundsInScreen(r);
            if (inputLock != null) {
                synchronized (inputLock) {
                    if (collector != null && expectedEpoch > 0L) {
                        synchronized (collector) {
                            if (collector.getEpoch() != expectedEpoch
                                    || (liveNode != null && !collector.isDisplayCurrent(liveNode))) {
                                return SET_TEXT_STALE;
                            }
                        }
                    }
                    injectTap(r.exactCenterX(), r.exactCenterY(), dispId);
                }
            } else {
                if (collector != null && expectedEpoch > 0L) {
                    synchronized (collector) {
                        if (collector.getEpoch() != expectedEpoch
                                || (liveNode != null && !collector.isDisplayCurrent(liveNode))) {
                            return SET_TEXT_STALE;
                        }
                    }
                }
                injectTap(r.exactCenterX(), r.exactCenterY(), dispId);
            }
        }
        try {
            Thread.sleep(45);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
        if (collector != null && expectedEpoch > 0L) {
            synchronized (collector) {
                if (collector.getEpoch() != expectedEpoch
                        || (liveNode != null && !collector.isDisplayCurrent(liveNode))) {
                    return SET_TEXT_STALE;
                }
            }
        }
        node.refresh();
        return node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args) ? SET_TEXT_OK : SET_TEXT_FAILED;
    }

    private static Object getPowerManagerService() {
        Object pm = sPowerManager;
        if (pm != null) return pm;
        synchronized (CompatBridge.class) {
            pm = sPowerManager;
            if (pm != null) return pm;
            try {
                Class<?> smCls = Class.forName("android.os.ServiceManager");
                Object pmBinder = smCls.getMethod("getService", String.class).invoke(null, "power");
                if (pmBinder == null) return null;
                Class<?> ipmStub = Class.forName("android.os.IPowerManager$Stub");
                pm = ipmStub.getMethod("asInterface", IBinder.class).invoke(null, pmBinder);
                if (pm != null) {
                    Class<?> pmCls = pm.getClass();
                    if (mIsInteractive == null) {
                        try {
                            mIsInteractive = pmCls.getMethod("isInteractive");
                        } catch (Throwable ignored) {}
                    }
                    if (mPmWakeUp4 == null) {
                        try {
                            mPmWakeUp4 = pmCls.getMethod("wakeUp", long.class, int.class, String.class, String.class);
                        } catch (Throwable ignored) {}
                    }
                    if (mPmWakeUp3 == null) {
                        try {
                            mPmWakeUp3 = pmCls.getMethod("wakeUp", long.class, String.class, String.class);
                        } catch (Throwable ignored) {}
                    }
                    sPowerManager = pm;
                }
            } catch (Throwable ignored) {}
            return sPowerManager;
        }
    }

    public static boolean isScreenInteractive() {
        Object pm = getPowerManagerService();
        Method isInt = mIsInteractive;
        if (pm != null && isInt != null) {
            try {
                Object v = isInt.invoke(pm);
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
            return !this.poweredOffPanels.isEmpty();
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
            if (!this.poweredOffPanels.isEmpty()) {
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
            if (this.poweredOffPanels.isEmpty()) return false;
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

    private static boolean loadAndroidServersLibrary(Class<?> displayControlCls) {
        Runtime rt = Runtime.getRuntime();
        // Path 1 (scrcpy Android 14..17): Runtime.loadLibrary0(Class<?>, String)
        try {
            Method m = Runtime.class.getDeclaredMethod("loadLibrary0", Class.class, String.class);
            m.setAccessible(true);
            m.invoke(rt, displayControlCls, "android_servers");
            return true;
        } catch (Throwable ignored) {}
        // Path 2: Runtime.loadLibrary0(ClassLoader, String)
        try {
            Method m = Runtime.class.getDeclaredMethod("loadLibrary0", ClassLoader.class, String.class);
            m.setAccessible(true);
            m.invoke(rt, displayControlCls.getClassLoader(), "android_servers");
            return true;
        } catch (Throwable ignored) {}
        // Path 3: Runtime.loadLibrary0(ClassLoader, Class<?>, String)
        try {
            Method m = Runtime.class.getDeclaredMethod(
                    "loadLibrary0", ClassLoader.class, Class.class, String.class);
            m.setAccessible(true);
            m.invoke(rt, displayControlCls.getClassLoader(), displayControlCls, "android_servers");
            return true;
        } catch (Throwable ignored) {}
        // Path 4: direct System.loadLibrary fallback
        try {
            System.loadLibrary("android_servers");
            return true;
        } catch (Throwable ignored) {}
        return false;
    }

    /**
     * Loads libandroid_servers.so for a candidate DisplayControl class and verifies JNI binding
     * with a benign getPhysicalDisplayIds() probe before caching. Returns false if load/probe fails
     * so loadDisplayControlClass() cleanly falls through to ClassLoaderFactory / PathClassLoader.
     */
    private static boolean verifyDisplayControlCandidate(Class<?> dcCls) {
        if (dcCls == null) return false;
        boolean libLoaded = loadAndroidServersLibrary(dcCls);
        Method getIds = findMethodAccessible(dcCls, "getPhysicalDisplayIds");
        if (getIds != null) {
            try {
                Object res = getIds.invoke(null);
                return res instanceof long[];
            } catch (Throwable ignored) {
                return false;
            }
        }
        return libLoaded && findMethodAccessible(dcCls, "setDisplayPowerMode", IBinder.class, int.class) != null;
    }

    private static Class<?> loadDisplayControlClass() {
        // 1. Already visible in system/boot classloader
        try {
            Class<?> dcCls = Class.forName("com.android.server.display.DisplayControl");
            if (verifyDisplayControlCandidate(dcCls)) {
                return dcCls;
            }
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
                if (verifyDisplayControlCandidate(dcCls)) {
                    return dcCls;
                }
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
            if (verifyDisplayControlCandidate(dcCls)) {
                return dcCls;
            }
        } catch (Throwable ignored) {}

        return null;
    }

    private static void ensureDisplayControlLoaded() {
        if (sDisplayControlLoadAttempted) return;
        synchronized (DISPLAY_POWER_INIT_LOCK) {
            if (sDisplayControlLoadAttempted) return;
            sDisplayControlLoadAttempted = true;
            Class<?> dcCls = loadDisplayControlClass();
            if (dcCls != null) {
                sDisplayControlClass = dcCls;
                mDcGetPhysicalDisplayIds = findMethodAccessible(dcCls, "getPhysicalDisplayIds");
                mDcGetPhysicalDisplayToken = findMethodAccessible(dcCls, "getPhysicalDisplayToken", long.class);
                mDcSetDisplayPowerMode = findMethodAccessible(dcCls, "setDisplayPowerMode", IBinder.class, int.class);
            }
        }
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

            // On Android 14+ (API 34+), or if SurfaceControl lacks power/token methods, load DisplayControl
            if (Build.VERSION.SDK_INT >= 34
                    || mScSetDisplayPowerMode == null
                    || (mScGetPhysicalDisplayIds == null && mScGetInternalDisplayToken == null)) {
                ensureDisplayControlLoaded();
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

    private int countNonVirtualDisplays() {
        int[] ids = getDisplayIds();
        int count = 0;
        for (int id : ids) {
            if (!isMirrorVirtualDisplay(id) && !isVirtualDisplay(id)) {
                count++;
            }
        }
        return count;
    }

    private static PhysicalDisplayTarget resolvePhysicalDisplayTarget(
            int displayId,
            int nonVirtualDisplayCount,
            String[] errOut
    ) {
        ensureDisplayPowerReflection();
        // 1. Exact physical ID mapped from live DisplayInfo (REQUIRED for non-default or multi-panel devices)
        Long physId = extractPhysicalDisplayIdFromInfo(displayId);
        if (physId != null) {
            IBinder tok = getPhysicalDisplayTokenById(physId);
            if (tok != null) {
                return new PhysicalDisplayTarget("phys:" + physId, physId, tok, displayId);
            }
            if (errOut != null && errOut.length > 0) {
                errOut[0] = "Physical display token lookup failed for display " + displayId
                        + " (physId=" + physId + ", sdk=" + Build.VERSION.SDK_INT
                        + ", dc=" + (sDisplayControlClass != null) + ")";
            }
            return null;
        }
        if (displayId > 0) {
            // Never guess ids[displayId] or ids[0] for an unmapped non-default display
            if (errOut != null && errOut.length > 0) {
                errOut[0] = "No exact physical display mapping found for non-default display "
                        + displayId + " (sdk=" + Build.VERSION.SDK_INT + ")";
            }
            return null;
        }
        // 2. Default display (displayId <= 0): allow fallback ONLY when physical panel mapping is unambiguous
        long[] ids = getPhysicalDisplayIds();
        if (ids != null && ids.length > 0) {
            if (ids.length > 1) {
                if (errOut != null && errOut.length > 0) {
                    errOut[0] = "Ambiguous physical display mapping for display " + displayId
                            + " (" + ids.length + " physical panels found without DisplayInfo mapping)";
                }
                return null;
            }
            IBinder tok = getPhysicalDisplayTokenById(ids[0]);
            if (tok != null) {
                return new PhysicalDisplayTarget("phys:" + ids[0], ids[0], tok, displayId);
            }
        }
        if (nonVirtualDisplayCount > 1) {
            if (errOut != null && errOut.length > 0) {
                errOut[0] = "Ambiguous physical display mapping for display " + displayId
                        + " (" + nonVirtualDisplayCount + " logical displays without physical ID mapping)";
            }
            return null;
        }
        // 3. Android 10..13 single-panel fallback: SurfaceControl.getInternalDisplayToken()
        if (mScGetInternalDisplayToken != null) {
            try {
                Object tok = mScGetInternalDisplayToken.invoke(null);
                if (tok instanceof IBinder) {
                    IBinder b = (IBinder) tok;
                    return new PhysicalDisplayTarget("internal:" + System.identityHashCode(b), null, b, displayId);
                }
            } catch (Throwable ignored) {}
        }
        // 4. Legacy single-panel fallback: SurfaceControl.getBuiltInDisplay(0)
        if (mScGetBuiltInDisplay != null) {
            try {
                Object tok = mScGetBuiltInDisplay.invoke(null, 0);
                if (tok instanceof IBinder) {
                    IBinder b = (IBinder) tok;
                    return new PhysicalDisplayTarget("builtin:0:" + System.identityHashCode(b), null, b, displayId);
                }
            } catch (Throwable ignored) {}
        }
        if (errOut != null && errOut.length > 0) {
            errOut[0] = "Cannot resolve physical display token for display "
                    + displayId + " (sdk=" + Build.VERSION.SDK_INT
                    + ", dc=" + (sDisplayControlClass != null) + ")";
        }
        return null;
    }

    public static IBinder resolvePhysicalDisplayToken(int displayId) {
        PhysicalDisplayTarget target = resolvePhysicalDisplayTarget(displayId, 1, null);
        return target != null ? target.token : null;
    }

    private static void invokeSetDisplayPowerModeRaw(IBinder token, int mode) throws Exception {
        ensureDisplayPowerReflection();
        Throwable scErr = null;
        Throwable dcErr = null;

        if (mScSetDisplayPowerMode != null) {
            try {
                mScSetDisplayPowerMode.invoke(null, token, mode);
                return;
            } catch (Throwable t) {
                scErr = t;
            }
        }

        // Fall through to DisplayControl on invocation failure (not only NoSuchMethodException)
        if (mDcSetDisplayPowerMode == null) {
            ensureDisplayControlLoaded();
        }
        if (mDcSetDisplayPowerMode != null) {
            try {
                mDcSetDisplayPowerMode.invoke(null, token, mode);
                return;
            } catch (Throwable t) {
                dcErr = t;
            }
        }

        if (scErr != null && dcErr != null) {
            throw new IllegalStateException(
                    "SurfaceControl.setDisplayPowerMode failed (" + describeThrowableShort(scErr)
                            + "); DisplayControl.setDisplayPowerMode failed (" + describeThrowableShort(dcErr) + ")",
                    dcErr);
        }
        if (scErr != null) {
            throw new IllegalStateException(
                    "SurfaceControl.setDisplayPowerMode failed (" + describeThrowableShort(scErr)
                            + "); DisplayControl.setDisplayPowerMode unavailable",
                    scErr);
        }
        if (dcErr != null) {
            throw new IllegalStateException(
                    "DisplayControl.setDisplayPowerMode failed (" + describeThrowableShort(dcErr) + ")",
                    dcErr);
        }
        throw new UnsupportedOperationException("setDisplayPowerMode method not found on SurfaceControl or DisplayControl");
    }

    /**
     * Toggles physical panel power mode (POWER_MODE_OFF=0 / POWER_MODE_NORMAL=2) while keeping
     * Android interactive and SurfaceFlinger VirtualDisplay mirroring active.
     * Tracks powered-off panels by exact physical display ID / IBinder token in poweredOffPanels
     * and removes entries ONLY on confirmed restore.
     */
    public boolean setDisplayPowerMode(int displayId, boolean on) {
        synchronized (displayPowerLock) {
            ensureDisplayPowerReflection();
            if (on && displayId < 0) {
                if (!this.poweredOffPanels.isEmpty()) {
                    return restoreAllPoweredOffDisplays();
                }
                int targetDisp = resolveActiveDisplayId(-1);
                return setSingleDisplayPowerModeLocked(targetDisp, true);
            }
            if (on) {
                // Explicit displayId >= 0 power-on: restore any tracked physical panel associated with
                // this displayId (even if foldable/external remapping changed logical -> physical mapping).
                String[] errOut = new String[1];
                PhysicalDisplayTarget liveTarget = hasDisplay(displayId)
                        ? resolvePhysicalDisplayTarget(displayId, countNonVirtualDisplays(), errOut)
                        : null;
                List<PhysicalDisplayTarget> matchedTracked = new ArrayList<>();
                for (PhysicalDisplayTarget entry : this.poweredOffPanels.values()) {
                    if (entry.logicalDisplayId == displayId
                            || (liveTarget != null && entry.key.equals(liveTarget.key))) {
                        matchedTracked.add(entry);
                    }
                }
                if (!matchedTracked.isEmpty()) {
                    boolean allOk = true;
                    String firstErr = null;
                    boolean liveAlreadyRestored = false;
                    for (PhysicalDisplayTarget entry : matchedTracked) {
                        if (liveTarget != null && entry.key.equals(liveTarget.key)) {
                            liveAlreadyRestored = true;
                        }
                        if (!restoreTrackedPanelLocked(entry)) {
                            allOk = false;
                            if (firstErr == null) firstErr = this.lastDisplayPowerError;
                        }
                    }
                    if (liveTarget != null && !liveAlreadyRestored) {
                        try {
                            invokeSetDisplayPowerModeRaw(liveTarget.token, POWER_MODE_NORMAL);
                        } catch (Throwable t) {
                            allOk = false;
                            if (firstErr == null) {
                                firstErr = "setDisplayPowerMode(on, display=" + displayId
                                        + ") failed: " + describeThrowableShort(t);
                            }
                        }
                    }
                    if (firstErr != null) {
                        this.lastDisplayPowerError = firstErr;
                    }
                    return allOk;
                }
                if (!hasDisplay(displayId)) {
                    this.lastDisplayPowerError = "DISPLAY_NOT_FOUND: display " + displayId + " is not present";
                    return false;
                }
                return setSingleDisplayPowerModeLocked(displayId, true);
            }
            if (displayId >= 0 && !hasDisplay(displayId)) {
                this.lastDisplayPowerError = "DISPLAY_NOT_FOUND: display " + displayId + " is not present";
                return false;
            }
            int targetDisp = displayId >= 0 ? displayId : resolveActiveDisplayId(-1);
            return setSingleDisplayPowerModeLocked(targetDisp, false);
        }
    }

    private boolean setSingleDisplayPowerModeLocked(int targetDisp, boolean on) {
        String[] errOut = new String[1];
        PhysicalDisplayTarget target = resolvePhysicalDisplayTarget(targetDisp, countNonVirtualDisplays(), errOut);
        if (target == null) {
            this.lastDisplayPowerError = errOut[0] != null
                    ? errOut[0]
                    : ("Cannot resolve physical display token for display " + targetDisp);
            return false;
        }
        int mode = on ? POWER_MODE_NORMAL : POWER_MODE_OFF;
        try {
            invokeSetDisplayPowerModeRaw(target.token, mode);
            this.lastDisplayPowerError = null;
            if (!on) {
                this.poweredOffPanels.put(target.key, target);
                renewDisplayPowerLeaseLocked();
            } else {
                this.poweredOffPanels.remove(target.key);
                if (this.poweredOffPanels.isEmpty()) {
                    this.powerOffLeaseDeadlineMs = 0L;
                }
            }
            return true;
        } catch (Throwable t) {
            this.lastDisplayPowerError = "setDisplayPowerMode(" + (on ? "on" : "off")
                    + ", display=" + targetDisp + ", panel=" + target.key
                    + ") failed: " + describeThrowableShort(t);
            return false;
        }
    }

    private boolean restoreTrackedPanelLocked(PhysicalDisplayTarget entry) {
        Throwable firstErr = null;
        if (entry.physicalId != null) {
            IBinder freshToken = getPhysicalDisplayTokenById(entry.physicalId);
            if (freshToken != null) {
                try {
                    invokeSetDisplayPowerModeRaw(freshToken, POWER_MODE_NORMAL);
                    this.poweredOffPanels.remove(entry.key);
                    if (this.poweredOffPanels.isEmpty()) {
                        this.powerOffLeaseDeadlineMs = 0L;
                    }
                    this.lastDisplayPowerError = null;
                    return true;
                } catch (Throwable t) {
                    firstErr = t;
                }
            }
        }
        if (entry.token != null) {
            try {
                invokeSetDisplayPowerModeRaw(entry.token, POWER_MODE_NORMAL);
                this.poweredOffPanels.remove(entry.key);
                if (this.poweredOffPanels.isEmpty()) {
                    this.powerOffLeaseDeadlineMs = 0L;
                }
                this.lastDisplayPowerError = null;
                return true;
            } catch (Throwable t) {
                if (firstErr == null) firstErr = t;
            }
        }
        this.lastDisplayPowerError = "setDisplayPowerMode(on, display=" + entry.logicalDisplayId
                + ", panel=" + entry.key + ") failed: "
                + (firstErr != null ? describeThrowableShort(firstErr) : "missing physical display token");
        return false;
    }

    /**
     * Restores every physical panel currently tracked in poweredOffPanels by its exact physical ID / token.
     * Entries are removed ONLY when POWER_MODE_NORMAL succeeds.
     * Returns true iff all tracked panels were restored cleanly.
     */
    public boolean restoreAllPoweredOffDisplays() {
        synchronized (displayPowerLock) {
            if (this.poweredOffPanels.isEmpty()) {
                this.powerOffLeaseDeadlineMs = 0L;
                return true;
            }
            List<PhysicalDisplayTarget> snapshot = new ArrayList<>(this.poweredOffPanels.values());
            String firstErr = null;
            for (PhysicalDisplayTarget entry : snapshot) {
                if (!restoreTrackedPanelLocked(entry)) {
                    if (firstErr == null) {
                        firstErr = this.lastDisplayPowerError;
                    }
                }
            }
            if (firstErr != null) {
                this.lastDisplayPowerError = firstErr;
            }
            if (this.poweredOffPanels.isEmpty()) {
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

    public boolean isRotationFrozen(int displayId) {
        int targetDisp = displayId >= 0 ? displayId : resolveActiveDisplayId(-1);
        if (sWindowManager != null) {
            if (mWmIsDisplayRotationFrozen != null) {
                try {
                    Object v = mWmIsDisplayRotationFrozen.invoke(sWindowManager, targetDisp);
                    if (v instanceof Boolean) return (Boolean) v;
                } catch (Throwable ignored) {}
            }
            if (targetDisp == 0 && mWmIsRotationFrozen != null) {
                try {
                    Object v = mWmIsRotationFrozen.invoke(sWindowManager);
                    if (v instanceof Boolean) return (Boolean) v;
                } catch (Throwable ignored) {}
            }
        }
        return this.rotationFrozenByDroidDom;
    }

    public boolean isRotationFrozenByDroidDom() {
        return this.rotationFrozenByDroidDom;
    }

    /**
     * Restores automatic display rotation on every display explicitly frozen by DroidDOM.
     * Safe to invoke multiple times from close(), clean shutdown, and shutdown hook.
     */
    public void restoreRotationIfFrozenByDroidDom() {
        List<Integer> toThaw;
        synchronized (rotationLock) {
            if (!this.rotationFrozenByDroidDom && this.frozenRotationDisplays.isEmpty()) {
                return;
            }
            toThaw = new ArrayList<>(this.frozenRotationDisplays);
            if (toThaw.isEmpty()) {
                toThaw.add(0);
            }
            this.frozenRotationDisplays.clear();
            this.rotationFrozenByDroidDom = false;
        }
        for (int dispId : toThaw) {
            try {
                thawDisplayRotation(dispId);
            } catch (Throwable ignored) {}
        }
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
            synchronized (rotationLock) {
                this.frozenRotationDisplays.remove(dispId);
                if (dispId <= 0) {
                    this.frozenRotationDisplays.clear();
                }
                this.rotationFrozenByDroidDom = !this.frozenRotationDisplays.isEmpty();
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
        synchronized (rotationLock) {
            this.frozenRotationDisplays.add(dispId);
            this.rotationFrozenByDroidDom = true;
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

    private static boolean wakeUpViaPowerManager() {
        Object pm = getPowerManagerService();
        if (pm == null) return false;

        String[] opPackages = Process.myUid() == 0
                ? new String[]{"root", "android", "com.android.shell"}
                : new String[]{"com.android.shell"};
        String details = "droiddom:wake";

        // 1. Android 10..17+ 4-arg: IPowerManager.wakeUp(long time, int reason, String details, String opPackageName)
        Method wake4 = mPmWakeUp4;
        if (wake4 != null) {
            for (String opPkg : opPackages) {
                try {
                    long now = SystemClock.uptimeMillis();
                    wake4.invoke(pm, now, WAKE_REASON_APPLICATION, details, opPkg);
                    return true;
                } catch (Throwable ignored) {}
            }
        }

        // 2. Legacy 3-arg fallback: IPowerManager.wakeUp(long time, String details, String opPackageName)
        Method wake3 = mPmWakeUp3;
        if (wake3 != null) {
            for (String opPkg : opPackages) {
                try {
                    long now = SystemClock.uptimeMillis();
                    wake3.invoke(pm, now, details, opPkg);
                    return true;
                } catch (Throwable ignored) {}
            }
        }

        // 3. Dynamic overload fallback for OEM/future IPowerManager.wakeUp(...) variants
        try {
            Method[] methods = pm.getClass().getMethods();
            for (String opPkg : opPackages) {
                for (Method m : methods) {
                    if (!"wakeUp".equals(m.getName())) continue;
                    if (m.equals(wake4) || m.equals(wake3)) continue;
                    Class<?>[] pts = m.getParameterTypes();
                    if (pts.length < 2 || pts[0] != long.class) continue;
                    Object[] args = new Object[pts.length];
                    args[0] = SystemClock.uptimeMillis();
                    boolean matched = true;
                    boolean usedReason = false;
                    int strIdx = 0;
                    for (int i = 1; i < pts.length; i++) {
                        Class<?> t = pts[i];
                        if (t == int.class) {
                            args[i] = !usedReason ? WAKE_REASON_APPLICATION : 0;
                            usedReason = true;
                        } else if (t == String.class) {
                            args[i] = (strIdx == 0) ? details : (strIdx == 1 ? opPkg : null);
                            strIdx++;
                        } else if (t == boolean.class) {
                            args[i] = false;
                        } else {
                            matched = false;
                            break;
                        }
                    }
                    if (!matched) continue;
                    try {
                        m.invoke(pm, args);
                        return true;
                    } catch (Throwable ignored) {}
                }
            }
        } catch (Throwable ignored) {}

        return false;
    }

    private static boolean runCmdWithTimeout(String[] cmd, long timeoutSec) {
        java.lang.Process p = null;
        try {
            ProcessBuilder pb = new ProcessBuilder(cmd);
            File devNull = new File("/dev/null");
            pb.redirectOutput(devNull);
            pb.redirectError(devNull);
            p = pb.start();
            try {
                p.getOutputStream().close();
            } catch (Throwable ignored) {}
            boolean finished = p.waitFor(timeoutSec, TimeUnit.SECONDS);
            if (!finished) {
                p.destroyForcibly();
                try {
                    p.waitFor(200, TimeUnit.MILLISECONDS);
                } catch (Throwable ignored) {}
                return false;
            }
            return p.exitValue() == 0;
        } catch (Throwable ignored) {
            if (p != null) {
                try {
                    p.destroyForcibly();
                } catch (Throwable ignored2) {}
            }
            return false;
        }
    }

    private static void sleepQuietly(long ms) {
        if (ms <= 0L) return;
        try {
            Thread.sleep(ms);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    /**
     * Wakes the display if off/dozing and dismisses non-PIN swipe keyguard.
     */
    public String wakeAndDismissIfPossible() {
        return wakeAndDismissDetailed(false).screenState;
    }

    /**
     * Wakes the display if off/dozing and dismisses non-PIN swipe keyguard, returning observed
     * interactive/display state and any diagnostic error.
     * When {@code preserveScreenPowerOff} is true and explicit Screen-Off Mirroring is active,
     * preserves the physical panel off state instead of lighting up the phone during routine snapshots.
     */
    public WakeResult wakeAndDismissDetailed(boolean preserveScreenPowerOff) {
        boolean hadPoweredOff = isScreenPowerOff();
        boolean restorePanels = !(preserveScreenPowerOff && hadPoweredOff);
        String powerErr = null;
        boolean panelRestoreFailed = false;

        if (restorePanels) {
            if (hadPoweredOff) {
                if (!restoreAllPoweredOffDisplays()) {
                    panelRestoreFailed = true;
                    powerErr = getLastDisplayPowerError();
                }
            } else {
                // Best-effort restore on display 0 in case a previous crashed daemon left the panel off
                if (!setDisplayPowerMode(0, true)) {
                    powerErr = getLastDisplayPowerError();
                }
            }
        }

        if (!isScreenInteractive()) {
            // 1. Binder IPowerManager.wakeUp(...) (Android 10..17 4-arg + 3-arg fallback)
            if (wakeUpViaPowerManager()) {
                long binderDeadline = SystemClock.elapsedRealtime() + 120L;
                while (!isScreenInteractive() && SystemClock.elapsedRealtime() < binderDeadline) {
                    sleepQuietly(30L);
                }
            }

            // 2. UiAutomation KEYCODE_WAKEUP fallback
            if (!isScreenInteractive()) {
                injectKeyCode(224); // KEYCODE_WAKEUP
                sleepQuietly(120L);
            }

            // 3. Shell `input keyevent KEYCODE_WAKEUP` fallback (bypasses OEM UiAutomation drop when STATE_OFF)
            if (!isScreenInteractive()) {
                runCmdWithTimeout(new String[]{"input", "keyevent", "KEYCODE_WAKEUP"}, 2L);
                sleepQuietly(150L);
            }

            // Wait up to 400ms for isScreenInteractive() to become true before proceeding
            long interactiveDeadline = SystemClock.elapsedRealtime() + 400L;
            while (!isScreenInteractive() && SystemClock.elapsedRealtime() < interactiveDeadline) {
                sleepQuietly(50L);
            }
        }

        if (isKeyguardLocked() && !isDeviceSecureLocked()) {
            runCmdWithTimeout(new String[]{"wm", "dismiss-keyguard"}, 2L);
        }

        // Wait up to 400ms for OEM lockscreen fade-out animation to expose TYPE_APPLICATION window
        if (isScreenInteractive()) {
            for (int i = 0; i < 6; i++) {
                List<AccessibilityWindowInfo> wins = getInteractiveWindows(-1, true);
                boolean hasAppWin = false;
                try {
                    for (AccessibilityWindowInfo w : wins) {
                        if (w.getType() == AccessibilityWindowInfo.TYPE_APPLICATION) {
                            hasAppWin = true;
                            break;
                        }
                    }
                } finally {
                    TreeCollector.safeRecycleWindows(wins);
                }
                if (hasAppWin) break;
                sleepQuietly(65L);
            }
        }

        int activeDisp = resolveActiveDisplayId(-1);
        int[] m = getDisplayMetrics(activeDisp);
        // Wait briefly for DisplayInfo.state to settle to STATE_ON after PowerManager becomes interactive
        if (isScreenInteractive() && m[3] != Display.STATE_ON) {
            long dispDeadline = SystemClock.elapsedRealtime() + 250L;
            while (SystemClock.elapsedRealtime() < dispDeadline) {
                sleepQuietly(50L);
                activeDisp = resolveActiveDisplayId(-1);
                m = getDisplayMetrics(activeDisp);
                if (m[3] == Display.STATE_ON) break;
            }
        }

        boolean interactive = isScreenInteractive();
        boolean displayOn = (m[3] == Display.STATE_ON);
        String screenState = getScreenLockState(m[3]);
        boolean ok = (interactive || displayOn) && !panelRestoreFailed;
        String err = null;
        if (panelRestoreFailed) {
            err = (powerErr != null && !powerErr.isEmpty())
                    ? powerErr
                    : "Failed to restore physical display power";
        } else if (!ok) {
            err = (powerErr != null && !powerErr.isEmpty())
                    ? ("Display remained off after wake request (" + screenState + "); " + powerErr)
                    : ("Display remained off after wake request (" + screenState + ")");
        }
        return new WakeResult(ok, true, interactive, displayOn, screenState, err);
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

    private static final String DEFAULT_AGENT_JAR_PATH = "/data/local/tmp/droiddom-agent.jar";
    private static final int MAX_CLIPBOARD_TEXT_BYTES = 2 * 1024 * 1024;
    private static final int MAX_CLIPBOARD_JSON_BYTES = MAX_CLIPBOARD_TEXT_BYTES * 2 + 8192;
    private static final int MAX_CLIPBOARD_STDERR_BYTES = 1024;
    private static final long CLIPBOARD_SUBPROCESS_TIMEOUT_SEC = 3L;
    private static final long QUIET_CMD_TIMEOUT_SEC = 3L;
    private static final int MAX_MEDIA_SCAN_STDOUT_BYTES = 8192;
    private static final int MAX_MEDIA_SCAN_STDERR_BYTES = 2048;

    private static final class SubprocessOutput {
        final boolean finished;
        final int exitCode;
        final String stdout;
        final String stderr;
        final boolean overflowed;
        final boolean readFailed;
        final String error;

        SubprocessOutput(
                boolean finished,
                int exitCode,
                String stdout,
                String stderr,
                boolean overflowed,
                boolean readFailed,
                String error
        ) {
            this.finished = finished;
            this.exitCode = exitCode;
            this.stdout = stdout != null ? stdout : "";
            this.stderr = stderr != null ? stderr : "";
            this.overflowed = overflowed;
            this.readFailed = readFailed;
            this.error = error;
        }
    }

    private static SubprocessOutput runBoundedSubprocess(
            String[] cmd,
            long timeoutMs,
            final int maxStdoutBytes,
            final int maxStderrBytes
    ) {
        java.lang.Process p = null;
        try {
            ProcessBuilder pb = new ProcessBuilder(cmd);
            p = pb.start();
            try {
                p.getOutputStream().close();
            } catch (Throwable ignored) {}

            final InputStream in = p.getInputStream();
            final InputStream errIn = p.getErrorStream();
            final ByteArrayOutputStream bos = new ByteArrayOutputStream(256);
            final ByteArrayOutputStream errBos = new ByteArrayOutputStream(256);
            final boolean[] readFailed = new boolean[]{false};
            final boolean[] overflowed = new boolean[]{false};

            Thread reader = new Thread(new Runnable() {
                @Override
                public void run() {
                    byte[] buf = new byte[4096];
                    try {
                        int n;
                        while ((n = in.read(buf)) >= 0) {
                            if (n > 0) {
                                synchronized (bos) {
                                    if (bos.size() + n > maxStdoutBytes) {
                                        overflowed[0] = true;
                                        break;
                                    }
                                    bos.write(buf, 0, n);
                                }
                            }
                        }
                    } catch (Throwable ignored) {
                        if (!overflowed[0]) {
                            readFailed[0] = true;
                        }
                    } finally {
                        try { in.close(); } catch (Throwable ignored) {}
                    }
                }
            }, "DroidDomProcOut");
            reader.setDaemon(true);
            reader.start();

            Thread errReader = new Thread(new Runnable() {
                @Override
                public void run() {
                    byte[] buf = new byte[512];
                    try {
                        int n;
                        while ((n = errIn.read(buf)) >= 0) {
                            if (n > 0) {
                                synchronized (errBos) {
                                    if (errBos.size() < maxStderrBytes) {
                                        int take = Math.min(n, maxStderrBytes - errBos.size());
                                        errBos.write(buf, 0, take);
                                    }
                                }
                            }
                        }
                    } catch (Throwable ignored) {
                    } finally {
                        try { errIn.close(); } catch (Throwable ignored) {}
                    }
                }
            }, "DroidDomProcErr");
            errReader.setDaemon(true);
            errReader.start();

            boolean finished = p.waitFor(Math.max(1L, timeoutMs), TimeUnit.MILLISECONDS);
            if (!finished) {
                p.destroyForcibly();
                try { p.waitFor(200, TimeUnit.MILLISECONDS); } catch (Throwable ignored) {}
                try { in.close(); } catch (Throwable ignored) {}
                try { errIn.close(); } catch (Throwable ignored) {}
                try { reader.join(200); } catch (Throwable ignored) {}
                try { errReader.join(200); } catch (Throwable ignored) {}
                String errText;
                synchronized (errBos) {
                    errText = new String(errBos.toByteArray(), StandardCharsets.UTF_8).trim();
                }
                return new SubprocessOutput(false, -1, "", errText, overflowed[0], readFailed[0], null);
            }

            try { reader.join(400); } catch (Throwable ignored) {}
            if (reader.isAlive()) {
                try { in.close(); } catch (Throwable ignored) {}
                try { reader.join(150); } catch (Throwable ignored) {}
            }
            try { errReader.join(200); } catch (Throwable ignored) {}
            if (errReader.isAlive()) {
                try { errIn.close(); } catch (Throwable ignored) {}
                try { errReader.join(100); } catch (Throwable ignored) {}
            }

            String outText;
            synchronized (bos) {
                outText = new String(bos.toByteArray(), StandardCharsets.UTF_8);
            }
            String errText;
            synchronized (errBos) {
                errText = new String(errBos.toByteArray(), StandardCharsets.UTF_8).trim();
            }
            return new SubprocessOutput(true, p.exitValue(), outText, errText, overflowed[0], readFailed[0], null);
        } catch (Throwable t) {
            if (p != null) {
                try { p.destroyForcibly(); } catch (Throwable ignored2) {}
            }
            return new SubprocessOutput(false, -1, "", "", false, false, describeThrowableShort(t));
        }
    }

    private static String extractContentUri(String text) {
        if (text == null || text.isEmpty()) return "";
        int searchFrom = 0;
        while (searchFrom < text.length()) {
            int idx = text.indexOf("content://", searchFrom);
            if (idx < 0) return "";
            int end = idx;
            while (end < text.length()) {
                char c = text.charAt(end);
                if (Character.isWhitespace(c) || c == '}' || c == ']' || c == ','
                        || c == ')' || c == '\'' || c == '"') {
                    break;
                }
                end++;
            }
            String candidate = text.substring(idx, end);
            if (candidate.length() > "content://".length()
                    && !candidate.equals("content://media")
                    && !candidate.equals("content://media/")) {
                return candidate;
            }
            searchFrom = end;
        }
        return "";
    }

    private static boolean isLazyParcelableScanSuccess(String stdout) {
        return stdout != null
                && stdout.contains("android.intent.extra.STREAM=Supplier{VAL_PARCELABLE@");
    }

    private static String canonicalizeMediaPath(String remotePath) {
        String path = remotePath;
        try {
            path = new File(remotePath).getCanonicalPath();
        } catch (Throwable ignored) {}
        if ("/sdcard".equals(path)) {
            path = "/storage/emulated/0";
        } else if (path.startsWith("/sdcard/")) {
            path = "/storage/emulated/0/" + path.substring(8);
        } else if (path.startsWith("/data/media/0/")) {
            path = "/storage/emulated/0/" + path.substring(14);
        } else if (path.startsWith("/mnt/user/0/emulated/0/")) {
            path = "/storage/emulated/0/" + path.substring(23);
        }
        return path;
    }

    private static String extractQueryField(String line, String keyEq) {
        int searchFrom = 0;
        while (searchFrom < line.length()) {
            int idx = line.indexOf(keyEq, searchFrom);
            if (idx < 0) return "";
            if (idx == 0 || Character.isWhitespace(line.charAt(idx - 1)) || line.charAt(idx - 1) == ',') {
                int start = idx + keyEq.length();
                int end = start;
                while (end < line.length()) {
                    char c = line.charAt(end);
                    if (c == ',' || Character.isWhitespace(c)) {
                        break;
                    }
                    end++;
                }
                return line.substring(start, end).trim();
            }
            searchFrom = idx + keyEq.length();
        }
        return "";
    }

    private static String parseMediaQueryRowToUri(String stdout) {
        if (stdout == null || stdout.isEmpty()) return "";
        String[] lines = stdout.split("\\r?\\n");
        for (String line : lines) {
            if (!line.contains("_id=")) continue;
            String idStr = extractQueryField(line, "_id=");
            if (idStr.isEmpty()) continue;
            long id;
            try {
                id = Long.parseLong(idStr);
            } catch (NumberFormatException ignored) {
                continue;
            }
            if (id <= 0L) continue;
            String mediaTypeStr = extractQueryField(line, "media_type=");
            int mediaType = 0;
            if (!mediaTypeStr.isEmpty() && !"NULL".equalsIgnoreCase(mediaTypeStr)) {
                try {
                    mediaType = Integer.parseInt(mediaTypeStr);
                } catch (NumberFormatException ignored) {}
            }
            String coll;
            switch (mediaType) {
                case 1:
                    coll = "images/media";
                    break;
                case 2:
                    coll = "audio/media";
                    break;
                case 3:
                    coll = "video/media";
                    break;
                default:
                    coll = "file";
                    break;
            }
            return "content://media/external/" + coll + "/" + id;
        }
        return "";
    }

    private static String queryMediaStoreUriByPath(
            String contentBin,
            String remotePath,
            long deadlineMs,
            boolean preferSuShell
    ) {
        String canonicalPath = canonicalizeMediaPath(remotePath);
        String escapedSqlPath = canonicalPath.replace("'", "''");
        String whereClause = "_data='" + escapedSqlPath + "'";

        if (!preferSuShell) {
            long rem = deadlineMs - SystemClock.elapsedRealtime();
            if (rem >= 150L) {
                SubprocessOutput qOut = runBoundedSubprocess(
                        new String[]{
                                contentBin, "query",
                                "--uri", "content://media/external/file",
                                "--projection", "_id:media_type",
                                "--where", whereClause
                        },
                        rem,
                        MAX_MEDIA_SCAN_STDOUT_BYTES,
                        MAX_MEDIA_SCAN_STDERR_BYTES
                );
                if (qOut.finished && qOut.exitCode == 0) {
                    String resolved = parseMediaQueryRowToUri(qOut.stdout);
                    if (!resolved.isEmpty()) {
                        return resolved;
                    }
                }
            }
        }

        if (Process.myUid() == 0) {
            long rem = deadlineMs - SystemClock.elapsedRealtime();
            if (rem >= 200L) {
                String shCmd = contentBin
                        + " query --uri content://media/external/file --projection _id:media_type --where "
                        + shSingleQuote(whereClause);
                SubprocessOutput qOut = runBoundedSubprocess(
                        new String[]{"su", "2000", "sh", "-c", shCmd},
                        rem,
                        MAX_MEDIA_SCAN_STDOUT_BYTES,
                        MAX_MEDIA_SCAN_STDERR_BYTES
                );
                if (qOut.finished && qOut.exitCode == 0) {
                    String resolved = parseMediaQueryRowToUri(qOut.stdout);
                    if (!resolved.isEmpty()) {
                        return resolved;
                    }
                }
            }
        }
        return "";
    }

    /**
     * Scans a pushed file on Android 10..17+ so MediaStore / Gallery indexes it immediately.
     * Uses `content call --uri content://media --method scan_file --arg <path>` (Android 10+ MediaProvider),
     * resolves Android 13..17 lazy Parcelable `Supplier{VAL_PARCELABLE@` responses via MediaStore query,
     * with `su 2000` retry on uid=0 and `MediaScannerConnection.scanFile` fallback, strictly capped at timeoutMs.
     */
    public MediaScanResult scanMediaFile(String remotePath, long timeoutMs) {
        if (remotePath == null || remotePath.isEmpty() || remotePath.indexOf('\0') >= 0) {
            return new MediaScanResult(false, "", "Invalid remote path");
        }
        long capMs = Math.max(500L, Math.min(5000L, timeoutMs > 0L ? timeoutMs : 2500L));
        long deadlineMs = SystemClock.elapsedRealtime() + capMs;
        String lastErr = null;

        String contentBin = new File("/system/bin/content").canExecute()
                ? "/system/bin/content"
                : "content";

        // Path 1: Direct Android 10+ MediaProvider scan_file call
        long rem1 = deadlineMs - SystemClock.elapsedRealtime();
        if (rem1 > 100L) {
            SubprocessOutput out = runBoundedSubprocess(
                    new String[]{contentBin, "call", "--uri", "content://media", "--method", "scan_file", "--arg", remotePath},
                    rem1,
                    MAX_MEDIA_SCAN_STDOUT_BYTES,
                    MAX_MEDIA_SCAN_STDERR_BYTES
            );
            if (out.finished && out.exitCode == 0) {
                String uri = extractContentUri(out.stdout);
                if (!uri.isEmpty()) {
                    return new MediaScanResult(true, uri, null);
                }
                if (isLazyParcelableScanSuccess(out.stdout)) {
                    String resolved = queryMediaStoreUriByPath(contentBin, remotePath, deadlineMs, false);
                    return new MediaScanResult(true, resolved, null);
                }
            }
            if (out.error != null && !out.error.isEmpty()) {
                lastErr = "content call error: " + out.error;
            } else if (!out.finished) {
                lastErr = "content call timed out";
            } else if (out.exitCode != 0) {
                lastErr = "content call exit=" + out.exitCode
                        + (out.stderr.isEmpty() ? "" : ": " + out.stderr);
            } else {
                String trimmed = out.stdout.trim();
                lastErr = "MediaStore scan_file returned no URI"
                        + (trimmed.isEmpty() ? "" : " (" + trimmed + ")");
            }
        }

        // Path 2: If running as uid=0 and direct call did not yield a URI, try under uid=2000 shell
        long rem2 = deadlineMs - SystemClock.elapsedRealtime();
        if (Process.myUid() == 0 && rem2 >= 400L) {
            String shCmd = contentBin + " call --uri content://media --method scan_file --arg "
                    + shSingleQuote(remotePath);
            SubprocessOutput out = runBoundedSubprocess(
                    new String[]{"su", "2000", "sh", "-c", shCmd},
                    rem2,
                    MAX_MEDIA_SCAN_STDOUT_BYTES,
                    MAX_MEDIA_SCAN_STDERR_BYTES
            );
            if (out.finished && out.exitCode == 0) {
                String uri = extractContentUri(out.stdout);
                if (!uri.isEmpty()) {
                    return new MediaScanResult(true, uri, null);
                }
                if (isLazyParcelableScanSuccess(out.stdout)) {
                    String resolved = queryMediaStoreUriByPath(contentBin, remotePath, deadlineMs, true);
                    return new MediaScanResult(true, resolved, null);
                }
            }
            if (lastErr == null) {
                lastErr = out.stderr.isEmpty() ? "su 2000 scan_file returned no URI" : out.stderr;
            }
        }

        // Path 3: MediaScannerConnection.scanFile fallback if an existing ActivityThread Context is available
        long rem3 = deadlineMs - SystemClock.elapsedRealtime();
        if (rem3 >= 300L) {
            try {
                Class<?> atCls = Class.forName("android.app.ActivityThread");
                Object at = atCls.getMethod("currentActivityThread").invoke(null);
                if (at != null) {
                    Object ctxObj = atCls.getMethod("getSystemContext").invoke(at);
                    if (ctxObj instanceof Context) {
                        final CountDownLatch latch = new CountDownLatch(1);
                        final AtomicReference<String> uriRef = new AtomicReference<>("");
                        MediaScannerConnection.scanFile(
                                (Context) ctxObj,
                                new String[]{remotePath},
                                null,
                                new MediaScannerConnection.OnScanCompletedListener() {
                                    @Override
                                    public void onScanCompleted(String path, Uri uri) {
                                        if (uri != null) {
                                            String s = uri.toString();
                                            if (s.startsWith("content://")) {
                                                uriRef.set(s);
                                            }
                                        }
                                        latch.countDown();
                                    }
                                }
                        );
                        long waitMs = Math.max(50L, deadlineMs - SystemClock.elapsedRealtime());
                        if (latch.await(waitMs, TimeUnit.MILLISECONDS)) {
                            String scannedUri = uriRef.get();
                            if (scannedUri != null && !scannedUri.isEmpty()) {
                                return new MediaScanResult(true, scannedUri, null);
                            }
                        }
                    }
                }
            } catch (Throwable ignored) {}
        }

        return new MediaScanResult(false, "", lastErr != null ? lastErr : "Media scan did not return a content:// URI");
    }

    /**
     * Grants READ_CLIPBOARD appops to com.android.shell at most once per daemon lifetime,
     * marking sClipboardAppopsGranted=true ONLY after appops actually exits 0.
     */
    private static boolean ensureClipboardAppopsOnce() {
        if (sClipboardAppopsGranted) return true;
        synchronized (CompatBridge.class) {
            if (sClipboardAppopsGranted) return true;
            int uid = Process.myUid();
            if (uid == 0 || uid == 2000) {
                boolean ok = runQuietCmd(new String[]{"cmd", "appops", "set", "com.android.shell", "READ_CLIPBOARD", "allow"});
                if (!ok) {
                    ok = runQuietCmd(new String[]{"appops", "set", "com.android.shell", "READ_CLIPBOARD", "allow"});
                }
                if (ok) {
                    sClipboardAppopsGranted = true;
                }
                return ok;
            }
            return false;
        }
    }

    private static boolean runQuietCmd(String[] cmd) {
        return runCmdWithTimeout(cmd, QUIET_CMD_TIMEOUT_SEC);
    }

    private static String[] clipboardCandidatePackages() {
        return Process.myUid() == 0
                ? new String[]{"root", "android", "com.android.shell"}
                : new String[]{"com.android.shell"};
    }

    private static String resolveAgentClasspath() {
        String cp = System.getProperty("java.class.path");
        if (isUsableClasspath(cp)) {
            return cp.trim();
        }
        cp = System.getenv("CLASSPATH");
        if (isUsableClasspath(cp)) {
            return cp.trim();
        }
        return DEFAULT_AGENT_JAR_PATH;
    }

    private static boolean isUsableClasspath(String cp) {
        if (cp == null) return false;
        String trimmed = cp.trim();
        if (trimmed.isEmpty() || ".".equals(trimmed)) return false;
        for (String entry : trimmed.split(":")) {
            String e = entry.trim();
            if (!e.isEmpty() && !".".equals(e) && new File(e).isFile()) {
                return true;
            }
        }
        return false;
    }

    private static String shSingleQuote(String s) {
        return "'" + s.replace("'", "'\"'\"'") + "'";
    }

    private static boolean clipHasNonText(ClipData clip) {
        if (clip == null) return false;
        int count = clip.getItemCount();
        for (int i = 0; i < count; i++) {
            ClipData.Item it = clip.getItemAt(i);
            if (it == null) continue;
            if (it.getUri() != null || it.getIntent() != null) {
                return true;
            }
        }
        ClipDescription desc = clip.getDescription();
        if (desc != null) {
            int mimeCount = desc.getMimeTypeCount();
            for (int i = 0; i < mimeCount; i++) {
                String mime = desc.getMimeType(i);
                if (mime == null) continue;
                String lower = mime.toLowerCase(Locale.ROOT);
                if (!"text/plain".equals(lower) && !"text/html".equals(lower)) {
                    return true;
                }
            }
        }
        return false;
    }

    private static ClipboardReadResult runClipGetJsonSubprocess(String[] cmd) {
        SubprocessOutput out = runBoundedSubprocess(
                cmd,
                CLIPBOARD_SUBPROCESS_TIMEOUT_SEC * 1000L,
                MAX_CLIPBOARD_JSON_BYTES,
                MAX_CLIPBOARD_STDERR_BYTES
        );
        if (out.error != null) {
            return ClipboardReadResult.failure("CLIPBOARD_HELPER_ERROR: " + out.error);
        }
        if (out.overflowed) {
            return ClipboardReadResult.failure("CLIPBOARD_TOO_LARGE: clipboard exceeds 2 MiB limit");
        }
        if (!out.finished) {
            return ClipboardReadResult.failure(
                    "CLIPBOARD_HELPER_TIMEOUT: su 2000 clipboard helper timed out after "
                            + CLIPBOARD_SUBPROCESS_TIMEOUT_SEC + "s");
        }
        if (out.exitCode != 0) {
            return ClipboardReadResult.failure("CLIPBOARD_HELPER_FAILED (exit=" + out.exitCode + ")"
                    + (out.stderr.isEmpty() ? "" : ": " + out.stderr));
        }
        if (out.readFailed) {
            return ClipboardReadResult.failure("CLIPBOARD_HELPER_READ_ERROR"
                    + (out.stderr.isEmpty() ? "" : ": " + out.stderr));
        }
        String rawJson = out.stdout.trim();
        if (rawJson.isEmpty()) {
            return ClipboardReadResult.success("", 0L, false, "", null);
        }
        try {
            JSONObject obj = new JSONObject(rawJson);
            if (!obj.optBoolean("ok", false)) {
                String err = obj.optString("err", "CLIPBOARD_HELPER_FAILED");
                return ClipboardReadResult.failure(err);
            }
            String text = obj.optString("text", "");
            int utf8Bytes = text.getBytes(StandardCharsets.UTF_8).length;
            if (utf8Bytes > MAX_CLIPBOARD_TEXT_BYTES) {
                return ClipboardReadResult.failure(
                        "CLIPBOARD_TOO_LARGE: clipboard exceeds 2 MiB limit (" + utf8Bytes + " bytes)");
            }
            long timestamp = obj.optLong("timestamp", 0L);
            boolean hasNonText = obj.optBoolean("hasNonText", false);
            String label = obj.optString("label", "");
            return ClipboardReadResult.success(text, timestamp, hasNonText, label, null);
        } catch (Throwable t) {
            return ClipboardReadResult.failure("CLIPBOARD_HELPER_BAD_JSON: " + describeThrowableShort(t));
        }
    }

    private static ClipboardReadResult getClipboardDetailedViaShellUid() {
        String cp = resolveAgentClasspath();
        String shellCmd = "CLASSPATH=" + shSingleQuote(cp)
                + " app_process / dev.droiddom.agent.Main --clip-get-json --skip-appops";
        long startMs = SystemClock.elapsedRealtime();
        ClipboardReadResult first = runClipGetJsonSubprocess(new String[]{"su", "2000", "sh", "-c", shellCmd});
        if (first.ok) {
            return first;
        }
        if (first.err != null && first.err.startsWith("CLIPBOARD_TOO_LARGE")) {
            return first;
        }
        if (SystemClock.elapsedRealtime() - startMs < 1500L) {
            ClipboardReadResult second = runClipGetJsonSubprocess(new String[]{"su", "2000", "-c", shellCmd});
            if (second.ok) {
                return second;
            }
            if (second.err != null && second.err.startsWith("CLIPBOARD_TOO_LARGE")) {
                return second;
            }
            return ClipboardReadResult.failure(first.err + " | fallback: " + second.err);
        }
        return first;
    }

    /**
     * Reads primary clipboard text, timestamp, non-text indicator, and raw ClipData directly
     * via Binder IClipboard as `com.android.shell` (uid != 0).
     * Never calls IClipboard.getPrimaryClip as uid=0 because Android 17 ClipboardService wipes
     * the system clipboard when uid=0 calls getPrimaryClip with "android" or "com.android.shell".
     */
    public static ClipboardReadResult getClipboardTextDirectAsShell(boolean skipAppops) {
        if (Process.myUid() == 0) {
            return ClipboardReadResult.failure("Direct IClipboard read disallowed as uid=0");
        }
        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Object binder = smCls.getMethod("getService", String.class).invoke(null, "clipboard");
            if (binder == null) {
                return ClipboardReadResult.failure("Clipboard Binder service unavailable");
            }
            Class<?> stubCls = Class.forName("android.content.IClipboard$Stub");
            Object icb = stubCls.getMethod("asInterface", IBinder.class).invoke(null, binder);
            if (icb == null) {
                return ClipboardReadResult.failure("IClipboard interface unavailable");
            }

            if (!skipAppops) {
                ensureClipboardAppopsOnce();
            }

            ClipData clip = null;
            boolean invokedOk = false;
            Throwable lastInvokeErr = null;
            for (Method m : icb.getClass().getMethods()) {
                if (!"getPrimaryClip".equals(m.getName())) continue;
                Class<?>[] p = m.getParameterTypes();
                Object[] callArgs = buildDynamicBinderArgs(p, null, "com.android.shell");
                if (callArgs == null) continue;
                try {
                    clip = (ClipData) m.invoke(icb, callArgs);
                    invokedOk = true;
                    break;
                } catch (Throwable t) {
                    lastInvokeErr = t;
                }
            }
            if (!invokedOk) {
                return ClipboardReadResult.failure("IClipboard.getPrimaryClip failed: "
                        + (lastInvokeErr != null ? describeThrowableShort(lastInvokeErr) : "no compatible overload"));
            }
            if (clip == null) {
                return ClipboardReadResult.success("", 0L, false, "", null);
            }
            ClipDescription desc = clip.getDescription();
            long timestamp = (desc != null && Build.VERSION.SDK_INT >= 26) ? desc.getTimestamp() : 0L;
            String label = (desc != null && desc.getLabel() != null) ? desc.getLabel().toString() : "";
            boolean hasNonText = clipHasNonText(clip);
            if (clip.getItemCount() == 0) {
                return ClipboardReadResult.success("", timestamp, hasNonText, label, hasNonText ? clip : null);
            }
            ClipData.Item item = clip.getItemAt(0);
            String text = "";
            if (item != null) {
                CharSequence cs = item.getText();
                if (cs != null) {
                    text = cs.toString();
                } else {
                    String html = item.getHtmlText();
                    text = html != null ? html : "";
                }
            }
            int utf8Bytes = text.getBytes(StandardCharsets.UTF_8).length;
            if (utf8Bytes > MAX_CLIPBOARD_TEXT_BYTES) {
                return ClipboardReadResult.failure(
                        "CLIPBOARD_TOO_LARGE: clipboard exceeds 2 MiB limit (" + utf8Bytes + " bytes)");
            }
            return ClipboardReadResult.success(text, timestamp, hasNonText, label, clip);
        } catch (Throwable t) {
            return ClipboardReadResult.failure("IClipboard read error: " + describeThrowableShort(t));
        }
    }

    private static ClipboardReadResult getClipboardDetailedLocked() {
        if (Process.myUid() == 0) {
            ensureClipboardAppopsOnce();
            return getClipboardDetailedViaShellUid();
        }
        return getClipboardTextDirectAsShell(false);
    }

    /**
     * Reads primary clipboard details (text, timestamp, hasNonText, raw ClipData) serialized under CLIPBOARD_LOCK
     * across Android 10..17+ for both uid=2000 (com.android.shell) and uid=0 (root via `su 2000 --clip-get-json`).
     */
    public static ClipboardReadResult getClipboardDetailed() {
        synchronized (CLIPBOARD_LOCK) {
            return getClipboardDetailedLocked();
        }
    }

    /**
     * Reads primary clipboard text across Android 10..17+ for both uid=2000 (com.android.shell)
     * and uid=0 (root), serialized under CLIPBOARD_LOCK.
     */
    public static ClipboardReadResult getClipboardText() {
        return getClipboardDetailed();
    }

    private static boolean setPrimaryClipLocked(ClipData clip) {
        if (clip == null) return false;
        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Object binder = smCls.getMethod("getService", String.class).invoke(null, "clipboard");
            if (binder == null) return false;
            Class<?> stubCls = Class.forName("android.content.IClipboard$Stub");
            Object icb = stubCls.getMethod("asInterface", IBinder.class).invoke(null, binder);
            if (icb == null) return false;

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

    private static boolean clearPrimaryClipOrEmptyLocked() {
        try {
            Class<?> smCls = Class.forName("android.os.ServiceManager");
            Object binder = smCls.getMethod("getService", String.class).invoke(null, "clipboard");
            if (binder != null) {
                Class<?> stubCls = Class.forName("android.content.IClipboard$Stub");
                Object icb = stubCls.getMethod("asInterface", IBinder.class).invoke(null, binder);
                if (icb != null) {
                    for (String pkg : clipboardCandidatePackages()) {
                        for (Method m : icb.getClass().getMethods()) {
                            if (!"clearPrimaryClip".equals(m.getName())) continue;
                            Class<?>[] p = m.getParameterTypes();
                            Object[] callArgs = buildDynamicBinderArgs(p, null, pkg);
                            if (callArgs == null) continue;
                            try {
                                m.invoke(icb, callArgs);
                                return true;
                            } catch (Throwable ignored) {}
                        }
                    }
                }
            }
        } catch (Throwable ignored) {}
        return setClipboardTextLocked("");
    }

    private static boolean setClipboardTextLocked(String text) {
        ClipData clip = ClipData.newPlainText("droiddom", text == null ? "" : text);
        return setPrimaryClipLocked(clip);
    }

    /**
     * Writes UTF-8 text directly to Android system clipboard via Binder IClipboard across Android 10..17+
     * for both uid=2000 (com.android.shell) and uid=0 (root), serialized under CLIPBOARD_LOCK.
     */
    public static boolean setClipboardText(String text) {
        synchronized (CLIPBOARD_LOCK) {
            return setClipboardTextLocked(text);
        }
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

package dev.droiddom.agent;

import android.graphics.Rect;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.os.Binder;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.IBinder;
import android.os.Parcel;
import android.os.Process;
import android.os.RemoteException;
import android.os.SystemClock;
import android.view.Surface;

import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.Locale;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executor;
import java.util.concurrent.Semaphore;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;

/**
 * On-demand zero-copy 60fps H.264 screen streamer over 127.0.0.1:27919.
 * Features:
 * - Immediate Line-1 JSON greeting + 1s static-screen repeat-frame (0% CPU when paused/hidden) + peer-EOF watcher
 * - Single active session enforcement + optional DROIDDOM_TOKEN authentication
 * - Tri-layer rotation & display-change watcher (IWindowManager.watchRotation, DisplayListener, 250ms poll)
 * - Dual-path display mirroring: API 34+ DisplayManager.createVirtualDisplay + API 29-33 SurfaceControl fallback
 * - In-band reconfig frames (type 2), real presentation timestamps (pts_us), authoritative SPS/PPS
 */
public final class ScreenStreamer {
    public static final int DEFAULT_VIDEO_PORT = 27919;

    private static final int PKT_DELTA = 0;
    private static final int PKT_KEYFRAME = 1;
    private static final int PKT_RECONFIG = 2;
    private static final int PKT_ERROR = 3;
    private static final int PKT_HEARTBEAT = 4;

    static final int MAX_PENDING_PRE_AUTH = 8;
    static final long AUTH_DEADLINE_MS = 2500L;
    static final int AUTH_MAX_BYTES = 512;

    public static final int DEFAULT_MAX_EDGE = 1280;
    public static final int DEFAULT_BIT_RATE = 2_800_000;
    public static final int DEFAULT_FRAME_RATE = 60;
    private static final int MIN_MAX_EDGE = 480;
    private static final int MAX_MAX_EDGE = 2160;
    private static final int MIN_BIT_RATE = 500_000;
    private static final int MAX_BIT_RATE = 12_000_000;
    private static final int MIN_FRAME_RATE = 10;
    private static final int MAX_FRAME_RATE = 60;
    private static final int I_FRAME_INTERVAL_SEC = 5;
    private static final long REPEAT_PREVIOUS_FRAME_AFTER_US = 1_000_000L;
    private static final String DEFAULT_CODEC_TAG = "avc1.640028";
    private static final long DEQUEUE_TIMEOUT_US = 100_000L;
    private static final long POLL_INTERVAL_MS = 250L;
    private static final long DELAYED_SYNC_MS = 120L;
    private static final long HEARTBEAT_INTERVAL_MS = 4000L;

    /**
     * Immutable, revision-tagged stream quality snapshot to prevent torn reads across threads.
     */
    public static final class StreamQuality {
        public final int maxEdge;
        public final int bitrate;
        public final int fps;
        public final long rev;

        public StreamQuality(int maxEdge, int bitrate, int fps, long rev) {
            this.maxEdge = maxEdge;
            this.bitrate = bitrate;
            this.fps = fps;
            this.rev = rev;
        }

        public boolean sameParams(StreamQuality other) {
            return other != null
                    && this.maxEdge == other.maxEdge
                    && this.bitrate == other.bitrate
                    && this.fps == other.fps;
        }
    }

    private final CompatBridge bridge;
    private final int videoPort;
    private final String authToken;

    private final Object qualityLock = new Object();
    private final AtomicLong qualityRevSeq = new AtomicLong(1L);
    private volatile StreamQuality targetQuality =
            new StreamQuality(DEFAULT_MAX_EDGE, DEFAULT_BIT_RATE, DEFAULT_FRAME_RATE, 1L);
    private volatile StreamQuality lastGoodQuality = this.targetQuality;

    private static final AtomicLong STREAM_GEN = new AtomicLong(0L);

    private final Object sessionLock = new Object();
    private final Semaphore preAuthSlots = new Semaphore(MAX_PENDING_PRE_AUTH);
    private volatile ActiveSession currentSession;
    private long latestStreamGen = 0L;
    private final AtomicInteger activeSessionCount = new AtomicInteger(0);
    private final AtomicBoolean serverStopped = new AtomicBoolean(false);
    private volatile ServerSocket serverSocket;

    public ScreenStreamer(CompatBridge bridge, int videoPort) {
        this.bridge = bridge;
        this.videoPort = videoPort;
        String tok = System.getenv("DROIDDOM_TOKEN");
        this.authToken = (tok != null && !tok.isEmpty()) ? tok : null;
    }

    public StreamQuality getTargetQuality() {
        return this.targetQuality;
    }

    public int getTargetMaxEdge() {
        return this.targetQuality.maxEdge;
    }

    public int getTargetBitrate() {
        return this.targetQuality.bitrate;
    }

    public int getTargetMaxFps() {
        return this.targetQuality.fps;
    }

    /**
     * Dynamically updates stream quality targets atomically (clamped to safe hardware bounds) and
     * bumps the revision so any active streaming session rebuilds MediaCodec + VirtualDisplay and
     * emits a type-2 stream_config packet + fresh IDR keyframe (rolling back on codec failure).
     */
    public int[] updateQuality(int maxEdge, int bitrate, int fps) {
        int clampedEdge = Math.max(MIN_MAX_EDGE, Math.min(MAX_MAX_EDGE, maxEdge));
        int clampedBitrate = Math.max(MIN_BIT_RATE, Math.min(MAX_BIT_RATE, bitrate));
        int clampedFps = Math.max(MIN_FRAME_RATE, Math.min(MAX_FRAME_RATE, fps));
        synchronized (qualityLock) {
            long rev = this.qualityRevSeq.incrementAndGet();
            this.targetQuality = new StreamQuality(clampedEdge, clampedBitrate, clampedFps, rev);
        }
        return new int[]{clampedEdge, clampedBitrate, clampedFps};
    }

    public boolean hasActiveSession() {
        return activeSessionCount.get() > 0;
    }

    /**
     * Reliably marks the specified video session generation for graceful viewer-hide pause
     * via the command socket even if an in-band TCP 'P' byte races with FIN/RST.
     * Preserves Screen-Off Mirroring under the 120s safety watchdog lease.
     */
    public boolean requestGracefulPause(long gen) {
        if (gen <= 0L) return false;
        synchronized (sessionLock) {
            ActiveSession cur = this.currentSession;
            if (cur != null && cur.streamGen == gen) {
                cur.gracefulHidePause.set(true);
                bridge.renewDisplayPowerLease();
                Main.touchActivity();
                return true;
            }
            return false;
        }
    }

    public void shutdown() {
        serverStopped.set(true);
        ServerSocket ss = this.serverSocket;
        if (ss != null) {
            try {
                ss.close();
            } catch (Throwable ignored) {}
        }
        ActiveSession cur = this.currentSession;
        if (cur != null) {
            cur.requestStop();
        }
    }

    public void startBackgroundAcceptLoop() {
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
                runServer();
            }
        }, "DroidDomVideoServer");
        t.setDaemon(true);
        t.start();
    }

    static void closeQuietly(Socket s) {
        if (s != null) {
            try {
                s.close();
            } catch (Throwable ignored) {}
        }
    }

    private void runServer() {
        try (ServerSocket server = new ServerSocket(videoPort, 4, InetAddress.getByName("127.0.0.1"))) {
            server.setReuseAddress(true);
            this.serverSocket = server;
            while (!serverStopped.get() && !server.isClosed()) {
                final Socket client;
                try {
                    client = server.accept();
                } catch (Throwable acceptErr) {
                    if (serverStopped.get() || server.isClosed()) {
                        break;
                    }
                    continue;
                }
                if (!preAuthSlots.tryAcquire()) {
                    closeQuietly(client);
                    continue;
                }
                boolean started = false;
                try {
                    client.setTcpNoDelay(true);
                    Thread worker = new Thread(new Runnable() {
                        @Override
                        public void run() {
                            handleIncomingClient(client);
                        }
                    }, "DroidDomVideoWorker");
                    worker.setDaemon(true);
                    worker.start();
                    started = true;
                } catch (Throwable ignored) {
                } finally {
                    if (!started) {
                        preAuthSlots.release();
                        closeQuietly(client);
                    }
                }
            }
        } catch (Throwable ignored) {
        } finally {
            this.serverSocket = null;
        }
    }

    private void handleIncomingClient(Socket socket) {
        boolean holdsPreAuthPermit = true;
        try {
            // Authenticate BEFORE displacing any active streaming session
            if (authToken != null) {
                if (!authenticateSocket(socket, authToken)) {
                    closeQuietly(socket);
                    return;
                }
            }
        } finally {
            if (holdsPreAuthPermit) {
                holdsPreAuthPermit = false;
                preAuthSlots.release();
            }
        }

        final ActiveSession mine;
        final ActiveSession prev;
        synchronized (sessionLock) {
            if (serverStopped.get()) {
                closeQuietly(socket);
                return;
            }
            long nextGen = STREAM_GEN.incrementAndGet();
            mine = new ActiveSession(socket, nextGen);
            prev = currentSession;
            currentSession = mine;
            latestStreamGen = nextGen;
        }

        if (prev != null) {
            prev.requestStop();
            try {
                prev.exited.await(2000L, TimeUnit.MILLISECONDS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }

        activeSessionCount.incrementAndGet();
        Main.touchActivity();
        bridge.renewDisplayPowerLease();
        try {
            streamToClient(mine);
        } finally {
            mine.requestStop();
            // P1-1 / P1-26 / X-BUG-P1-10 safety: check current streamGen & restore physical display power
            // atomically under sessionLock so an exiting session A can never wake a newly leased session B.
            synchronized (sessionLock) {
                int remaining = activeSessionCount.decrementAndGet();
                boolean isStillCurrent = (currentSession == mine && latestStreamGen == mine.streamGen);
                if (currentSession == mine) {
                    currentSession = null;
                }
                if (isStillCurrent && remaining == 0 && bridge.isScreenPowerOff()) {
                    if (mine.gracefulHidePause.get() && !serverStopped.get()) {
                        bridge.renewDisplayPowerLease();
                    } else {
                        bridge.restoreAllPoweredOffDisplays();
                    }
                }
            }
            mine.exited.countDown();
        }
    }

    /**
     * Reads a single newline-terminated auth line under a strict wall-clock deadline and
     * total wire-byte cap (including CR and LF). Consumes zero bytes past the terminating LF.
     * Requires a terminating LF: returns null on EOF before LF, deadline expiry, byte overflow, or I/O error.
     */
    static String readBoundedAuthLine(Socket s, InputStream in, long deadlineMs, int maxBytes) {
        try {
            ByteArrayOutputStream lineBuf = new ByteArrayOutputStream(128);
            int totalBytes = 0;
            while (true) {
                long remainingMs = deadlineMs - SystemClock.elapsedRealtime();
                if (remainingMs <= 0L) {
                    return null;
                }
                int soTimeout = (int) Math.min(Integer.MAX_VALUE, Math.max(1L, remainingMs));
                s.setSoTimeout(soTimeout);
                int b = in.read();
                if (b == -1) {
                    return null;
                }
                totalBytes++;
                if (totalBytes > maxBytes) {
                    return null;
                }
                if (b == '\n') {
                    return new String(lineBuf.toByteArray(), StandardCharsets.UTF_8);
                }
                if (b != '\r') {
                    lineBuf.write(b);
                }
            }
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static boolean authenticateSocket(Socket s, String expectedToken) {
        try {
            long deadlineMs = SystemClock.elapsedRealtime() + AUTH_DEADLINE_MS;
            String line = readBoundedAuthLine(s, s.getInputStream(), deadlineMs, AUTH_MAX_BYTES);
            if (line == null) return false;
            String provided = null;
            if (line.startsWith("auth ")) {
                provided = line.substring(5);
            } else if (line.startsWith("auth\t")) {
                provided = line.substring(5);
            }
            if (provided == null || !constantTimeEquals(provided, expectedToken)) {
                return false;
            }
            s.setSoTimeout(0);
            return true;
        } catch (Throwable ignored) {
            return false;
        }
    }

    static boolean constantTimeEquals(String a, String b) {
        if (a == null || b == null) return false;
        byte[] ab = a.getBytes(StandardCharsets.UTF_8);
        byte[] bb = b.getBytes(StandardCharsets.UTF_8);
        if (ab.length != bb.length) return false;
        int diff = 0;
        for (int i = 0; i < ab.length; i++) {
            diff |= (ab[i] ^ bb[i]);
        }
        return diff == 0;
    }

    private void streamToClient(final ActiveSession session) {
        final Socket s = session.socket;
        final AtomicBoolean displayChanged = new AtomicBoolean(false);
        final AtomicBoolean idrRequested = new AtomicBoolean(false);
        final AtomicReference<EncoderPipeline> activePipelineRef = new AtomicReference<>(null);
        DisplayWatchers watchers = null;
        EncoderPipeline pipeline = null;
        Thread eofWatcher = null;
        boolean greetingSent = false;

        try {
            final DataOutputStream out = new DataOutputStream(new BufferedOutputStream(s.getOutputStream(), 65536));

            // Peer-EOF, on-demand IDR ('R' / 0x52), and graceful transient viewer-hide pause ('P' / 0x50)
            // reader thread so idle disconnects immediately release encoder & capture display.
            eofWatcher = new Thread(new Runnable() {
                @Override
                public void run() {
                    try {
                        InputStream in = s.getInputStream();
                        byte[] drain = new byte[64];
                        while (!session.stopped.get() && !s.isClosed()) {
                            int r = in.read(drain);
                            if (r < 0) break;
                            boolean wantIdr = false;
                            boolean wantGracefulPause = false;
                            for (int i = 0; i < r; i++) {
                                byte c = drain[i];
                                if (c == (byte) 'R') {
                                    wantIdr = true;
                                } else if (c == (byte) 'P') {
                                    wantGracefulPause = true;
                                }
                            }
                            if (wantGracefulPause) {
                                session.gracefulHidePause.set(true);
                                bridge.renewDisplayPowerLease();
                                Main.touchActivity();
                                break;
                            }
                            if (wantIdr) {
                                EncoderPipeline cur = activePipelineRef.get();
                                if (cur == null || !cur.requestSyncFrame()) {
                                    idrRequested.set(true);
                                }
                                Main.touchActivity();
                            }
                        }
                    } catch (Throwable ignored) {
                    } finally {
                        session.requestStop();
                    }
                }
            }, "DroidDomVideoPeerWatch");
            eofWatcher.setDaemon(true);
            eofWatcher.start();

            int dispId = bridge.resolveActiveDisplayId(-1);
            watchers = DisplayWatchers.register(bridge, dispId, displayChanged);

            int[] metrics = bridge.getDisplayMetrics(dispId);
            int curPhysW = metrics[0];
            int curPhysH = metrics[1];
            int curRot = metrics[2];
            int curLayerStack = metrics.length > 4 ? metrics[4] : 0;

            int gen = 1;
            StreamQuality curQuality = this.targetQuality;
            int[] encSize = computeEncodedSize(curPhysW, curPhysH, curQuality.maxEdge);
            int encW = encSize[0];
            int encH = encSize[1];

            try {
                pipeline = EncoderPipeline.start(
                        encW, encH, curPhysW, curPhysH, dispId, curLayerStack, curQuality.bitrate, curQuality.fps);
                activePipelineRef.set(pipeline);
                this.lastGoodQuality = curQuality;
            } catch (Throwable t) {
                StreamQuality fallbackQuality = this.lastGoodQuality;
                if (fallbackQuality != null && !curQuality.sameParams(fallbackQuality)) {
                    try {
                        StreamQuality rolled;
                        synchronized (qualityLock) {
                            rolled = new StreamQuality(
                                    fallbackQuality.maxEdge,
                                    fallbackQuality.bitrate,
                                    fallbackQuality.fps,
                                    this.qualityRevSeq.incrementAndGet());
                            if (this.targetQuality.rev == curQuality.rev) {
                                this.targetQuality = rolled;
                            }
                            this.lastGoodQuality = rolled;
                        }
                        curQuality = rolled;
                        encSize = computeEncodedSize(curPhysW, curPhysH, curQuality.maxEdge);
                        encW = encSize[0];
                        encH = encSize[1];
                        pipeline = EncoderPipeline.start(
                                encW, encH, curPhysW, curPhysH, dispId, curLayerStack, curQuality.bitrate, curQuality.fps);
                        activePipelineRef.set(pipeline);
                    } catch (Throwable t2) {
                        sendInitialError(out, "CAPTURE_FAILED", describeThrowable(t2));
                        return;
                    }
                } else {
                    sendInitialError(out, "CAPTURE_FAILED", describeThrowable(t));
                    return;
                }
            }

            // Emit Line-1 JSON greeting IMMEDIATELY after EncoderPipeline.start(...) succeeds
            // so the host never hits its header read timeout when the phone screen is asleep or static.
            String lastAnnouncedCodec = DEFAULT_CODEC_TAG;
            emitConfigHeader(out, greetingSent, gen, session.streamGen, encW, encH, curPhysW, curPhysH, curRot,
                    lastAnnouncedCodec, curQuality.maxEdge, curQuality.bitrate, curQuality.fps);
            greetingSent = true;

            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
            byte[] scratch = new byte[131072];
            AvcConfigCache avcConfig = new AvcConfigCache();
            boolean genHeaderSent = true;
            boolean emittedFrameThisGen = false;
            boolean sentDelayedSync = false;
            long genStartMs = SystemClock.uptimeMillis();
            long lastPollMs = genStartMs;
            long lastWireWriteMs = genStartMs;
            long lastPtsUs = -1L;

            while (!session.stopped.get() && !s.isClosed() && !serverStopped.get()) {
                long nowMs = SystemClock.uptimeMillis();

                // Tri-layer rotation / display-topology change check + atomic dynamic stream quality hot-reconfig
                StreamQuality desiredQuality = this.targetQuality;
                boolean qualDirty = (desiredQuality.rev != curQuality.rev);
                boolean dispDirty = displayChanged.getAndSet(false) || (nowMs - lastPollMs) >= POLL_INTERVAL_MS;
                if (qualDirty || dispDirty) {
                    int newDispId = dispId;
                    int newW = curPhysW;
                    int newH = curPhysH;
                    int newRot = curRot;
                    int newLayerStack = curLayerStack;

                    if (dispDirty) {
                        lastPollMs = nowMs;
                        bridge.renewDisplayPowerLease();
                        // Re-resolve active capture display on topology changes (foldable switches / display removal)
                        newDispId = bridge.resolveActiveDisplayId(-1);
                        int[] latest = bridge.getDisplayMetrics(newDispId);
                        newW = latest[0];
                        newH = latest[1];
                        newRot = latest[2];
                        newLayerStack = latest.length > 4 ? latest[4] : curLayerStack;

                        // Guard race where rotation updates before DisplayManagerService commits swapped W/H
                        if (newDispId == dispId && ((newRot % 2) != (curRot % 2))
                                && newW == curPhysW && newH == curPhysH) {
                            for (int retry = 0; retry < 3 && !session.stopped.get(); retry++) {
                                try {
                                    Thread.sleep(35L);
                                } catch (InterruptedException ie) {
                                    Thread.currentThread().interrupt();
                                    break;
                                }
                                newDispId = bridge.resolveActiveDisplayId(-1);
                                latest = bridge.getDisplayMetrics(newDispId);
                                newW = latest[0];
                                newH = latest[1];
                                newRot = latest[2];
                                newLayerStack = latest.length > 4 ? latest[4] : curLayerStack;
                                if (newDispId != dispId || newW != curPhysW || newH != curPhysH) {
                                    break;
                                }
                            }
                        }
                    }

                    boolean displayDiff = (newDispId != dispId
                            || newLayerStack != curLayerStack
                            || newW != curPhysW
                            || newH != curPhysH
                            || newRot != curRot);
                    if (displayDiff || qualDirty) {
                        StreamQuality prevGood = this.lastGoodQuality != null ? this.lastGoodQuality : curQuality;
                        int[] nextEncSize = computeEncodedSize(newW, newH, desiredQuality.maxEdge);
                        int nextEncW = nextEncSize[0];
                        int nextEncH = nextEncSize[1];
                        int prevDispId = dispId;

                        activePipelineRef.set(null);
                        pipeline.closeQuietly();
                        pipeline = null;

                        gen++;
                        try {
                            pipeline = EncoderPipeline.start(
                                    nextEncW, nextEncH, newW, newH, newDispId, newLayerStack,
                                    desiredQuality.bitrate, desiredQuality.fps);
                            activePipelineRef.set(pipeline);
                            dispId = newDispId;
                            curPhysW = newW;
                            curPhysH = newH;
                            curRot = newRot;
                            curLayerStack = newLayerStack;
                            curQuality = desiredQuality;
                            this.lastGoodQuality = desiredQuality;
                            encW = nextEncW;
                            encH = nextEncH;
                        } catch (Throwable t) {
                            if (qualDirty) {
                                // P1-7 rollback: unsupported codec tuple must never kill the live stream
                                StreamQuality rolled;
                                synchronized (qualityLock) {
                                    rolled = new StreamQuality(
                                            prevGood.maxEdge,
                                            prevGood.bitrate,
                                            prevGood.fps,
                                            this.qualityRevSeq.incrementAndGet());
                                    if (this.targetQuality.rev == desiredQuality.rev) {
                                        this.targetQuality = rolled;
                                    }
                                    this.lastGoodQuality = rolled;
                                }
                                int[] rbSize = computeEncodedSize(newW, newH, rolled.maxEdge);
                                try {
                                    pipeline = EncoderPipeline.start(
                                            rbSize[0], rbSize[1], newW, newH, newDispId, newLayerStack,
                                            rolled.bitrate, rolled.fps);
                                    activePipelineRef.set(pipeline);
                                    dispId = newDispId;
                                    curPhysW = newW;
                                    curPhysH = newH;
                                    curRot = newRot;
                                    curLayerStack = newLayerStack;
                                    curQuality = rolled;
                                    encW = rbSize[0];
                                    encH = rbSize[1];
                                    if (greetingSent) {
                                        sendRollbackErrorPacket(out, "QUALITY_ROLLBACK", describeThrowable(t), rolled);
                                        lastWireWriteMs = SystemClock.uptimeMillis();
                                    }
                                } catch (Throwable rbErr) {
                                    if (!greetingSent) {
                                        sendInitialError(out, "CAPTURE_FAILED", describeThrowable(rbErr));
                                    } else {
                                        sendErrorPacket(out, "CAPTURE_FAILED", describeThrowable(rbErr));
                                    }
                                    return;
                                }
                            } else {
                                if (!greetingSent) {
                                    sendInitialError(out, "CAPTURE_FAILED", describeThrowable(t));
                                } else {
                                    sendErrorPacket(out, "CAPTURE_FAILED", describeThrowable(t));
                                }
                                return;
                            }
                        }

                        if (dispId != prevDispId) {
                            if (watchers != null) {
                                watchers.unregisterQuietly();
                            }
                            watchers = DisplayWatchers.register(bridge, dispId, displayChanged);
                        }

                        avcConfig.reset();
                        genHeaderSent = false;
                        emittedFrameThisGen = false;
                        sentDelayedSync = false;
                        genStartMs = SystemClock.uptimeMillis();
                        lastPollMs = genStartMs;
                        Main.touchActivity();
                        continue;
                    }
                }

                // Honor any on-demand IDR request ('R') that arrived during pipeline start/reconfig
                if (idrRequested.getAndSet(false)) {
                    pipeline.requestSyncFrame();
                }

                // Delayed IDR fallback (+120ms) if static screen hasn't produced its initial frame yet
                if (!emittedFrameThisGen && !sentDelayedSync && (nowMs - genStartMs) >= DELAYED_SYNC_MS) {
                    sentDelayedSync = true;
                    pipeline.requestSyncFrame();
                }

                int outIdx = pipeline.codec.dequeueOutputBuffer(info, DEQUEUE_TIMEOUT_US);
                if (outIdx == MediaCodec.INFO_TRY_AGAIN_LATER) {
                    long hbNowMs = SystemClock.uptimeMillis();
                    if (greetingSent && (hbNowMs - lastWireWriteMs) >= HEARTBEAT_INTERVAL_MS) {
                        sendHeartbeatPacket(out, hbNowMs);
                        lastWireWriteMs = hbNowMs;
                    }
                    continue;
                } else if (outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    MediaFormat outFmt = null;
                    try {
                        outFmt = pipeline.codec.getOutputFormat();
                    } catch (Throwable ignored) {}
                    if (outFmt != null) {
                        avcConfig.updateFromFormat(outFmt);
                        if (avcConfig.hasSps()) {
                            String realCodec = avcConfig.getCodecString();
                            if (!genHeaderSent || !realCodec.equals(lastAnnouncedCodec)) {
                                if (genHeaderSent) {
                                    gen++;
                                    emittedFrameThisGen = false;
                                }
                                emitConfigHeader(out, greetingSent, gen, session.streamGen, encW, encH, curPhysW, curPhysH, curRot,
                                        realCodec, curQuality.maxEdge, curQuality.bitrate, curQuality.fps);
                                lastAnnouncedCodec = realCodec;
                                genHeaderSent = true;
                                greetingSent = true;
                                lastWireWriteMs = SystemClock.uptimeMillis();
                            }
                        }
                    }
                    continue;
                } else if (outIdx < 0) {
                    long hbNowMs = SystemClock.uptimeMillis();
                    if (greetingSent && (hbNowMs - lastWireWriteMs) >= HEARTBEAT_INTERVAL_MS) {
                        sendHeartbeatPacket(out, hbNowMs);
                        lastWireWriteMs = hbNowMs;
                    }
                    continue;
                }

                try {
                    ByteBuffer buf = pipeline.codec.getOutputBuffer(outIdx);
                    if (buf != null && info.size > 0) {
                        int size = info.size;
                        if (size > scratch.length) {
                            scratch = new byte[Math.max(size, scratch.length * 2)];
                        }
                        buf.position(info.offset);
                        buf.limit(info.offset + size);
                        buf.get(scratch, 0, size);

                        if ((info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                            avcConfig.updateFromAnnexB(scratch, size);
                            if (avcConfig.hasSps()) {
                                String realCodec = avcConfig.getCodecString();
                                if (!genHeaderSent || !realCodec.equals(lastAnnouncedCodec)) {
                                    if (genHeaderSent) {
                                        gen++;
                                        emittedFrameThisGen = false;
                                    }
                                    emitConfigHeader(out, greetingSent, gen, session.streamGen, encW, encH, curPhysW, curPhysH, curRot,
                                            realCodec, curQuality.maxEdge, curQuality.bitrate, curQuality.fps);
                                    lastAnnouncedCodec = realCodec;
                                    genHeaderSent = true;
                                    greetingSent = true;
                                    lastWireWriteMs = SystemClock.uptimeMillis();
                                }
                            }
                        } else {
                            if (!genHeaderSent) {
                                String codecTag = avcConfig.getCodecString();
                                emitConfigHeader(out, greetingSent, gen, session.streamGen, encW, encH, curPhysW, curPhysH, curRot,
                                        codecTag, curQuality.maxEdge, curQuality.bitrate, curQuality.fps);
                                lastAnnouncedCodec = codecTag;
                                genHeaderSent = true;
                                greetingSent = true;
                                lastWireWriteMs = SystemClock.uptimeMillis();
                            }

                            boolean isKey = (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0;
                            byte[] configBytes = isKey ? avcConfig.getCombinedAnnexB() : null;
                            boolean prependCfg = isKey && configBytes != null && !containsSpsNearStart(scratch, size);
                            int h264Len = (prependCfg ? configBytes.length : 0) + size;
                            int payloadLen = 8 + h264Len;

                            long ptsUs = info.presentationTimeUs >= 0L
                                    ? info.presentationTimeUs
                                    : (SystemClock.elapsedRealtimeNanos() / 1000L);
                            if (ptsUs <= lastPtsUs) {
                                ptsUs = lastPtsUs + 1L;
                            }
                            lastPtsUs = ptsUs;

                            out.writeByte(isKey ? PKT_KEYFRAME : PKT_DELTA);
                            out.writeInt(payloadLen);
                            out.writeLong(ptsUs);
                            if (prependCfg) {
                                out.write(configBytes);
                            }
                            out.write(scratch, 0, size);
                            out.flush();

                            emittedFrameThisGen = true;
                            lastWireWriteMs = SystemClock.uptimeMillis();
                            Main.touchActivity();
                        }
                    }
                } finally {
                    pipeline.codec.releaseOutputBuffer(outIdx, false);
                }
            }
        } catch (IOException ignored) {
            // Normal disconnect when Live Deck closes
        } catch (Throwable t) {
            t.printStackTrace(System.err);
        } finally {
            activePipelineRef.set(null);
            if (watchers != null) {
                watchers.unregisterQuietly();
            }
            if (pipeline != null) {
                pipeline.closeQuietly();
            }
            // Give peer reader enough time to consume any buffered graceful-pause byte ('P')
            // if the encode loop exited first due to a write IOException on peer close.
            if (eofWatcher != null && !session.stopped.get()
                    && !session.gracefulHidePause.get() && !serverStopped.get()) {
                try {
                    eofWatcher.join(400L);
                } catch (InterruptedException ie) {
                    Thread.currentThread().interrupt();
                }
            }
            closeQuietly(s);
        }
    }

    private static String buildConfigJson(
            int encW,
            int encH,
            int physW,
            int physH,
            int rot,
            String codecTag,
            int gen,
            long streamGen,
            int maxEdge,
            int bitrate,
            int fps
    ) {
        return new JsonWriter(256)
                .beginObj()
                .kv("w", encW)
                .kv("h", encH)
                .kv("physW", physW)
                .kv("physH", physH)
                .kv("rotation", rot)
                .kvAlways("codec", codecTag)
                .kv("gen", gen)
                .kv("streamGen", streamGen)
                .kv("maxEdge", maxEdge)
                .kv("bitrate", bitrate)
                .kv("fps", fps)
                .endObj()
                .toString();
    }

    private static void emitConfigHeader(
            DataOutputStream out,
            boolean greetingSent,
            int gen,
            long streamGen,
            int encW,
            int encH,
            int physW,
            int physH,
            int rot,
            String codecTag,
            int maxEdge,
            int bitrate,
            int fps
    ) throws IOException {
        String json = buildConfigJson(encW, encH, physW, physH, rot, codecTag, gen, streamGen, maxEdge, bitrate, fps);
        if (!greetingSent) {
            // Always send Line-1 newline-terminated JSON greeting first, even if early rotation bumped gen > 1
            out.write((json + "\n").getBytes(StandardCharsets.UTF_8));
            out.flush();
        } else {
            byte[] payload = json.getBytes(StandardCharsets.UTF_8);
            out.writeByte(PKT_RECONFIG);
            out.writeInt(payload.length);
            out.write(payload);
            out.flush();
        }
    }

    private static void sendInitialError(DataOutputStream out, String code, String msg) {
        try {
            String json = new JsonWriter(192)
                    .beginObj()
                    .kvAlways("error", code)
                    .kvAlways("message", msg)
                    .endObj()
                    .toString();
            out.write((json + "\n").getBytes(StandardCharsets.UTF_8));
            out.flush();
        } catch (Throwable ignored) {}
    }

    private static void sendErrorPacket(DataOutputStream out, String code, String msg) {
        try {
            String json = new JsonWriter(192)
                    .beginObj()
                    .kvAlways("error", code)
                    .kvAlways("message", msg)
                    .endObj()
                    .toString();
            byte[] payload = json.getBytes(StandardCharsets.UTF_8);
            out.writeByte(PKT_ERROR);
            out.writeInt(payload.length);
            out.write(payload);
            out.flush();
        } catch (Throwable ignored) {}
    }

    private static void sendHeartbeatPacket(DataOutputStream out, long uptimeMs) throws IOException {
        out.writeByte(PKT_HEARTBEAT);
        out.writeInt(8);
        out.writeLong(uptimeMs);
        out.flush();
    }

    private static void sendRollbackErrorPacket(
            DataOutputStream out,
            String code,
            String msg,
            StreamQuality rolledBackTo
    ) {
        try {
            String json = new JsonWriter(256)
                    .beginObj()
                    .kvAlways("error", code)
                    .kvAlways("message", msg)
                    .kv("rolledBack", true)
                    .kv("maxEdge", rolledBackTo.maxEdge)
                    .kv("bitrate", rolledBackTo.bitrate)
                    .kv("fps", rolledBackTo.fps)
                    .endObj()
                    .toString();
            byte[] payload = json.getBytes(StandardCharsets.UTF_8);
            out.writeByte(PKT_ERROR);
            out.writeInt(payload.length);
            out.write(payload);
            out.flush();
        } catch (Throwable ignored) {}
    }

    /**
     * Computes 16px-aligned encoder dimensions preserving physical aspect ratio closely (min 16, longest <= maxEdge).
     */
    static int[] computeEncodedSize(int physW, int physH, int maxEdge) {
        int safeW = Math.max(16, physW);
        int safeH = Math.max(16, physH);
        int longest = Math.max(safeW, safeH);
        double scale = longest > maxEdge ? ((double) maxEdge / (double) longest) : 1.0;
        int encW = Math.max(16, ((int) Math.round((safeW * scale) / 16.0)) * 16);
        int encH = Math.max(16, ((int) Math.round((safeH * scale) / 16.0)) * 16);
        int maxAligned = (maxEdge / 16) * 16;
        if (encW > maxAligned) encW = maxAligned;
        if (encH > maxAligned) encH = maxAligned;
        return new int[]{encW, encH};
    }

    private static boolean containsSpsNearStart(byte[] data, int len) {
        int limit = Math.min(len, 256);
        for (int i = 0; i + 3 < limit; i++) {
            if (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 && (data[i + 3] & 0x1F) == 7) {
                return true;
            }
        }
        return false;
    }

    /**
     * Tracks H.264 Annex-B SPS (NAL type 7) and PPS (NAL type 8) independently so a standalone
     * repeat PPS buffer never overwrites or erases the cached SPS.
     */
    private static final class AvcConfigCache {
        private byte[] cachedSps;
        private byte[] cachedPps;
        private byte[] fallbackConfig;

        void reset() {
            cachedSps = null;
            cachedPps = null;
            fallbackConfig = null;
        }

        boolean hasSps() {
            return cachedSps != null;
        }

        boolean updateFromFormat(MediaFormat fmt) {
            if (fmt == null) return false;
            boolean updated = false;
            ByteBuffer csd0 = fmt.getByteBuffer("csd-0");
            ByteBuffer csd1 = fmt.getByteBuffer("csd-1");
            if (csd0 != null) {
                updated |= updateFromByteBuffer(csd0);
            }
            if (csd1 != null) {
                updated |= updateFromByteBuffer(csd1);
            }
            return updated;
        }

        private boolean updateFromByteBuffer(ByteBuffer src) {
            ByteBuffer dup = src.duplicate();
            int rem = dup.remaining();
            if (rem <= 0) return false;
            byte[] tmp = new byte[rem];
            dup.get(tmp);
            return updateFromAnnexB(tmp, tmp.length);
        }

        boolean updateFromAnnexB(byte[] data, int len) {
            if (data == null || len <= 0) return false;
            boolean foundStartCode = false;
            int prevNalStart = -1;
            boolean updated = false;

            int i = 0;
            while (i < len) {
                int scLen = 0;
                if (i + 3 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1) {
                    scLen = 4;
                } else if (i + 2 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1) {
                    scLen = 3;
                }
                if (scLen > 0) {
                    foundStartCode = true;
                    if (prevNalStart >= 0 && i > prevNalStart) {
                        updated |= ingestSingleNal(data, prevNalStart, i - prevNalStart);
                    }
                    prevNalStart = i + scLen;
                    i = prevNalStart;
                } else {
                    i++;
                }
            }

            if (foundStartCode) {
                if (prevNalStart >= 0 && len > prevNalStart) {
                    updated |= ingestSingleNal(data, prevNalStart, len - prevNalStart);
                }
            } else {
                // Raw single NAL without Annex-B start code
                updated |= ingestSingleNal(data, 0, len);
            }
            return updated;
        }

        private boolean ingestSingleNal(byte[] data, int offset, int nalLen) {
            if (nalLen <= 0) return false;
            int nalType = data[offset] & 0x1F;
            byte[] prefixed = new byte[4 + nalLen];
            prefixed[0] = 0;
            prefixed[1] = 0;
            prefixed[2] = 0;
            prefixed[3] = 1;
            System.arraycopy(data, offset, prefixed, 4, nalLen);

            if (nalType == 7) {
                cachedSps = prefixed;
                return true;
            } else if (nalType == 8) {
                cachedPps = prefixed;
                return true;
            } else if (cachedSps == null && cachedPps == null) {
                fallbackConfig = prefixed;
                return true;
            }
            return false;
        }

        byte[] getCombinedAnnexB() {
            if (cachedSps != null && cachedPps != null) {
                byte[] out = new byte[cachedSps.length + cachedPps.length];
                System.arraycopy(cachedSps, 0, out, 0, cachedSps.length);
                System.arraycopy(cachedPps, 0, out, cachedSps.length, cachedPps.length);
                return out;
            }
            if (cachedSps != null) return cachedSps;
            if (cachedPps != null) return cachedPps;
            return fallbackConfig;
        }

        String getCodecString() {
            // cachedSps layout: [00, 00, 00, 01, nalHeader(0x67), profile_idc, constraint_flags, level_idc, ...]
            if (cachedSps != null && cachedSps.length >= 8) {
                int p = cachedSps[5] & 0xFF;
                int c = cachedSps[6] & 0xFF;
                int l = cachedSps[7] & 0xFF;
                return String.format(Locale.ROOT, "avc1.%02x%02x%02x", p, c, l);
            }
            return DEFAULT_CODEC_TAG;
        }
    }

    private static String describeThrowable(Throwable t) {
        Throwable root = (t instanceof InvocationTargetException && t.getCause() != null)
                ? t.getCause()
                : t;
        String msg = root.getMessage();
        return root.getClass().getSimpleName() + (msg != null && !msg.isEmpty() ? ": " + msg : "");
    }

    private static final class ActiveSession {
        final Socket socket;
        final long streamGen;
        final AtomicBoolean stopped = new AtomicBoolean(false);
        final AtomicBoolean gracefulHidePause = new AtomicBoolean(false);
        final CountDownLatch exited = new CountDownLatch(1);

        ActiveSession(Socket socket, long streamGen) {
            this.socket = socket;
            this.streamGen = streamGen;
        }

        void requestStop() {
            stopped.set(true);
            closeQuietly(socket);
        }
    }

    /**
     * Owns one generation of MediaCodec + InputSurface + CaptureDisplay (DisplayManager or SurfaceControl).
     */
    private static final class EncoderPipeline {
        final MediaCodec codec;
        final Surface inputSurface;
        final CaptureDisplay captureDisplay;
        private boolean closed = false;

        private EncoderPipeline(MediaCodec codec, Surface inputSurface, CaptureDisplay captureDisplay) {
            this.codec = codec;
            this.inputSurface = inputSurface;
            this.captureDisplay = captureDisplay;
        }

        static EncoderPipeline start(
                int encW,
                int encH,
                int physW,
                int physH,
                int dispId,
                int layerStack,
                int bitrate,
                int maxFps
        ) throws Exception {
            MediaCodec codec = null;
            Surface surface = null;
            CaptureDisplay capture = null;
            boolean transferred = false;
            try {
                codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC);
                MediaFormat format = buildEncoderFormat(encW, encH, bitrate, maxFps, true);
                try {
                    codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                } catch (Throwable firstErr) {
                    // Retry without vendor-optional max-fps-to-encoder key if rejected
                    codec.reset();
                    MediaFormat fallbackFmt = buildEncoderFormat(encW, encH, bitrate, maxFps, false);
                    codec.configure(fallbackFmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                }
                surface = codec.createInputSurface();
                capture = CaptureDisplay.create(encW, encH, physW, physH, dispId, layerStack, surface);
                codec.start();

                EncoderPipeline pipe = new EncoderPipeline(codec, surface, capture);
                pipe.requestSyncFrame();
                transferred = true;
                return pipe;
            } finally {
                if (!transferred) {
                    if (capture != null) capture.closeQuietly();
                    if (codec != null) {
                        try { codec.stop(); } catch (Throwable ignored) {}
                        try { codec.release(); } catch (Throwable ignored) {}
                    }
                    if (surface != null) {
                        try { surface.release(); } catch (Throwable ignored) {}
                    }
                }
            }
        }

        private static MediaFormat buildEncoderFormat(
                int encW,
                int encH,
                int bitrate,
                int maxFps,
                boolean includeMaxFps
        ) {
            MediaFormat format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, encW, encH);
            format.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
            format.setInteger(MediaFormat.KEY_BIT_RATE, bitrate);
            format.setInteger(MediaFormat.KEY_FRAME_RATE, maxFps);
            format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, I_FRAME_INTERVAL_SEC);
            // Repeat last frame after 1s so static awake screens paint immediately on connect/wake
            // without high idle FPS burn (minimized/hidden viewers still stop the encoder completely).
            format.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, REPEAT_PREVIOUS_FRAME_AFTER_US);
            if (includeMaxFps) {
                try {
                    format.setFloat("max-fps-to-encoder", (float) maxFps);
                } catch (Throwable ignored) {}
            }
            return format;
        }

        synchronized boolean requestSyncFrame() {
            if (closed || codec == null) return false;
            try {
                Bundle syncReq = new Bundle();
                syncReq.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
                codec.setParameters(syncReq);
                return true;
            } catch (Throwable ignored) {
                return false;
            }
        }

        synchronized void closeQuietly() {
            if (closed) return;
            closed = true;
            if (captureDisplay != null) {
                captureDisplay.closeQuietly();
            }
            if (codec != null) {
                try { codec.stop(); } catch (Throwable ignored) {}
                try { codec.release(); } catch (Throwable ignored) {}
            }
            if (inputSurface != null) {
                try { inputSurface.release(); } catch (Throwable ignored) {}
            }
        }
    }

    /**
     * Dual-path display mirror:
     * - API 34+: DisplayManager.createVirtualDisplay(String, int, int, int, Surface)
     * - API 29-33 fallback: SurfaceControl.createDisplay + transaction projection + destroyDisplay
     */
    private static final class CaptureDisplay {
        private final VirtualDisplay virtualDisplay;
        private final IBinder surfaceControlToken;

        private CaptureDisplay(VirtualDisplay virtualDisplay, IBinder surfaceControlToken) {
            this.virtualDisplay = virtualDisplay;
            this.surfaceControlToken = surfaceControlToken;
        }

        static CaptureDisplay create(
                int encW,
                int encH,
                int physW,
                int physH,
                int displayId,
                int layerStack,
                Surface surface
        ) throws Exception {
            Throwable dmError = null;

            // Path 1: API 34+ DisplayManager.createVirtualDisplay(String, int, int, int, Surface)
            if (Build.VERSION.SDK_INT >= 34) {
                try {
                    VirtualDisplay vd = createDisplayManagerMirror(encW, encH, displayId, surface);
                    if (vd != null) {
                        return new CaptureDisplay(vd, null);
                    }
                } catch (Throwable t) {
                    dmError = t;
                }
            }

            // Path 2: API 29-33 (or fallback) SurfaceControl virtual display
            try {
                IBinder token = createSurfaceControlMirror(encW, encH, physW, physH, layerStack, surface);
                if (token != null) {
                    return new CaptureDisplay(null, token);
                }
            } catch (Throwable scError) {
                // On pre-34 OEM builds that backported DisplayManager.createVirtualDisplay, try it last
                if (Build.VERSION.SDK_INT < 34) {
                    try {
                        VirtualDisplay vd = createDisplayManagerMirror(encW, encH, displayId, surface);
                        if (vd != null) {
                            return new CaptureDisplay(vd, null);
                        }
                    } catch (Throwable ignored) {}
                }
                String detail = "SurfaceControl=" + describeThrowable(scError);
                if (dmError != null) {
                    detail = "DisplayManager=" + describeThrowable(dmError) + "; " + detail;
                }
                throw new IllegalStateException("Mirror capture unavailable (" + detail + ")", scError);
            }

            throw new IllegalStateException("Mirror capture returned null handle");
        }

        private static VirtualDisplay createDisplayManagerMirror(
                int encW, int encH, int displayId, Surface surface
        ) throws Exception {
            Class<?> dmCls = Class.forName("android.hardware.display.DisplayManager");
            Method m = dmCls.getDeclaredMethod(
                    "createVirtualDisplay",
                    String.class,
                    int.class,
                    int.class,
                    int.class,
                    Surface.class
            );
            m.setAccessible(true);
            return (VirtualDisplay) m.invoke(null, "droiddom-live", encW, encH, displayId, surface);
        }

        private static IBinder createSurfaceControlMirror(
                int encW,
                int encH,
                int physW,
                int physH,
                int layerStack,
                Surface surface
        ) throws Exception {
            Class<?> scCls = Class.forName("android.view.SurfaceControl");
            Method createDisplay = scCls.getMethod("createDisplay", String.class, boolean.class);

            IBinder token = null;
            boolean wantSecure = (Process.myUid() == 0);
            if (wantSecure) {
                try {
                    token = (IBinder) createDisplay.invoke(null, "droiddom-live", true);
                } catch (Throwable ignored) {
                    token = null;
                }
            }
            if (token == null) {
                token = (IBinder) createDisplay.invoke(null, "droiddom-live", false);
            }
            if (token == null) {
                throw new IllegalStateException("SurfaceControl.createDisplay returned null");
            }

            try {
                Method openTx = scCls.getMethod("openTransaction");
                Method closeTx = scCls.getMethod("closeTransaction");
                Method setSurface = scCls.getMethod("setDisplaySurface", IBinder.class, Surface.class);
                Method setProjection = scCls.getMethod(
                        "setDisplayProjection", IBinder.class, int.class, Rect.class, Rect.class);
                Method setLayerStack = scCls.getMethod("setDisplayLayerStack", IBinder.class, int.class);

                Rect physRect = new Rect(0, 0, Math.max(1, physW), Math.max(1, physH));
                Rect encRect = new Rect(0, 0, Math.max(1, encW), Math.max(1, encH));

                openTx.invoke(null);
                try {
                    setSurface.invoke(null, token, surface);
                    setProjection.invoke(null, token, Surface.ROTATION_0, physRect, encRect);
                    setLayerStack.invoke(null, token, layerStack);
                } finally {
                    closeTx.invoke(null);
                }
                return token;
            } catch (Throwable t) {
                destroySurfaceControlDisplay(token);
                if (t instanceof Error) throw (Error) t;
                if (t instanceof Exception) throw (Exception) t;
                throw new RuntimeException(t);
            }
        }

        private static void destroySurfaceControlDisplay(IBinder token) {
            if (token == null) return;
            try {
                Class<?> scCls = Class.forName("android.view.SurfaceControl");
                scCls.getMethod("destroyDisplay", IBinder.class).invoke(null, token);
            } catch (Throwable ignored) {}
        }

        void closeQuietly() {
            if (virtualDisplay != null) {
                try {
                    virtualDisplay.release();
                } catch (Throwable ignored) {}
            }
            if (surfaceControlToken != null) {
                destroySurfaceControlDisplay(surfaceControlToken);
            }
        }
    }

    /**
     * Layers 1 & 2 of the tri-layer rotation/display watcher:
     * 1. IWindowManager.watchRotation via Proxy + Binder.onTransact (instant <5ms rotation push)
     * 2. DisplayManagerGlobal.registerDisplayListener on CompatBridge's live HandlerThread (foldables/resize)
     */
    private static final class DisplayWatchers {
        private final Object windowManager;
        private final Class<?> rotationWatcherIface;
        private final Object rotationWatcherProxy;

        private final Object displayManagerGlobal;
        private final DisplayManager.DisplayListener displayListener;

        private DisplayWatchers(
                Object windowManager,
                Class<?> rotationWatcherIface,
                Object rotationWatcherProxy,
                Object displayManagerGlobal,
                DisplayManager.DisplayListener displayListener
        ) {
            this.windowManager = windowManager;
            this.rotationWatcherIface = rotationWatcherIface;
            this.rotationWatcherProxy = rotationWatcherProxy;
            this.displayManagerGlobal = displayManagerGlobal;
            this.displayListener = displayListener;
        }

        static DisplayWatchers register(CompatBridge bridge, final int dispId, final AtomicBoolean displayChanged) {
            Object wm = CompatBridge.getWindowManagerService();
            Class<?> rwIface = null;
            Object rwProxy = null;

            // Layer 1: IWindowManager.watchRotation
            if (wm != null) {
                try {
                    final String descriptor = "android.view.IRotationWatcher";
                    final Binder binder = new Binder() {
                        @Override
                        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags)
                                throws RemoteException {
                            if (code == INTERFACE_TRANSACTION) {
                                if (reply != null) {
                                    reply.writeString(descriptor);
                                }
                                return true;
                            }
                            if (code == FIRST_CALL_TRANSACTION) {
                                try {
                                    data.enforceInterface(descriptor);
                                    data.readInt(); // new rotation
                                } catch (Throwable ignored) {}
                                displayChanged.set(true);
                                return true;
                            }
                            return super.onTransact(code, data, reply, flags);
                        }
                    };

                    rwIface = Class.forName(descriptor);
                    Object proxy = Proxy.newProxyInstance(
                            rwIface.getClassLoader(),
                            new Class<?>[]{rwIface},
                            new InvocationHandler() {
                                @Override
                                public Object invoke(Object p, Method method, Object[] args) {
                                    String name = method.getName();
                                    if ("asBinder".equals(name)) return binder;
                                    if ("onRotationChanged".equals(name)) {
                                        displayChanged.set(true);
                                        return null;
                                    }
                                    if ("toString".equals(name)) return "DroidDomRotationWatcher";
                                    if ("hashCode".equals(name)) return System.identityHashCode(p);
                                    if ("equals".equals(name)) return args != null && args.length == 1 && args[0] == p;
                                    return null;
                                }
                            }
                    );

                    boolean registered = false;
                    try {
                        Method watch2 = wm.getClass().getMethod("watchRotation", rwIface, int.class);
                        watch2.invoke(wm, proxy, dispId);
                        registered = true;
                    } catch (NoSuchMethodException ignored) {
                        Method watch1 = wm.getClass().getMethod("watchRotation", rwIface);
                        watch1.invoke(wm, proxy);
                        registered = true;
                    }
                    if (registered) {
                        rwProxy = proxy;
                    }
                } catch (Throwable ignored) {
                    rwProxy = null;
                }
            }

            // Layer 2: DisplayManagerGlobal.registerDisplayListener (probes Handler & Executor overloads)
            Object dmg = CompatBridge.getDisplayManagerGlobal();
            DisplayManager.DisplayListener registeredListener = null;
            if (dmg != null) {
                try {
                    final Handler handler = bridge.getBinderHandler();
                    final Executor executor = new Executor() {
                        @Override
                        public void execute(Runnable command) {
                            handler.post(command);
                        }
                    };
                    DisplayManager.DisplayListener listener = new DisplayManager.DisplayListener() {
                        @Override
                        public void onDisplayAdded(int id) {
                            displayChanged.set(true);
                        }

                        @Override
                        public void onDisplayRemoved(int id) {
                            displayChanged.set(true);
                        }

                        @Override
                        public void onDisplayChanged(int id) {
                            displayChanged.set(true);
                        }
                    };

                    if (invokeRegisterDisplayListener(dmg, listener, handler, executor)) {
                        registeredListener = listener;
                    }
                } catch (Throwable ignored) {
                    registeredListener = null;
                }
            }

            return new DisplayWatchers(wm, rwIface, rwProxy, dmg, registeredListener);
        }

        private static boolean invokeRegisterDisplayListener(
                Object dmg,
                DisplayManager.DisplayListener listener,
                Handler handler,
                Executor executor
        ) {
            // EVENT_FLAG_DISPLAY_ADDED (1) | REMOVED (2) | CHANGED (4) = 7L
            long eventsMask = 7L;
            Method[] methods = dmg.getClass().getMethods();
            for (Method m : methods) {
                if (!"registerDisplayListener".equals(m.getName())) continue;
                Class<?>[] pts = m.getParameterTypes();
                if (pts.length < 2 || pts[0] != DisplayManager.DisplayListener.class) continue;
                Object[] args = new Object[pts.length];
                args[0] = listener;
                boolean matched = true;
                for (int i = 1; i < pts.length; i++) {
                    Class<?> t = pts[i];
                    if (t == Handler.class) {
                        args[i] = handler;
                    } else if (t == Executor.class) {
                        args[i] = executor;
                    } else if (t == long.class) {
                        args[i] = eventsMask;
                    } else if (t == String.class) {
                        args[i] = "com.android.shell";
                    } else if (t == boolean.class) {
                        args[i] = false;
                    } else {
                        matched = false;
                        break;
                    }
                }
                if (!matched) continue;
                try {
                    m.invoke(dmg, args);
                    return true;
                } catch (Throwable ignored) {}
            }
            return false;
        }

        void unregisterQuietly() {
            if (windowManager != null && rotationWatcherIface != null && rotationWatcherProxy != null) {
                try {
                    Method rm = windowManager.getClass().getMethod("removeRotationWatcher", rotationWatcherIface);
                    rm.invoke(windowManager, rotationWatcherProxy);
                } catch (Throwable ignored) {}
            }
            if (displayManagerGlobal != null && displayListener != null) {
                try {
                    Method unreg = displayManagerGlobal.getClass().getMethod(
                            "unregisterDisplayListener", DisplayManager.DisplayListener.class);
                    unreg.invoke(displayManagerGlobal, displayListener);
                } catch (Throwable ignored) {}
            }
        }
    }
}

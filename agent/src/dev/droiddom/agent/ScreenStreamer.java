package dev.droiddom.agent;

import android.hardware.display.VirtualDisplay;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.os.Bundle;
import android.view.Surface;

import java.io.DataOutputStream;
import java.io.OutputStream;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;

/**
 * On-demand zero-copy 60fps H.264 screen streamer over 127.0.0.1:27919.
 * Uses DisplayManager.createVirtualDisplay(..., Surface) -> MediaCodec("video/avc").
 * Consumes 0 CPU/GPU when no Live Deck client is connected.
 */
public final class ScreenStreamer {
    public static final int DEFAULT_VIDEO_PORT = 27919;
    private final CompatBridge bridge;
    private final int videoPort;

    public ScreenStreamer(CompatBridge bridge, int videoPort) {
        this.bridge = bridge;
        this.videoPort = videoPort;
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

    private void runServer() {
        try (ServerSocket server = new ServerSocket(videoPort, 4, InetAddress.getByName("127.0.0.1"))) {
            server.setReuseAddress(true);
            while (true) {
                Socket client = server.accept();
                client.setTcpNoDelay(true);
                // Stream to client on dedicated worker thread
                final Socket c = client;
                Thread worker = new Thread(new Runnable() {
                    @Override
                    public void run() {
                        streamToClient(c);
                    }
                }, "DroidDomVideoWorker");
                worker.setDaemon(true);
                worker.start();
            }
        } catch (Throwable ignored) {}
    }

    private void streamToClient(Socket socket) {
        MediaCodec codec = null;
        Surface inputSurface = null;
        VirtualDisplay virtualDisplay = null;

        try (Socket s = socket) {
            OutputStream rawOut = s.getOutputStream();
            DataOutputStream out = new DataOutputStream(rawOut);

            int dispId = bridge.resolveActiveDisplayId(-1);
            int[] metrics = bridge.getDisplayMetrics(dispId);
            int physW = metrics[0];
            int physH = metrics[1];

            // Scale to max 1280 on longest edge, aligned to 16px macroblocks for universal HW AVC support
            int maxEdge = 1280;
            float scale = Math.min(1.0f, (float) maxEdge / (float) Math.max(physW, physH));
            int encW = Math.max(256, ((int) (physW * scale) / 16) * 16);
            int encH = Math.max(256, ((int) (physH * scale) / 16) * 16);

            MediaFormat format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, encW, encH);
            format.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
            format.setInteger(MediaFormat.KEY_BIT_RATE, 4_000_000);
            format.setInteger(MediaFormat.KEY_FRAME_RATE, 60);
            format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1);
            // Ensure static screens still emit an initial/refresh frame within 80ms!
            format.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 80_000L);

            codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC);
            codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
            inputSurface = codec.createInputSurface();

            virtualDisplay = createMirrorVirtualDisplay(encW, encH, dispId, inputSurface);
            codec.start();

            // Request immediate IDR sync frame
            Bundle syncReq = new Bundle();
            syncReq.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
            codec.setParameters(syncReq);

            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
            byte[] configBytes = null;
            boolean headerSent = false;

            while (!s.isClosed()) {
                int outIdx = codec.dequeueOutputBuffer(info, 250_000L);
                if (outIdx == MediaCodec.INFO_TRY_AGAIN_LATER) {
                    // Heartbeat check if client disconnected
                    continue;
                } else if (outIdx >= 0) {
                    ByteBuffer buf = codec.getOutputBuffer(outIdx);
                    if (buf != null && info.size > 0) {
                        buf.position(info.offset);
                        buf.limit(info.offset + info.size);
                        byte[] chunk = new byte[info.size];
                        buf.get(chunk);

                        if ((info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                            configBytes = chunk;
                            if (!headerSent) {
                                String codecTag = extractAvcCodecString(configBytes);
                                String hdr = "{\"w\":" + encW
                                        + ",\"h\":" + encH
                                        + ",\"physW\":" + physW
                                        + ",\"physH\":" + physH
                                        + ",\"codec\":\"" + codecTag + "\"}\n";
                                out.write(hdr.getBytes(StandardCharsets.UTF_8));
                                out.flush();
                                headerSent = true;
                            }
                        } else {
                            if (!headerSent) {
                                String hdr = "{\"w\":" + encW
                                        + ",\"h\":" + encH
                                        + ",\"physW\":" + physW
                                        + ",\"physH\":" + physH
                                        + ",\"codec\":\"avc1.42e01f\"}\n";
                                out.write(hdr.getBytes(StandardCharsets.UTF_8));
                                out.flush();
                                headerSent = true;
                            }

                            boolean isKey = (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0;
                            if (isKey && configBytes != null) {
                                // Prepend Annex-B SPS+PPS before IDR slice so WebCodecs decodes immediately
                                int totalLen = configBytes.length + chunk.length;
                                out.writeByte(1);
                                out.writeInt(totalLen);
                                out.write(configBytes);
                                out.write(chunk);
                            } else {
                                out.writeByte(isKey ? 1 : 0);
                                out.writeInt(chunk.length);
                                out.write(chunk);
                            }
                            out.flush();
                        }
                    }
                    codec.releaseOutputBuffer(outIdx, false);
                }
            }
        } catch (java.io.IOException ignored) {
            // Normal disconnect when Live Deck browser tab closes
        } catch (Throwable t) {
            t.printStackTrace(System.err);
        } finally {
            if (virtualDisplay != null) {
                try {
                    virtualDisplay.release();
                } catch (Throwable ignored) {}
            }
            if (codec != null) {
                try {
                    codec.stop();
                } catch (Throwable ignored) {}
                try {
                    codec.release();
                } catch (Throwable ignored) {}
            }
            if (inputSurface != null) {
                try {
                    inputSurface.release();
                } catch (Throwable ignored) {}
            }
        }
    }

    private static VirtualDisplay createMirrorVirtualDisplay(int w, int h, int displayId, Surface surface) throws Exception {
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
        return (VirtualDisplay) m.invoke(null, "droiddom-live", w, h, displayId, surface);
    }

    /**
     * Parses Annex-B SPS NAL unit (0x67) to construct exact RFC 6381 `avc1.PPCCLL` codec string.
     */
    private static String extractAvcCodecString(byte[] annexB) {
        for (int i = 0; i + 6 < annexB.length; i++) {
            // Match 00 00 01 67 or 00 00 00 01 67
            if (annexB[i] == 0 && annexB[i + 1] == 0 && annexB[i + 2] == 1 && (annexB[i + 3] & 0x1F) == 7) {
                int p = annexB[i + 4] & 0xFF;
                int c = annexB[i + 5] & 0xFF;
                int l = annexB[i + 6] & 0xFF;
                return String.format("avc1.%02x%02x%02x", p, c, l);
            }
        }
        return "avc1.640028";
    }
}

package com.limelight.binding.input.haptics;

import java.util.ArrayList;
import java.util.List;

/**
 * Anti-aliased 48 kHz stereo S16LE -> 4 kHz Razer Kishi Sensa HD 64-byte HID-PCM packet encoder.
 *
 * <p>Uses a 63-tap Hamming-windowed sinc FIR low-pass filter (1.6 kHz cutoff) with independent
 * left/right channel history ring buffers before linear resampling to 4 kHz, applies a
 * conservative {@value #OUTPUT_GAIN} amplitude gain, and frames 12 stereo frames into the 64-byte
 * Razer HID-PCM report with XOR checksum.
 *
 * <p>Wire-format constants originate from {@code Geocld/PeaSyo} (AGPL-3.0, wire-format facts only);
 * filter and encoder design follow {@code qiin2333/moonlight-vplus} ({@code KishiPcmEncoder.kt},
 * GPL-3.0).
 */
public final class KishiPcmEncoder {
    public static final int INPUT_SAMPLE_RATE_HZ = 48_000;
    public static final int OUTPUT_SAMPLE_RATE_HZ = 4_000;
    public static final int FRAMES_PER_PACKET = 12;
    public static final int PACKET_BYTES = 64;
    public static final float OUTPUT_GAIN = 0.25f;

    static final int FIR_TAPS = 63;
    private static final int RING_SIZE = 64; // Power of 2 >= FIR_TAPS
    private static final int RING_MASK = RING_SIZE - 1;
    private static final double CUTOFF_HZ = 1600.0;

    private final float[] kernel;
    private final float[] historyL = new float[RING_SIZE];
    private final float[] historyR = new float[RING_SIZE];
    private int historyHead;

    private final double step;
    private double phase;
    private float prevFilteredL;
    private float prevFilteredR;
    private boolean hasPrevFiltered;

    private final short[] packetL = new short[FRAMES_PER_PACKET];
    private final short[] packetR = new short[FRAMES_PER_PACKET];
    private int packetFill;

    public KishiPcmEncoder() {
        this(INPUT_SAMPLE_RATE_HZ);
    }

    public KishiPcmEncoder(int inputSampleRateHz) {
        int rate = Math.max(OUTPUT_SAMPLE_RATE_HZ, inputSampleRateHz);
        this.step = (double) rate / (double) OUTPUT_SAMPLE_RATE_HZ;
        this.kernel = buildHammingSincKernel(FIR_TAPS, CUTOFF_HZ / (double) rate);
    }

    private static float[] buildHammingSincKernel(int taps, double normalizedCutoff) {
        float[] coeffs = new float[taps];
        int half = (taps - 1) / 2;
        double sum = 0.0;
        for (int i = 0; i < taps; i++) {
            int n = i - half;
            double sinc = (n == 0)
                    ? 2.0 * normalizedCutoff
                    : Math.sin(2.0 * Math.PI * normalizedCutoff * n) / (Math.PI * n);
            double window = 0.54 - 0.46 * Math.cos((2.0 * Math.PI * i) / (taps - 1));
            double v = sinc * window;
            coeffs[i] = (float) v;
            sum += v;
        }
        if (sum > 0.0) {
            for (int i = 0; i < taps; i++) {
                coeffs[i] = (float) (coeffs[i] / sum);
            }
        }
        return coeffs;
    }

    /** Clears filter history, resampling phase, and partial packet state. */
    public void reset() {
        for (int i = 0; i < RING_SIZE; i++) {
            historyL[i] = 0f;
            historyR[i] = 0f;
        }
        historyHead = 0;
        phase = 0.0;
        prevFilteredL = 0f;
        prevFilteredR = 0f;
        hasPrevFiltered = false;
        packetFill = 0;
    }

    /** Encodes interleaved stereo S16LE PCM bytes into zero or more 64-byte Kishi HID-PCM packets. */
    public List<byte[]> encode(byte[] pcm) {
        if (pcm == null || pcm.length < 4) {
            return java.util.Collections.emptyList();
        }
        return encode(pcm, 0, pcm.length & ~3);
    }

    /** Encodes a byte slice of interleaved stereo S16LE PCM into 64-byte Kishi packets. */
    public List<byte[]> encode(byte[] pcm, int offset, int length) {
        List<byte[]> packets = new ArrayList<>();
        if (pcm == null || offset < 0 || length < 4 || offset + length > pcm.length) {
            return packets;
        }
        int frames = length / 4;
        for (int f = 0; f < frames; f++) {
            int idx = offset + f * 4;
            short l = (short) ((pcm[idx] & 0xFF) | (pcm[idx + 1] << 8));
            short r = (short) ((pcm[idx + 2] & 0xFF) | (pcm[idx + 3] << 8));

            historyL[historyHead] = l;
            historyR[historyHead] = r;

            float fl = convolve(historyL, historyHead);
            float fr = convolve(historyR, historyHead);
            historyHead = (historyHead + 1) & RING_MASK;

            if (!hasPrevFiltered) {
                prevFilteredL = fl;
                prevFilteredR = fr;
                hasPrevFiltered = true;
            }

            while (phase < 1.0) {
                float frac = (float) phase;
                float interpL = prevFilteredL + (fl - prevFilteredL) * frac;
                float interpR = prevFilteredR + (fr - prevFilteredR) * frac;
                packetL[packetFill] = clampS16(interpL * OUTPUT_GAIN);
                packetR[packetFill] = clampS16(interpR * OUTPUT_GAIN);
                packetFill++;
                if (packetFill == FRAMES_PER_PACKET) {
                    packets.add(framePacket(packetL, packetR));
                    packetFill = 0;
                }
                phase += step;
            }
            phase -= 1.0;
            prevFilteredL = fl;
            prevFilteredR = fr;
        }
        return packets;
    }

    /** Builds a valid 64-byte all-zero silence packet with header and XOR checksum. */
    public static byte[] silencePacket() {
        short[] zeros = new short[FRAMES_PER_PACKET];
        return framePacket(zeros, zeros);
    }

    /** Frames 12 stereo S16LE samples into one 64-byte Razer Kishi HID-PCM report. */
    public static byte[] framePacket(short[] left, short[] right) {
        byte[] pkt = new byte[PACKET_BYTES];
        pkt[0] = 0x55;
        pkt[1] = (byte) 0xAA;
        // pkt[2..6] remain 0x00
        pkt[7] = 48; // 12 stereo frames * 4 bytes
        pkt[8] = (byte) 0xFE;
        pkt[9] = 0x79;
        int out = 10;
        for (int i = 0; i < FRAMES_PER_PACKET; i++) {
            short l = left[i];
            short r = right[i];
            pkt[out++] = (byte) (l & 0xFF);
            pkt[out++] = (byte) ((l >>> 8) & 0xFF);
            pkt[out++] = (byte) (r & 0xFF);
            pkt[out++] = (byte) ((r >>> 8) & 0xFF);
        }
        byte xor = 0;
        for (int i = 2; i < 58; i++) {
            xor ^= pkt[i];
        }
        pkt[58] = xor;
        return pkt;
    }

    /** Verifies header markers and XOR checksum of a 64-byte Kishi packet. */
    public static boolean isValidPacket(byte[] pkt) {
        if (pkt == null || pkt.length != PACKET_BYTES) {
            return false;
        }
        if (pkt[0] != 0x55 || pkt[1] != (byte) 0xAA || pkt[7] != 48
                || pkt[8] != (byte) 0xFE || pkt[9] != 0x79) {
            return false;
        }
        byte xor = 0;
        for (int i = 2; i < 58; i++) {
            xor ^= pkt[i];
        }
        return pkt[58] == xor;
    }

    private float convolve(float[] ring, int head) {
        float acc = 0f;
        int idx = head;
        for (int k = 0; k < FIR_TAPS; k++) {
            acc += ring[idx] * kernel[k];
            idx = (idx - 1) & RING_MASK;
        }
        return acc;
    }

    private static short clampS16(float value) {
        int rounded = Math.round(value);
        if (rounded > Short.MAX_VALUE) return Short.MAX_VALUE;
        if (rounded < Short.MIN_VALUE) return Short.MIN_VALUE;
        return (short) rounded;
    }
}

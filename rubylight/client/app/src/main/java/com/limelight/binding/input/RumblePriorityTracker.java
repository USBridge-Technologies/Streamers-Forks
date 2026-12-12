package com.limelight.binding.input;

import java.util.HashMap;
import java.util.Map;

/**
 * Pure per-slot rumble arbitration ensuring authored host rumble, hardware waveform haptics,
 * and authored waveform-to-rumble fallback strictly take priority over client-side
 * audio-to-haptics synthesis, mirroring {@code nightjar_policy::audio_haptics::RumblePriorityMixer}.
 *
 * <p>Priority order per controller slot:
 * <ol>
 *   <li>Active host standard rumble ({@code handleRumble} non-zero)</li>
 *   <li>Active hardware USB waveform playback (DualSense / Razer Kishi Sensa HD)</li>
 *   <li>Active authored DualSense waveform-to-rumble fallback (expires after {@value #AUTHORED_FALLBACK_EXPIRY_MS} ms)</li>
 *   <li>Cooldown window ({@value #AUTHORED_COOLDOWN_MS} ms) after host rumble stops</li>
 *   <li>Client-side audio-to-haptics synthesis</li>
 * </ol>
 */
public final class RumblePriorityTracker {
    /** Cooldown after host rumble clears before audio-to-haptics may resume on that slot. */
    public static final long AUTHORED_COOLDOWN_MS = 150L;

    /** Maximum lifetime of a waveform-to-rumble fallback sample without a fresh packet. */
    public static final long AUTHORED_FALLBACK_EXPIRY_MS = 60L;

    public enum Source {
        NONE,
        HOST,
        STEAM_HAPTICS,
        HARDWARE_WAVEFORM,
        AUTHORED_FALLBACK,
        COOLDOWN,
        AUDIO_HAPTICS
    }

    public static final class ResolvedRumble {
        public final short low;
        public final short high;
        public final Source source;

        ResolvedRumble(short low, short high, Source source) {
            this.low = low;
            this.high = high;
            this.source = source;
        }
    }

    private static final class SlotState {
        short hostLow;
        short hostHigh;
        long lastHostActiveMs = Long.MIN_VALUE;

        short steamLow;
        short steamHigh;
        long lastSteamActiveMs = Long.MIN_VALUE;

        short authoredFallbackLow;
        short authoredFallbackHigh;
        long authoredFallbackExpiresMs = Long.MIN_VALUE;

        boolean hardwareWaveformActive;
    }

    private final Map<Short, SlotState> slots = new HashMap<>();
    private short audioLow;
    private short audioHigh;
    private boolean deviceHostActive;
    private long lastDeviceHostActiveMs = Long.MIN_VALUE;

    private SlotState slot(short controllerNumber) {
        SlotState s = slots.get(controllerNumber);
        if (s == null) {
            s = new SlotState();
            slots.put(controllerNumber, s);
        }
        return s;
    }

    /** Records an incoming host standard rumble update for a controller slot. */
    public void setHostRumble(short controllerNumber, short low, short high, long nowMs) {
        SlotState s = slot(controllerNumber);
        boolean wasActive = s.hostLow != 0 || s.hostHigh != 0;
        s.hostLow = low;
        s.hostHigh = high;
        if (low != 0 || high != 0 || wasActive) {
            s.lastHostActiveMs = nowMs;
        }
    }

    /** Records synthesized Steam haptic ({@code 0x5504}) motor output for a non-SC26 controller slot. */
    public void setSteamHaptics(short controllerNumber, short low, short high, long nowMs) {
        SlotState s = slot(controllerNumber);
        boolean wasActive = s.steamLow != 0 || s.steamHigh != 0;
        s.steamLow = low;
        s.steamHigh = high;
        if (low != 0 || high != 0 || wasActive) {
            s.lastSteamActiveMs = nowMs;
        }
    }

    /** Clears synthesized Steam haptic state across all slots. */
    public void clearSteamHaptics() {
        for (SlotState s : slots.values()) {
            s.steamLow = 0;
            s.steamHigh = 0;
            s.lastSteamActiveMs = Long.MIN_VALUE;
        }
    }

    /** Records whether the host is actively routing rumble to the Android device vibrator. */
    public void setDeviceHostRumble(boolean active, long nowMs) {
        boolean wasActive = deviceHostActive;
        deviceHostActive = active;
        if (active || wasActive) {
            lastDeviceHostActiveMs = nowMs;
        }
    }

    /** Returns true when real host rumble owns the device vibrator or is within its cooldown window. */
    public boolean isDeviceVibratorBlockedByHost(long nowMs) {
        if (deviceHostActive) {
            return true;
        }
        return lastDeviceHostActiveMs != Long.MIN_VALUE
                && (nowMs - lastDeviceHostActiveMs) >= 0L
                && (nowMs - lastDeviceHostActiveMs) < AUTHORED_COOLDOWN_MS;
    }

    /** Records whether a hardware waveform sink (DualSense / Kishi) is actively playing on a slot. */
    public void setHardwareWaveformActive(short controllerNumber, boolean active) {
        slot(controllerNumber).hardwareWaveformActive = active;
    }

    /** Updates the authored waveform-to-rumble fallback motor targets for a controller slot. */
    public void setAuthoredFallback(short controllerNumber, short low, short high, long nowMs) {
        SlotState s = slot(controllerNumber);
        s.authoredFallbackLow = low;
        s.authoredFallbackHigh = high;
        if (low != 0 || high != 0) {
            s.authoredFallbackExpiresMs = nowMs + AUTHORED_FALLBACK_EXPIRY_MS;
        } else {
            s.authoredFallbackExpiresMs = Long.MIN_VALUE;
        }
    }

    /** Clears authored fallback on any slot whose expiry deadline has elapsed, returning true if changed. */
    public boolean expireAuthoredFallbacks(long nowMs) {
        boolean expiredAny = false;
        for (SlotState s : slots.values()) {
            if ((s.authoredFallbackLow != 0 || s.authoredFallbackHigh != 0)
                    && s.authoredFallbackExpiresMs != Long.MIN_VALUE
                    && nowMs >= s.authoredFallbackExpiresMs) {
                s.authoredFallbackLow = 0;
                s.authoredFallbackHigh = 0;
                s.authoredFallbackExpiresMs = Long.MIN_VALUE;
                expiredAny = true;
            }
        }
        return expiredAny;
    }

    /** Updates the client-side audio-to-haptics motor request. */
    public void setAudioHaptics(short low, short high) {
        audioLow = low;
        audioHigh = high;
    }

    /** Resolves the effective motor target and winning source for a controller slot at {@code nowMs}. */
    public ResolvedRumble resolve(short controllerNumber, long nowMs) {
        SlotState s = slots.get(controllerNumber);
        if (s != null) {
            if (s.hostLow != 0 || s.hostHigh != 0) {
                return new ResolvedRumble(s.hostLow, s.hostHigh, Source.HOST);
            }
            if (s.steamLow != 0 || s.steamHigh != 0) {
                return new ResolvedRumble(s.steamLow, s.steamHigh, Source.STEAM_HAPTICS);
            }
            if (s.hardwareWaveformActive) {
                return new ResolvedRumble((short) 0, (short) 0, Source.HARDWARE_WAVEFORM);
            }
            if ((s.authoredFallbackLow != 0 || s.authoredFallbackHigh != 0)
                    && s.authoredFallbackExpiresMs != Long.MIN_VALUE
                    && nowMs < s.authoredFallbackExpiresMs) {
                return new ResolvedRumble(
                        s.authoredFallbackLow, s.authoredFallbackHigh, Source.AUTHORED_FALLBACK);
            }
            if (inCooldown(s.lastHostActiveMs, nowMs) || inCooldown(s.lastSteamActiveMs, nowMs)) {
                return new ResolvedRumble((short) 0, (short) 0, Source.COOLDOWN);
            }
        }
        if (audioLow != 0 || audioHigh != 0) {
            return new ResolvedRumble(audioLow, audioHigh, Source.AUDIO_HAPTICS);
        }
        return new ResolvedRumble((short) 0, (short) 0, Source.NONE);
    }

    private static boolean inCooldown(long lastActiveMs, long nowMs) {
        return lastActiveMs != Long.MIN_VALUE
                && (nowMs - lastActiveMs) >= 0L
                && (nowMs - lastActiveMs) < AUTHORED_COOLDOWN_MS;
    }

    /** Clears secondary (audio-to-haptics + fallback + Steam haptics) state across all slots. */
    public void clearSecondary() {
        audioLow = 0;
        audioHigh = 0;
        for (SlotState s : slots.values()) {
            s.steamLow = 0;
            s.steamHigh = 0;
            s.lastSteamActiveMs = Long.MIN_VALUE;
            s.authoredFallbackLow = 0;
            s.authoredFallbackHigh = 0;
            s.authoredFallbackExpiresMs = Long.MIN_VALUE;
            s.hardwareWaveformActive = false;
        }
    }

    /** Clears host and secondary state for a single released controller slot. */
    public void resetSlot(short controllerNumber) {
        slots.remove(controllerNumber);
    }

    /** Clears all host and secondary state across all slots. */
    public void clearAll() {
        slots.clear();
        audioLow = 0;
        audioHigh = 0;
        deviceHostActive = false;
        lastDeviceHostActiveMs = Long.MIN_VALUE;
    }
}

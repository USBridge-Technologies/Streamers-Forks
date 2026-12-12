package com.limelight.binding.input;

import android.annotation.TargetApi;
import android.media.AudioAttributes;
import android.os.Build;
import android.os.CombinedVibration;
import android.os.SystemClock;
import android.os.VibrationAttributes;
import android.os.VibrationEffect;
import android.os.Vibrator;
import android.os.VibratorManager;

import com.limelight.binding.input.driver.AbstractController;
import com.limelight.binding.input.haptics.SteamHapticsDecoder;
import com.limelight.binding.input.haptics.UsbRumbleSink;
import com.limelight.nvstream.jni.NightjarInputJni;
import com.limelight.preferences.PreferenceConfiguration;

import java.util.HashMap;
import java.util.HashSet;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Routes motor and trigger rumble requests from the host to Android {@link VibratorManager} /
 * {@link Vibrator} motors, NVIDIA SHIELD controllers, USB drivers, and phone-vibrator fallback
 * with focus pause/resume handling for {@link ControllerHandler}.
 */
final class ControllerRumbleRouter {
    /** SC26 both-pads-off command (0x82, side=2, cmd=0, gain=0) sent to active native SC26 pads on focus pause. */
    private static final byte[] STEAM_HAPTIC_BOTH_OFF = new byte[] {(byte) 0x82, 2, 0, 0};

    private static final class SteamMotorHold {
        short leftMag;
        long leftUntilMs = Long.MIN_VALUE;
        short rightMag;
        long rightUntilMs = Long.MIN_VALUE;

        void apply(int sides, short low, short high, int holdMs, long nowMs) {
            if ((sides & SteamHapticsDecoder.SIDE_LEFT) != 0) {
                if (low == 0 || holdMs <= 0) {
                    leftMag = 0;
                    leftUntilMs = Long.MIN_VALUE;
                } else {
                    leftMag = low;
                    leftUntilMs = nowMs + holdMs;
                }
            }
            if ((sides & SteamHapticsDecoder.SIDE_RIGHT) != 0) {
                if (high == 0 || holdMs <= 0) {
                    rightMag = 0;
                    rightUntilMs = Long.MIN_VALUE;
                } else {
                    rightMag = high;
                    rightUntilMs = nowMs + holdMs;
                }
            }
        }

        short lowAt(long nowMs) {
            if (leftMag != 0 && leftUntilMs != Long.MIN_VALUE && nowMs < leftUntilMs) {
                return leftMag;
            }
            leftMag = 0;
            leftUntilMs = Long.MIN_VALUE;
            return 0;
        }

        short highAt(long nowMs) {
            if (rightMag != 0 && rightUntilMs != Long.MIN_VALUE && nowMs < rightUntilMs) {
                return rightMag;
            }
            rightMag = 0;
            rightUntilMs = Long.MIN_VALUE;
            return 0;
        }

        long nextDeadline() {
            long min = Long.MAX_VALUE;
            if (leftMag != 0 && leftUntilMs != Long.MIN_VALUE) {
                min = Math.min(min, leftUntilMs);
            }
            if (rightMag != 0 && rightUntilMs != Long.MIN_VALUE) {
                min = Math.min(min, rightUntilMs);
            }
            return min;
        }
    }

    private final ControllerHandler handler;
    private final int[] rumblePauseOut = new int[81];
    private final int[] rumbleAmpOut = new int[4];
    private final long[] rumbleSingleOut = new long[3];
    private final int[] steamDecodeOut = new int[SteamHapticsDecoder.OUT_LEN];
    // Under handler.rumbleLock: while the stream has no focus the motors stay off, and the host's latest
    // levels per controller number ({low, high, left trigger, right trigger}) come back with focus.
    private boolean rumblePaused;
    // Under handler.rumbleLock: arbitrates host rumble, Steam haptics, hardware waveforms, authored fallback, and audio-to-haptics.
    final RumblePriorityTracker priority = new RumblePriorityTracker();
    private final Map<Short, Long> lastSecondarySent = new HashMap<>();
    private final Map<Short, SteamMotorHold> steamSlotMotors = new HashMap<>();
    private final Set<Short> steamNativeActiveSlots = new HashSet<>();
    private boolean standardDeviceRumbleActive;
    private boolean steamDeviceActive;
    private boolean steamDeviceContinuous;
    private long steamDeviceUntilMs = Long.MIN_VALUE;
    private Vibrator cachedPrimitiveVibrator;
    private boolean supportsLowTickPrimitive;
    private boolean supportsTickPrimitive;
    private boolean supportsClickPrimitive;
    private final Runnable expireSteamHapticsRunnable = () -> expireSteamHaptics(SystemClock.uptimeMillis());

    ControllerRumbleRouter(ControllerHandler handler) {
        this.handler = handler;
    }

    /**
     * Without focus the pads and the phone stop vibrating instead of running on until the game sends
     * a zero; with focus back the host's latest levels play again.
     */
    void pauseRumble(boolean paused) {
        synchronized (handler.rumbleLock) {
            int count = NightjarInputJni.rumbleSetPaused(handler.rumbleStateHandle, paused, handler.stopped, rumblePauseOut);
            int kind = rumblePauseOut[0];
            if (kind == 0) {
                return;
            }
            rumblePaused = paused;
            if (kind == 1) {
                for (ControllerHandler.InputDeviceContext deviceContext : handler.inputDeviceContexts.values()) {
                    deviceContext.cancelMotors();
                }
                for (UsbRumbleSink sink : handler.companionRumbleSinks.values()) {
                    sink.rumble((short) 0, (short) 0);
                }
                handler.backgroundThreadHandler.removeCallbacks(expireSteamHapticsRunnable);
                Set<Short> stoppedUsbSlots = new HashSet<>();
                for (int i = 0; i < count; i++) {
                    short controllerNumber = (short) rumblePauseOut[1 + i];
                    stoppedUsbSlots.add(controllerNumber);
                    List<AbstractController> usbPads = handler.usb.usbPadsOf(controllerNumber);
                    if (usbPads == null || usbPads.isEmpty()) continue;
                    synchronized (handler.usbRumbleLock) {
                        if (handler.stopped) return;
                        for (AbstractController pad : usbPads) {
                            pad.rumble((short) 0, (short) 0);
                            pad.rumbleTriggers((short) 0, (short) 0);
                        }
                    }
                }
                for (short slot : steamSlotMotors.keySet()) {
                    if (stoppedUsbSlots.contains(slot)) continue;
                    List<AbstractController> usbPads = handler.usb.usbPadsOf(slot);
                    if (usbPads == null || usbPads.isEmpty()) continue;
                    synchronized (handler.usbRumbleLock) {
                        if (handler.stopped) return;
                        for (AbstractController pad : usbPads) {
                            if (!pad.supportsNativeSteamHaptic()) {
                                pad.rumble((short) 0, (short) 0);
                            }
                        }
                    }
                }
                for (short slot : steamNativeActiveSlots) {
                    List<AbstractController> usbPads = handler.usb.usbPadsOf(slot);
                    if (usbPads == null || usbPads.isEmpty()) continue;
                    synchronized (handler.usbRumbleLock) {
                        if (handler.stopped) return;
                        for (AbstractController pad : usbPads) {
                            if (pad.supportsNativeSteamHaptic()) {
                                pad.steamHaptic(STEAM_HAPTIC_BOTH_OFF);
                            }
                        }
                    }
                }
                steamSlotMotors.clear();
                steamNativeActiveSlots.clear();
                priority.clearSteamHaptics();
                standardDeviceRumbleActive = false;
                steamDeviceActive = false;
                steamDeviceContinuous = false;
                steamDeviceUntilMs = Long.MIN_VALUE;
                priority.setDeviceHostRumble(false, SystemClock.uptimeMillis());
                if (handler.deviceVibrator != null) {
                    handler.deviceVibrator.cancel();
                }
                lastSecondarySent.clear();
            }
            else if (kind == 2) {
                for (int i = 0; i < count; i++) {
                    int base = 1 + i * 5;
                    short slot = (short) rumblePauseOut[base];
                    short low = (short) rumblePauseOut[base + 1];
                    short high = (short) rumblePauseOut[base + 2];
                    short lt = (short) rumblePauseOut[base + 3];
                    short rt = (short) rumblePauseOut[base + 4];
                    if (low != 0 || high != 0) rumble(slot, low, high);
                    if (lt != 0 || rt != 0) rumbleTriggers(slot, lt, rt);
                }
            }
        }
    }

    private short[] levelsOf(short controllerNumber) {
        short[] levels = handler.rumbleLevels.get(controllerNumber);
        if (levels == null) {
            levels = new short[4];
            handler.rumbleLevels.put(controllerNumber, levels);
        }
        return levels;
    }

    /** A motor level after the chosen rumble feel. */
    private short feel(short level) {
        return RumblePolicy.shapeMotor(level, handler.rumbleFeel);
    }

    @TargetApi(31)
    static VibrationEffect motorEffect(VibratorManager vm, int vibratorId, int amplitude) {
        Vibrator motor = vm.getVibrator(vibratorId);
        int effectiveAmplitude = (motor != null && motor.hasAmplitudeControl())
                ? amplitude
                : VibrationEffect.DEFAULT_AMPLITUDE;
        return VibrationEffect.createOneShot(60000, effectiveAmplitude);
    }

    @TargetApi(31)
    static VibrationAttributes rumbleVibrationAttributes() {
        VibrationAttributes.Builder builder = new VibrationAttributes.Builder();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            // USAGE_MEDIA is Android 13+'s usage for game/media rumble (bypasses Touch Feedback
            // toggles; USAGE_HARDWARE_FEEDBACK is reserved for physical buttons/sensors and can
            // be suppressed by hardware-feedback policies on Android TV).
            builder.setUsage(VibrationAttributes.USAGE_MEDIA);
        }
        return builder.build();
    }

    @TargetApi(31)
    private void rumbleDualVibrators(VibratorManager vm, short lowFreqMotor, short highFreqMotor) {
        int[] vibratorIds = vm.getVibratorIds();
        if (vibratorIds == null || vibratorIds.length == 0) {
            vm.cancel();
            return;
        }
        if (vibratorIds.length == 1) {
            int simulatedAmplitude = NightjarInputJni.rumblePlanSingle(
                    lowFreqMotor, highFreqMotor, handler.rumbleFeel.ordinal(), 100, rumbleSingleOut);
            if (simulatedAmplitude == 0) {
                vm.cancel();
                return;
            }
            CombinedVibration.ParallelCombination combo = CombinedVibration.startParallel();
            combo.addVibrator(vibratorIds[0], motorEffect(vm, vibratorIds[0], simulatedAmplitude));
            vm.vibrate(combo.combine(), rumbleVibrationAttributes());
            return;
        }
        if (!NightjarInputJni.rumblePlanDual(lowFreqMotor, highFreqMotor, handler.rumbleFeel.ordinal(), rumbleAmpOut)) {
            vm.cancel();
            return;
        }
        CombinedVibration.ParallelCombination combo = CombinedVibration.startParallel();
        int count = Math.min(vibratorIds.length, 2);
        boolean added = false;
        for (int i = 0; i < count; i++) {
            if (rumbleAmpOut[i] != 0) {
                combo.addVibrator(vibratorIds[i], motorEffect(vm, vibratorIds[i], rumbleAmpOut[i]));
                added = true;
            }
        }
        if (!added) {
            vm.cancel();
            return;
        }
        vm.vibrate(combo.combine(), rumbleVibrationAttributes());
    }

    @TargetApi(31)
    private void rumbleQuadVibrators(VibratorManager vm, short lowFreqMotor, short highFreqMotor, short leftTrigger, short rightTrigger) {
        if (!NightjarInputJni.rumblePlanQuad(lowFreqMotor, highFreqMotor, leftTrigger, rightTrigger, handler.rumbleFeel.ordinal(), rumbleAmpOut)) {
            vm.cancel();
            return;
        }

        int[] vibratorIds = vm.getVibratorIds();
        if (vibratorIds == null || vibratorIds.length == 0) {
            vm.cancel();
            return;
        }
        CombinedVibration.ParallelCombination combo = CombinedVibration.startParallel();
        int count = Math.min(vibratorIds.length, rumbleAmpOut.length);
        boolean added = false;
        for (int i = 0; i < count; i++) {
            if (rumbleAmpOut[i] != 0) {
                combo.addVibrator(vibratorIds[i], motorEffect(vm, vibratorIds[i], rumbleAmpOut[i]));
                added = true;
            }
        }
        if (!added) {
            vm.cancel();
            return;
        }
        vm.vibrate(combo.combine(), rumbleVibrationAttributes());
    }

    private void rumbleSingleVibrator(Vibrator vibrator, short lowFreqMotor, short highFreqMotor) {
        int simulatedAmplitude = NightjarInputJni.rumblePlanSingle(
                lowFreqMotor, highFreqMotor, handler.rumbleFeel.ordinal(), 100, rumbleSingleOut);
        vibrateSinglePlan(vibrator, simulatedAmplitude, rumbleSingleOut[0], rumbleSingleOut[1]);
    }

    private void vibrateSinglePlan(Vibrator vibrator, int simulatedAmplitude, long onTime, long offTime) {
        if (simulatedAmplitude == 0) {
            vibrator.cancel();
            return;
        }

        // Attempt to use amplitude-based control if we're on Oreo and the device
        // supports amplitude-based vibration control.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            if (vibrator.hasAmplitudeControl()) {
                VibrationEffect effect = VibrationEffect.createOneShot(60000, simulatedAmplitude);
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    vibrator.vibrate(effect, rumbleVibrationAttributes());
                }
                else {
                    AudioAttributes audioAttributes = new AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_GAME)
                            .build();
                    vibrator.vibrate(effect, audioAttributes);
                }
                return;
            }
        }

        // If we reach this point, we don't have amplitude controls available, so
        // we must emulate it by PWMing the vibration. Ick.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            vibrator.vibrate(VibrationEffect.createWaveform(new long[]{0, onTime, offTime}, 0), rumbleVibrationAttributes());
        }
        else {
            AudioAttributes audioAttributes = new AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .build();
            vibrator.vibrate(new long[]{0, onTime, offTime}, 0, audioAttributes);
        }
    }

    void handleRumble(short controllerNumber, short lowFreqMotor, short highFreqMotor) {
        synchronized (handler.rumbleLock) {
            rumble(controllerNumber, lowFreqMotor, highFreqMotor);
        }
    }

    private void rumble(short controllerNumber, short lowFreqMotor, short highFreqMotor) {
        boolean foundMatchingDevice = false;
        boolean vibrated = false;

        int state = NightjarInputJni.rumbleRecordMotor(
                handler.rumbleStateHandle, controllerNumber, lowFreqMotor, highFreqMotor, handler.stopped);
        if ((state & 1) == 0) {
            return;
        }
        boolean active = (state & 2) != 0;
        short[] levels = levelsOf(controllerNumber);
        levels[0] = lowFreqMotor;
        levels[1] = highFreqMotor;
        long nowMs = SystemClock.uptimeMillis();
        priority.setHostRumble(controllerNumber, lowFreqMotor, highFreqMotor, nowMs);
        lastSecondarySent.remove(controllerNumber);

        for (ControllerHandler.InputDeviceContext deviceContext : handler.inputDeviceContexts.values()) {

            if (deviceContext.assignedControllerNumber && deviceContext.controllerNumber == controllerNumber) {
                foundMatchingDevice = true;

                // Also while rumble is paused: a trigger update right after it resumes re-sends both
                // motor levels, and must not bring back the ones from before the pause.
                deviceContext.lowFreqMotor = lowFreqMotor;
                deviceContext.highFreqMotor = highFreqMotor;
                if (!active) continue;

                if (applyInputDeviceRumble(deviceContext)) {
                    vibrated = true;
                }
            }
        }
        if (!active) return;

        List<AbstractController> usbPads = handler.usb.usbPadsOf(controllerNumber);
        if (usbPads == null) {
            return;
        }
        if (!usbPads.isEmpty()) {
            foundMatchingDevice = vibrated = true;
            synchronized (handler.usbRumbleLock) {
                if (handler.stopped) {
                    return;
                }
                for (AbstractController pad : usbPads) {
                    pad.rumble(feel(lowFreqMotor), feel(highFreqMotor));
                }
            }
        }

        int route = NightjarInputJni.rumbleDeviceVibratorRoute(
                handler.rumbleStateHandle, controllerNumber, lowFreqMotor, highFreqMotor,
                foundMatchingDevice, vibrated, handler.prefConfig.onscreenController,
                handler.prefConfig.onlyL3R3, handler.prefConfig.vibrateOsc,
                handler.prefConfig.vibrateFallbackToDevice, handler.prefConfig.vibrateFallbackToDeviceStrength,
                rumbleSingleOut);
        if (route == 1) {
            standardDeviceRumbleActive = rumbleSingleOut[0] != 0;
            priority.setDeviceHostRumble(standardDeviceRumbleActive || steamDeviceActive, nowMs);
            if (handler.deviceVibrator != null && (rumbleSingleOut[0] != 0 || !steamDeviceActive)) {
                vibrateSinglePlan(handler.deviceVibrator, (int) rumbleSingleOut[0], rumbleSingleOut[1], rumbleSingleOut[2]);
            }
            if (handler.stopped && handler.deviceVibrator != null) handler.deviceVibrator.cancel();
        }
        else if (route == 2) {
            handler.deviceVibratorForPlayerOne = true;
            standardDeviceRumbleActive = rumbleSingleOut[0] != 0;
            priority.setDeviceHostRumble(standardDeviceRumbleActive || steamDeviceActive, nowMs);
            if (handler.deviceVibrator != null && (rumbleSingleOut[0] != 0 || !steamDeviceActive)) {
                vibrateSinglePlan(handler.deviceVibrator, (int) rumbleSingleOut[0], rumbleSingleOut[1], rumbleSingleOut[2]);
            }
            if (handler.stopped && handler.deviceVibrator != null) handler.deviceVibrator.cancel();
        }
        if (lowFreqMotor == 0 && highFreqMotor == 0) {
            RumblePriorityTracker.ResolvedRumble fallback = priority.resolve(controllerNumber, nowMs);
            if (fallback.source == RumblePriorityTracker.Source.STEAM_HAPTICS
                    || fallback.source == RumblePriorityTracker.Source.AUTHORED_FALLBACK) {
                applySecondaryToSlotLocked(controllerNumber, fallback.low, fallback.high);
            }
        }
    }

    /** Routes raw Steam Controller {@code 0x5504} haptics according to {@code list_steam_haptics_target}. */
    void handleSteamHaptic(short controllerNumber, byte[] report) {
        handleSteamHaptic(controllerNumber, report, SystemClock.uptimeMillis());
    }

    /** Deterministic-clock overload of {@link #handleSteamHaptic(short, byte[])} for unit tests. */
    void handleSteamHaptic(short controllerNumber, byte[] report, long nowMs) {
        if (handler.stopped || !handler.rumbleAllowed || report == null || report.length == 0) {
            return;
        }
        String target = PreferenceConfiguration.normalizeSteamHapticsTarget(handler.prefConfig.steamHapticsTarget);
        boolean targetsController = !PreferenceConfiguration.STEAM_HAPTICS_TARGET_DEVICE.equals(target);
        boolean targetsDevice = !PreferenceConfiguration.STEAM_HAPTICS_TARGET_CONTROLLER.equals(target);

        synchronized (handler.rumbleLock) {
            if (handler.stopped || rumblePaused || !handler.rumbleAllowed) {
                return;
            }
            List<AbstractController> usbPads = handler.usb.usbPadsOf(controllerNumber);
            if (usbPads == null) {
                return;
            }
            boolean hasNativeSc26 = false;
            for (AbstractController pad : usbPads) {
                if (pad.supportsNativeSteamHaptic()) {
                    hasNativeSc26 = true;
                    if (targetsController) {
                        pad.steamHaptic(report);
                        steamNativeActiveSlots.add(controllerNumber);
                    }
                }
            }

            boolean synthesizeForController = targetsController
                    && !hasNativeSc26
                    && hasNonSc26RumbleControllerLocked(controllerNumber, usbPads);
            if (!targetsDevice && !synthesizeForController) {
                return;
            }

            int kind = SteamHapticsDecoder.decode(report, steamDecodeOut);
            if (kind == SteamHapticsDecoder.KIND_IGNORE) {
                return;
            }
            int sides = steamDecodeOut[SteamHapticsDecoder.IDX_SIDES];
            short low = (short) steamDecodeOut[SteamHapticsDecoder.IDX_LOW];
            short high = (short) steamDecodeOut[SteamHapticsDecoder.IDX_HIGH];
            int motorHoldMs = steamDecodeOut[SteamHapticsDecoder.IDX_MOTOR_HOLD_MS];
            int deviceAmp = steamDecodeOut[SteamHapticsDecoder.IDX_DEVICE_AMPLITUDE];
            int deviceDurationMs = steamDecodeOut[SteamHapticsDecoder.IDX_DEVICE_DURATION_MS];

            if (synthesizeForController) {
                SteamMotorHold hold = steamSlotMotors.get(controllerNumber);
                if (hold == null) {
                    hold = new SteamMotorHold();
                    steamSlotMotors.put(controllerNumber, hold);
                }
                hold.apply(sides, low, high, motorHoldMs, nowMs);
                short effLow = hold.lowAt(nowMs);
                short effHigh = hold.highAt(nowMs);
                if (effLow == 0 && effHigh == 0) {
                    steamSlotMotors.remove(controllerNumber);
                }
                priority.setSteamHaptics(controllerNumber, effLow, effHigh, nowMs);
                RumblePriorityTracker.ResolvedRumble resolved = priority.resolve(controllerNumber, nowMs);
                if (resolved.source != RumblePriorityTracker.Source.HOST) {
                    applySecondaryToSlotLocked(controllerNumber, resolved.low, resolved.high);
                }
            }

            if (targetsDevice) {
                applySteamDeviceHapticLocked(kind, deviceAmp, deviceDurationMs, nowMs);
            }

            rescheduleSteamHapticsExpiryLocked(nowMs);
        }
    }

    /** Expires elapsed Steam haptic motor and device holds, stopping motors cleanly. */
    void expireSteamHaptics(long nowMs) {
        synchronized (handler.rumbleLock) {
            if (handler.stopped || rumblePaused) {
                return;
            }
            if (!steamSlotMotors.isEmpty()) {
                Iterator<Map.Entry<Short, SteamMotorHold>> it = steamSlotMotors.entrySet().iterator();
                while (it.hasNext()) {
                    Map.Entry<Short, SteamMotorHold> entry = it.next();
                    short slot = entry.getKey();
                    SteamMotorHold hold = entry.getValue();
                    short effLow = hold.lowAt(nowMs);
                    short effHigh = hold.highAt(nowMs);
                    if (effLow == 0 && effHigh == 0) {
                        it.remove();
                    }
                    priority.setSteamHaptics(slot, effLow, effHigh, nowMs);
                    RumblePriorityTracker.ResolvedRumble resolved = priority.resolve(slot, nowMs);
                    if (resolved.source != RumblePriorityTracker.Source.HOST) {
                        applySecondaryToSlotLocked(slot, resolved.low, resolved.high);
                    }
                }
            }
            if (steamDeviceActive && steamDeviceUntilMs != Long.MIN_VALUE && nowMs >= steamDeviceUntilMs) {
                boolean wasContinuous = steamDeviceContinuous;
                steamDeviceActive = false;
                steamDeviceContinuous = false;
                steamDeviceUntilMs = Long.MIN_VALUE;
                priority.setDeviceHostRumble(standardDeviceRumbleActive, nowMs);
                if (wasContinuous && !standardDeviceRumbleActive && handler.deviceVibrator != null) {
                    handler.deviceVibrator.cancel();
                }
            }
            rescheduleSteamHapticsExpiryLocked(nowMs);
        }
    }

    /** Removes any scheduled Steam haptic expiry callback without blocking on {@code rumbleLock}. */
    void cancelPendingSteamHaptics() {
        handler.backgroundThreadHandler.removeCallbacks(expireSteamHapticsRunnable);
    }

    private boolean hasNonSc26RumbleControllerLocked(short controllerNumber, List<AbstractController> usbPads) {
        if (handler.companionRumbleSinks.containsKey(controllerNumber)) {
            return true;
        }
        for (ControllerHandler.InputDeviceContext ctx : handler.inputDeviceContexts.values()) {
            if (ctx.assignedControllerNumber && ctx.controllerNumber == controllerNumber && hasInputDeviceMotor(ctx)) {
                return true;
            }
        }
        for (AbstractController pad : usbPads) {
            if (!pad.supportsNativeSteamHaptic()) {
                return true;
            }
        }
        return false;
    }

    private void applySteamDeviceHapticLocked(int kind, int amplitude, int durationMs, long nowMs) {
        Vibrator vibrator = handler.deviceVibrator;
        if (vibrator == null || !vibrator.hasVibrator()) {
            return;
        }
        if (kind == SteamHapticsDecoder.KIND_STOP) {
            boolean wasActive = steamDeviceActive;
            steamDeviceActive = false;
            steamDeviceContinuous = false;
            steamDeviceUntilMs = Long.MIN_VALUE;
            if (wasActive) {
                priority.setDeviceHostRumble(standardDeviceRumbleActive, nowMs);
                if (!standardDeviceRumbleActive) {
                    vibrator.cancel();
                }
            }
            return;
        }
        int shapedAmp = RumblePolicy.shapeAmplitude(amplitude, handler.rumbleFeel);
        if (shapedAmp <= 0 || standardDeviceRumbleActive) {
            return;
        }
        long clampedDurationMs = Math.max(1L, durationMs);
        boolean continuous = kind == SteamHapticsDecoder.KIND_CONTINUOUS;
        steamDeviceActive = true;
        steamDeviceContinuous = continuous;
        steamDeviceUntilMs = nowMs + clampedDurationMs;
        priority.setDeviceHostRumble(true, nowMs);

        if (kind == SteamHapticsDecoder.KIND_TICK || kind == SteamHapticsDecoder.KIND_CLICK) {
            vibrateDeviceSteamPulse(vibrator, kind, shapedAmp, clampedDurationMs);
        } else if (kind == SteamHapticsDecoder.KIND_PULSE) {
            vibrateDeviceSteamOneShot(vibrator, shapedAmp, clampedDurationMs);
        } else {
            vibrateDeviceSteamContinuous(vibrator, shapedAmp, clampedDurationMs);
        }
        if (handler.stopped) {
            vibrator.cancel();
        }
    }

    private void refreshDevicePrimitives(Vibrator vibrator) {
        if (vibrator == cachedPrimitiveVibrator) {
            return;
        }
        cachedPrimitiveVibrator = vibrator;
        supportsLowTickPrimitive = false;
        supportsTickPrimitive = false;
        supportsClickPrimitive = false;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            supportsTickPrimitive = safeSupportsPrimitive(vibrator, VibrationEffect.Composition.PRIMITIVE_TICK);
            supportsClickPrimitive = safeSupportsPrimitive(vibrator, VibrationEffect.Composition.PRIMITIVE_CLICK);
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            supportsLowTickPrimitive = safeSupportsPrimitive(vibrator, VibrationEffect.Composition.PRIMITIVE_LOW_TICK);
        }
    }

    @TargetApi(30)
    private static boolean safeSupportsPrimitive(Vibrator vibrator, int primitiveId) {
        try {
            return vibrator.areAllPrimitivesSupported(primitiveId);
        } catch (RuntimeException ignored) {
            return false;
        }
    }

    private void vibrateDeviceSteamPulse(Vibrator vibrator, int kind, int amplitude, long fallbackDurationMs) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            refreshDevicePrimitives(vibrator);
            int primitive = -1;
            if (kind == SteamHapticsDecoder.KIND_TICK) {
                if (supportsLowTickPrimitive && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    primitive = VibrationEffect.Composition.PRIMITIVE_LOW_TICK;
                } else if (supportsTickPrimitive) {
                    primitive = VibrationEffect.Composition.PRIMITIVE_TICK;
                }
            } else if (kind == SteamHapticsDecoder.KIND_CLICK && supportsClickPrimitive) {
                primitive = VibrationEffect.Composition.PRIMITIVE_CLICK;
            }
            if (primitive != -1) {
                float scale = Math.max(0.05f, Math.min(1.0f, amplitude / 255.0f));
                VibrationEffect effect = VibrationEffect.startComposition()
                        .addPrimitive(primitive, scale)
                        .compose();
                vibrateWithRumbleAttributes(vibrator, effect);
                return;
            }
        }
        vibrateDeviceSteamOneShot(vibrator, amplitude, fallbackDurationMs);
    }

    @SuppressWarnings("deprecation")
    private void vibrateDeviceSteamOneShot(Vibrator vibrator, int amplitude, long durationMs) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            int amp = vibrator.hasAmplitudeControl() ? amplitude : VibrationEffect.DEFAULT_AMPLITUDE;
            vibrateWithRumbleAttributes(vibrator, VibrationEffect.createOneShot(durationMs, amp));
            return;
        }
        AudioAttributes audioAttributes = new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_GAME)
                .build();
        vibrator.vibrate(durationMs, audioAttributes);
    }

    @SuppressWarnings("deprecation")
    private void vibrateDeviceSteamContinuous(Vibrator vibrator, int amplitude, long holdMs) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            if (vibrator.hasAmplitudeControl()) {
                vibrateWithRumbleAttributes(vibrator, VibrationEffect.createOneShot(holdMs, amplitude));
                return;
            }
            long[] pwm = RumblePolicy.pwmTimings(amplitude, handler.rumbleFeel);
            if (pwm[0] > 0) {
                vibrateWithRumbleAttributes(vibrator, VibrationEffect.createWaveform(new long[]{0, pwm[0], pwm[1]}, 0));
            } else {
                vibrateWithRumbleAttributes(vibrator, VibrationEffect.createOneShot(holdMs, VibrationEffect.DEFAULT_AMPLITUDE));
            }
            return;
        }
        AudioAttributes audioAttributes = new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_GAME)
                .build();
        vibrator.vibrate(holdMs, audioAttributes);
    }

    @TargetApi(26)
    @SuppressWarnings("deprecation")
    private static void vibrateWithRumbleAttributes(Vibrator vibrator, VibrationEffect effect) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            vibrator.vibrate(effect, rumbleVibrationAttributes());
        } else {
            AudioAttributes audioAttributes = new AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .build();
            vibrator.vibrate(effect, audioAttributes);
        }
    }

    private void rescheduleSteamHapticsExpiryLocked(long nowMs) {
        handler.backgroundThreadHandler.removeCallbacks(expireSteamHapticsRunnable);
        long nextDeadline = Long.MAX_VALUE;
        for (SteamMotorHold hold : steamSlotMotors.values()) {
            nextDeadline = Math.min(nextDeadline, hold.nextDeadline());
        }
        if (steamDeviceActive && steamDeviceUntilMs != Long.MIN_VALUE) {
            nextDeadline = Math.min(nextDeadline, steamDeviceUntilMs);
        }
        if (nextDeadline != Long.MAX_VALUE) {
            if (nextDeadline <= nowMs) {
                handler.backgroundThreadHandler.post(expireSteamHapticsRunnable);
            } else {
                handler.backgroundThreadHandler.postDelayed(expireSteamHapticsRunnable, nextDeadline - nowMs);
            }
        }
    }

    /** Routes authored waveform-to-rumble fallback onto a controller slot unless host/hardware waveform owns it. */
    void submitAuthoredFallbackRumble(short controllerNumber, short low, short high, long nowMs) {
        synchronized (handler.rumbleLock) {
            if (handler.stopped || rumblePaused || !handler.rumbleAllowed) {
                return;
            }
            priority.setAuthoredFallback(controllerNumber, low, high, nowMs);
            RumblePriorityTracker.ResolvedRumble resolved = priority.resolve(controllerNumber, nowMs);
            if (resolved.source == RumblePriorityTracker.Source.HOST) {
                return;
            }
            applySecondaryToSlotLocked(controllerNumber, resolved.low, resolved.high);
        }
    }

    /** Expires stale authored waveform-to-rumble fallback targets and updates affected slots. */
    void expireAuthoredFallbackRumble(long nowMs) {
        synchronized (handler.rumbleLock) {
            if (handler.stopped || rumblePaused) {
                return;
            }
            if (!priority.expireAuthoredFallbacks(nowMs)) {
                return;
            }
            for (short slot : activeRumbleSlotsLocked()) {
                RumblePriorityTracker.ResolvedRumble resolved = priority.resolve(slot, nowMs);
                if (resolved.source != RumblePriorityTracker.Source.HOST) {
                    applySecondaryToSlotLocked(slot, resolved.low, resolved.high);
                }
            }
        }
    }

    /** Marks whether a hardware waveform sink (DualSense or Kishi) is actively playing on a slot. */
    void setHardwareWaveformActive(short controllerNumber, boolean active, long nowMs) {
        synchronized (handler.rumbleLock) {
            priority.setHardwareWaveformActive(controllerNumber, active);
            if (handler.stopped || rumblePaused) {
                return;
            }
            RumblePriorityTracker.ResolvedRumble resolved = priority.resolve(controllerNumber, nowMs);
            if (resolved.source != RumblePriorityTracker.Source.HOST) {
                applySecondaryToSlotLocked(controllerNumber, resolved.low, resolved.high);
            }
        }
    }

    /** Routes client-side audio-to-haptics rumble across rumble-capable controllers, yielding to authored rumble. */
    void submitAudioHapticsRumble(short low, short high, long nowMs) {
        synchronized (handler.rumbleLock) {
            if (handler.stopped || rumblePaused || !handler.rumbleAllowed) {
                return;
            }
            priority.expireAuthoredFallbacks(nowMs);
            priority.setAudioHaptics(low, high);
            for (short slot : activeRumbleSlotsLocked()) {
                RumblePriorityTracker.ResolvedRumble resolved = priority.resolve(slot, nowMs);
                if (resolved.source == RumblePriorityTracker.Source.HOST) {
                    continue;
                }
                applySecondaryToSlotLocked(slot, resolved.low, resolved.high);
            }
        }
    }

    /** Clears audio-to-haptics rumble on all slots without disturbing active host rumble. */
    void clearAudioHapticsRumble(long nowMs) {
        submitAudioHapticsRumble((short) 0, (short) 0, nowMs);
    }

    /** Clears standard player-one device fallback flag when the player-one slot disconnects. */
    void clearStandardDeviceRumble() {
        synchronized (handler.rumbleLock) {
            standardDeviceRumbleActive = false;
            priority.setDeviceHostRumble(steamDeviceActive, SystemClock.uptimeMillis());
        }
    }

    /** Clears secondary and priority tracking for one released controller slot. */
    void resetSlot(short controllerNumber) {
        synchronized (handler.rumbleLock) {
            steamSlotMotors.remove(controllerNumber);
            steamNativeActiveSlots.remove(controllerNumber);
            priority.resetSlot(controllerNumber);
            lastSecondarySent.remove(controllerNumber);
            rescheduleSteamHapticsExpiryLocked(SystemClock.uptimeMillis());
        }
    }

    /** Clears all secondary rumble bookkeeping (on stream teardown / Quick Suspend). */
    void clearSecondaryState() {
        handler.backgroundThreadHandler.removeCallbacks(expireSteamHapticsRunnable);
        synchronized (handler.rumbleLock) {
            boolean wasSteamDevice = steamDeviceActive;
            steamSlotMotors.clear();
            steamNativeActiveSlots.clear();
            steamDeviceActive = false;
            steamDeviceContinuous = false;
            steamDeviceUntilMs = Long.MIN_VALUE;
            priority.clearSecondary();
            if (wasSteamDevice) {
                priority.setDeviceHostRumble(standardDeviceRumbleActive, SystemClock.uptimeMillis());
                if (!standardDeviceRumbleActive && handler.deviceVibrator != null) {
                    handler.deviceVibrator.cancel();
                }
            }
            lastSecondarySent.clear();
        }
    }

    boolean isDeviceHostRumbleActive(long nowMs) {
        synchronized (handler.rumbleLock) {
            return priority.isDeviceVibratorBlockedByHost(nowMs);
        }
    }

    boolean hasRumbleCapableController() {
        synchronized (handler.rumbleLock) {
            return !activeRumbleSlotsLocked().isEmpty();
        }
    }

    private Set<Short> activeRumbleSlotsLocked() {
        Set<Short> slots = new HashSet<>();
        for (ControllerHandler.InputDeviceContext ctx : handler.inputDeviceContexts.values()) {
            if (ctx.assignedControllerNumber && hasInputDeviceMotor(ctx)) {
                slots.add(ctx.controllerNumber);
            }
        }
        for (ControllerHandler.UsbDeviceContext ctx : handler.usbDeviceContexts.values()) {
            if (ctx.assignedControllerNumber) {
                slots.add(ctx.controllerNumber);
            }
        }
        return slots;
    }

    private boolean hasInputDeviceMotor(ControllerHandler.InputDeviceContext ctx) {
        if (ctx.assignedControllerNumber && handler.companionRumbleSinks.containsKey(ctx.controllerNumber)) {
            return true;
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && ctx.vibratorManager != null) {
            return true;
        }
        return ctx.vibrator != null
                || (ctx.inputDevice != null && handler.sceManager.isRecognizedDevice(ctx.inputDevice));
    }

    private void applySecondaryToSlotLocked(short controllerNumber, short low, short high) {
        long packed = (((long) low & 0xFFFFL) << 16) | ((long) high & 0xFFFFL);
        Long previous = lastSecondarySent.get(controllerNumber);
        long prevVal = previous != null ? previous : 0L;
        if (prevVal == packed) {
            return;
        }
        if (packed == 0L) {
            lastSecondarySent.remove(controllerNumber);
        } else {
            lastSecondarySent.put(controllerNumber, packed);
        }

        boolean droveCompanion = false;
        for (ControllerHandler.InputDeviceContext deviceContext : handler.inputDeviceContexts.values()) {
            if (deviceContext.assignedControllerNumber && deviceContext.controllerNumber == controllerNumber) {
                if (handler.companionRumbleSinks.containsKey(controllerNumber)) {
                    droveCompanion = true;
                }
                applyDirectMotorsToInputDevice(deviceContext, low, high);
            }
        }
        if (!droveCompanion) {
            UsbRumbleSink companion = handler.companionRumbleSinks.get(controllerNumber);
            if (companion != null) {
                companion.rumble(feel(low), feel(high));
                if (handler.stopped) {
                    companion.rumble((short) 0, (short) 0);
                }
            }
        }
        List<AbstractController> usbPads = handler.usb.usbPadsOf(controllerNumber);
        if (usbPads != null && !usbPads.isEmpty()) {
            synchronized (handler.usbRumbleLock) {
                if (handler.stopped) {
                    return;
                }
                for (AbstractController pad : usbPads) {
                    pad.rumble(feel(low), feel(high));
                }
            }
        }
    }

    private void applyDirectMotorsToInputDevice(
            ControllerHandler.InputDeviceContext deviceContext, short low, short high) {
        UsbRumbleSink companion = deviceContext.assignedControllerNumber
                ? handler.companionRumbleSinks.get(deviceContext.controllerNumber)
                : null;
        if (companion != null) {
            companion.rumble(feel(low), feel(high));
            if (handler.stopped) {
                companion.rumble((short) 0, (short) 0);
            }
            return;
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && deviceContext.vibratorManager != null) {
            if (deviceContext.quadVibrators) {
                rumbleQuadVibrators(deviceContext.vibratorManager,
                        low, high, deviceContext.leftTriggerMotor, deviceContext.rightTriggerMotor);
            } else {
                rumbleDualVibrators(deviceContext.vibratorManager, low, high);
            }
        } else if (handler.sceManager.rumble(deviceContext.inputDevice, feel(low), feel(high))) {
            // Driven via SHIELD Controller Extensions.
        } else if (deviceContext.vibrator != null) {
            rumbleSingleVibrator(deviceContext.vibrator, low, high);
        }
        if (handler.stopped) {
            deviceContext.cancelMotors();
        }
    }

    private boolean applyInputDeviceRumble(ControllerHandler.InputDeviceContext deviceContext) {
        UsbRumbleSink companion = deviceContext.assignedControllerNumber
                ? handler.companionRumbleSinks.get(deviceContext.controllerNumber)
                : null;
        if (companion != null) {
            companion.rumble(feel(deviceContext.lowFreqMotor), feel(deviceContext.highFreqMotor));
            if (handler.stopped) {
                companion.rumble((short) 0, (short) 0);
            }
            return true;
        }
        boolean applied = false;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && deviceContext.vibratorManager != null) {
            if (deviceContext.quadVibrators) {
                rumbleQuadVibrators(deviceContext.vibratorManager,
                        deviceContext.lowFreqMotor, deviceContext.highFreqMotor,
                        deviceContext.leftTriggerMotor, deviceContext.rightTriggerMotor);
            }
            else {
                rumbleDualVibrators(deviceContext.vibratorManager,
                        deviceContext.lowFreqMotor, deviceContext.highFreqMotor);
            }
            applied = true;
        }
        else if (handler.sceManager.rumble(deviceContext.inputDevice,
                feel(deviceContext.lowFreqMotor), feel(deviceContext.highFreqMotor))) {
            applied = true;
        }
        else if (deviceContext.vibrator != null) {
            rumbleSingleVibrator(deviceContext.vibrator,
                    deviceContext.lowFreqMotor, deviceContext.highFreqMotor);
            applied = true;
        }
        if (handler.stopped) deviceContext.cancelMotors();
        return applied;
    }

    void reapplyMotors(ControllerHandler.InputDeviceContext deviceContext) {
        if (deviceContext == null) return;
        synchronized (handler.rumbleLock) {
            if (rumblePaused || handler.stopped) return;
            if (deviceContext.lowFreqMotor != 0 || deviceContext.highFreqMotor != 0
                    || (deviceContext.quadVibrators && (deviceContext.leftTriggerMotor != 0 || deviceContext.rightTriggerMotor != 0))) {
                applyInputDeviceRumble(deviceContext);
            }
        }
    }

    void handleRumbleTriggers(short controllerNumber, short leftTrigger, short rightTrigger) {
        synchronized (handler.rumbleLock) {
            rumbleTriggers(controllerNumber, leftTrigger, rightTrigger);
        }
    }

    private void rumbleTriggers(short controllerNumber, short leftTrigger, short rightTrigger) {
        int state = NightjarInputJni.rumbleRecordTriggers(
                handler.rumbleStateHandle, controllerNumber, leftTrigger, rightTrigger, handler.stopped);
        if ((state & 1) == 0) {
            return;
        }
        boolean active = (state & 2) != 0;
        short[] levels = levelsOf(controllerNumber);
        levels[2] = leftTrigger;
        levels[3] = rightTrigger;

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            for (ControllerHandler.InputDeviceContext deviceContext : handler.inputDeviceContexts.values()) {

                if (deviceContext.assignedControllerNumber && deviceContext.controllerNumber == controllerNumber) {
                    deviceContext.leftTriggerMotor = leftTrigger;
                    deviceContext.rightTriggerMotor = rightTrigger;
                    if (!active) continue;

                    if (deviceContext.quadVibrators) {
                        rumbleQuadVibrators(deviceContext.vibratorManager,
                                deviceContext.lowFreqMotor, deviceContext.highFreqMotor,
                                deviceContext.leftTriggerMotor, deviceContext.rightTriggerMotor);
                        if (handler.stopped) deviceContext.cancelMotors();
                    }
                }
            }
        }
        if (!active) {
            return;
        }

        List<AbstractController> usbPads = handler.usb.usbPadsOf(controllerNumber);
        if (usbPads == null || usbPads.isEmpty()) {
            return;
        }
        synchronized (handler.usbRumbleLock) {
            if (handler.stopped) {
                return;
            }
            for (AbstractController pad : usbPads) {
                pad.rumbleTriggers(feel(leftTrigger), feel(rightTrigger));
            }
        }
    }
}

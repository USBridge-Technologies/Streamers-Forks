//! Lock-free, zero-allocation Couch Party Audio mixing and voice ducking on the audio thread.
//!
//! Each stream holds a [`PartyMixer`] (pre-allocated scratch buffer + per-slot read cursors)
//! and shares lock-free [`PartyControls`] atomics with the host's `PartyHub`, plus a shared
//! [`PartyVoiceBus`] holding single-writer/multi-reader circular voice rings for up to
//! [`MAX_SLOTS`] participants.
//!
//! Fast path: when [`PartyControls::is_active`] is `false` (default single-player session),
//! [`PartyMixer::process`] executes one `Relaxed` atomic load and returns immediately without
//! touching a single sample (0.00 ms overhead, bit-identical output).

use core::f32::consts::FRAC_PI_4;
use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU16, AtomicU32, AtomicU64, Ordering};

use rubylight_protocol::party_audio::{
    DUCK_OFF_Q15, MAX_GAME_GAIN_Q15, MAX_PAN_Q15, MIN_DUCK_Q15, MIN_PAN_Q15, UNITY_GAIN_Q15,
};

use super::night;

/// Maximum simultaneous party slots (matches `rubylight_protocol::party_audio::MAX_SLOTS`).
pub const MAX_SLOTS: usize = 8;
/// Nominal 5 ms audio packet size at 48 kHz.
pub const PACKET_FRAMES: usize = 240;
/// Maximum frames handled in one `PartyMixer::process` call (supports 5, 10, 20, and 32 ms packets).
pub const MAX_PACKET_FRAMES: usize = 1536;
/// Power-of-two circular ring capacity per voice slot (4096 samples ~= 85.3 ms at 48 kHz;
/// 8 slots x 4096 x 4 B = 128 KiB total). Large enough that 32 ms Dolby packets (1536 frames)
/// stay well below `VOICE_RING_LEN - frames` and never drop 1/3 of voice samples on overrun.
pub const VOICE_RING_LEN: usize = 4096;
const VOICE_RING_MASK: usize = VOICE_RING_LEN - 1;
/// Maximum simultaneous non-self talkers summed into one stream's voice mix.
pub const MAX_CONCURRENT_TALKERS: usize = 4;
/// Clickless linear gain ramp duration: 10 ms at 48 kHz.
pub const RAMP_FRAMES: usize = 480;
/// Ducking attack time constant (ms).
pub const DUCK_ATTACK_MS: f32 = 15.0;
/// Ducking release time constant (ms).
pub const DUCK_RELEASE_MS: f32 = 250.0;
/// Audio sample rate.
pub const SAMPLE_RATE_HZ: f32 = 48_000.0;
/// RMS threshold above which a voice slot marks itself speaking (~ -46 dBFS).
pub const VAD_RMS_THRESHOLD: f32 = 0.005;

const Q15_SCALE: f32 = 1.0 / 32_768.0;
const PAN_SCALE: f32 = 1.0 / 32_767.0;
/// Max per-sample step for 10 ms clickless gain ramp (1.0 / 480 frames).
const GAIN_STEP_PER_FRAME: f32 = 1.0 / (RAMP_FRAMES as f32);

/// Lock-free single-writer, multi-reader ring buffer for one participant's mono 48 kHz voice.
pub struct PartyVoiceSlot {
    /// Logical slot ID assigned by `PartyHub` (`0` = unassigned).
    slot_id: AtomicU32,
    /// Whether this slot is currently occupied by a live participant.
    occupied: AtomicBool,
    /// Whether this participant has recently sent microphone audio.
    mic_active: AtomicBool,
    /// Voice activity indicator updated by the mic decoder thread.
    speaking: AtomicBool,
    /// Last packet RMS stored as `f32::to_bits()`.
    rms_bits: AtomicU32,
    /// Monotonic total mono samples written into `samples`.
    write_pos: AtomicU64,
    /// Circular sample storage (`f32::to_bits()`), written by one producer and read by N audio threads.
    samples: [AtomicU32; VOICE_RING_LEN],
}

impl Default for PartyVoiceSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl PartyVoiceSlot {
    pub fn new() -> Self {
        Self {
            slot_id: AtomicU32::new(0),
            occupied: AtomicBool::new(false),
            mic_active: AtomicBool::new(false),
            speaking: AtomicBool::new(false),
            rms_bits: AtomicU32::new(0.0f32.to_bits()),
            write_pos: AtomicU64::new(0),
            samples: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
        }
    }

    /// Assigns or clears this slot's logical ID.
    pub fn assign(&self, slot_id: u32) {
        self.slot_id.store(slot_id, Ordering::Release);
        self.occupied.store(slot_id != 0, Ordering::Release);
        if slot_id == 0 {
            self.mic_active.store(false, Ordering::Release);
            self.speaking.store(false, Ordering::Release);
            self.rms_bits.store(0.0f32.to_bits(), Ordering::Release);
        }
    }

    pub fn slot_id(&self) -> u32 {
        self.slot_id.load(Ordering::Acquire)
    }

    pub fn occupied(&self) -> bool {
        self.occupied.load(Ordering::Acquire)
    }

    pub fn mic_active(&self) -> bool {
        self.mic_active.load(Ordering::Relaxed)
    }

    pub fn speaking(&self) -> bool {
        self.speaking.load(Ordering::Relaxed)
    }

    pub fn rms(&self) -> f32 {
        f32::from_bits(self.rms_bits.load(Ordering::Relaxed))
    }

    /// Marks this slot as silent (no recent voice activity). Returns `true` if `speaking`
    /// transitioned from `true` to `false`.
    pub fn set_mic_idle(&self) -> bool {
        let was_speaking = self.speaking.swap(false, Ordering::Release);
        self.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        was_speaking
    }

    pub fn set_mic_inactive(&self) {
        self.mic_active.store(false, Ordering::Release);
        let _ = self.set_mic_idle();
    }

    /// Appends decoded mono 48 kHz PCM samples from the microphone thread without locking.
    /// Returns `true` if `(mic_active, speaking)` transitioned so callers can broadcast an edge
    /// update off any stream audio thread.
    pub fn push_mono(&self, pcm: &[f32]) -> bool {
        if pcm.is_empty() {
            return false;
        }
        let mut pos = self.write_pos.load(Ordering::Relaxed);
        let mut energy = 0.0f32;
        for &raw in pcm {
            let s = if raw.is_finite() {
                night::flush(raw.clamp(-1.0, 1.0))
            } else {
                0.0
            };
            energy += s * s;
            self.samples[(pos as usize) & VOICE_RING_MASK].store(s.to_bits(), Ordering::Relaxed);
            pos = pos.wrapping_add(1);
        }
        let rms = (energy / pcm.len() as f32).sqrt();
        self.rms_bits.store(rms.to_bits(), Ordering::Relaxed);
        let now_speaking = rms >= VAD_RMS_THRESHOLD;
        let prev_active = self.mic_active.swap(true, Ordering::Release);
        let prev_speaking = self.speaking.swap(now_speaking, Ordering::Release);
        self.write_pos.store(pos, Ordering::Release);
        !prev_active || prev_speaking != now_speaking
    }

    /// Reads up to `out.len()` frames for one consumer whose private cursor is `read_pos`.
    /// Returns the number of voice samples read; remaining samples in `out` are untouched.
    fn read_for_consumer(&self, read_pos: &mut u64, out: &mut [f32]) -> usize {
        let write_pos = self.write_pos.load(Ordering::Acquire);
        let frames = out.len();
        let avail = write_pos.wrapping_sub(*read_pos);
        if avail == 0 {
            return 0;
        }
        // Catch up on startup or overrun so latency never drifts past one packet.
        let max_safe = (VOICE_RING_LEN - frames.min(VOICE_RING_LEN / 2)) as u64;
        if avail > max_safe {
            *read_pos = write_pos.wrapping_sub(frames.min(VOICE_RING_LEN / 2) as u64);
        }
        let to_read = (write_pos.wrapping_sub(*read_pos) as usize).min(frames);
        let mut cursor = *read_pos;
        for dst in &mut out[..to_read] {
            let bits = self.samples[(cursor as usize) & VOICE_RING_MASK].load(Ordering::Relaxed);
            *dst = f32::from_bits(bits);
            cursor = cursor.wrapping_add(1);
        }
        *read_pos = cursor;
        to_read
    }
}

/// Shared voice bus holding all [`MAX_SLOTS`] lock-free participant voice rings.
pub struct PartyVoiceBus {
    slots: Box<[PartyVoiceSlot; MAX_SLOTS]>,
}

impl Default for PartyVoiceBus {
    fn default() -> Self {
        Self::new()
    }
}

impl PartyVoiceBus {
    pub fn new() -> Self {
        Self {
            slots: Box::new(std::array::from_fn(|_| PartyVoiceSlot::new())),
        }
    }

    pub fn slot(&self, index: usize) -> Option<&PartyVoiceSlot> {
        self.slots.get(index)
    }

    pub fn slots(&self) -> &[PartyVoiceSlot; MAX_SLOTS] {
        &self.slots
    }
}

/// Per-slot listener overrides inside one stream's [`PartyControls`].
pub struct SlotControl {
    slot_id: AtomicU32,
    muted_for_me: AtomicBool,
    gain_q15: AtomicU16,
    pan_q15: AtomicI16,
}

impl Default for SlotControl {
    fn default() -> Self {
        Self {
            slot_id: AtomicU32::new(0),
            muted_for_me: AtomicBool::new(false),
            gain_q15: AtomicU16::new(UNITY_GAIN_Q15),
            pan_q15: AtomicI16::new(0),
        }
    }
}

impl SlotControl {
    pub fn reset(&self, slot_id: u32) {
        self.slot_id.store(slot_id, Ordering::Release);
        self.muted_for_me.store(false, Ordering::Relaxed);
        self.gain_q15.store(UNITY_GAIN_Q15, Ordering::Relaxed);
        self.pan_q15.store(0, Ordering::Relaxed);
    }

    pub fn slot_id(&self) -> u32 {
        self.slot_id.load(Ordering::Acquire)
    }

    pub fn muted_for_me(&self) -> bool {
        self.muted_for_me.load(Ordering::Relaxed)
    }

    pub fn gain_q15(&self) -> u16 {
        self.gain_q15.load(Ordering::Relaxed)
    }

    pub fn pan_q15(&self) -> i16 {
        self.pan_q15.load(Ordering::Relaxed)
    }

    pub fn set(&self, muted_for_me: bool, gain_q15: u16, pan_q15: i16) {
        self.muted_for_me.store(muted_for_me, Ordering::Relaxed);
        self.gain_q15.store(gain_q15, Ordering::Relaxed);
        self.pan_q15
            .store(pan_q15.clamp(MIN_PAN_Q15, MAX_PAN_Q15), Ordering::Relaxed);
    }
}

/// Lock-free per-stream live party controls read on the audio thread and written by `PartyHub`.
pub struct PartyControls {
    /// Master fast-path bypass flag. `false` => 0.00 ms added on the audio thread.
    active: AtomicBool,
    /// This stream's own logical slot ID (`0` if none); excluded from own voice bus (zero self-echo).
    self_slot_id: AtomicU32,
    game_gain_q15: AtomicU16,
    voice_gain_q15: AtomicU16,
    duck_depth_q15: AtomicU16,
    ducking_enabled: AtomicBool,
    muted: AtomicBool,
    slots: [SlotControl; MAX_SLOTS],
}

impl Default for PartyControls {
    fn default() -> Self {
        Self::new()
    }
}

impl PartyControls {
    pub fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            self_slot_id: AtomicU32::new(0),
            game_gain_q15: AtomicU16::new(UNITY_GAIN_Q15),
            voice_gain_q15: AtomicU16::new(UNITY_GAIN_Q15),
            duck_depth_q15: AtomicU16::new(DUCK_OFF_Q15),
            ducking_enabled: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            slots: std::array::from_fn(|_| SlotControl::default()),
        }
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    pub fn self_slot_id(&self) -> u32 {
        self.self_slot_id.load(Ordering::Acquire)
    }

    pub fn set_self_slot_id(&self, slot_id: u32) {
        self.self_slot_id.store(slot_id, Ordering::Release);
    }

    pub fn game_gain_q15(&self) -> u16 {
        self.game_gain_q15.load(Ordering::Relaxed)
    }

    pub fn voice_gain_q15(&self) -> u16 {
        self.voice_gain_q15.load(Ordering::Relaxed)
    }

    pub fn duck_depth_q15(&self) -> u16 {
        self.duck_depth_q15.load(Ordering::Relaxed)
    }

    pub fn ducking_enabled(&self) -> bool {
        self.ducking_enabled.load(Ordering::Relaxed)
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_own_mix(
        &self,
        game_gain_q15: u16,
        voice_gain_q15: u16,
        duck_depth_q15: u16,
        ducking_enabled: bool,
        muted: bool,
    ) {
        self.game_gain_q15
            .store(game_gain_q15.min(MAX_GAME_GAIN_Q15), Ordering::Relaxed);
        self.voice_gain_q15.store(voice_gain_q15, Ordering::Relaxed);
        self.duck_depth_q15.store(
            duck_depth_q15.clamp(MIN_DUCK_Q15, DUCK_OFF_Q15),
            Ordering::Relaxed,
        );
        self.ducking_enabled
            .store(ducking_enabled, Ordering::Relaxed);
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Returns `true` if any mix slider, ducking, mute, or per-slot override differs from default.
    pub fn has_non_default_mix(&self) -> bool {
        if self.game_gain_q15() != UNITY_GAIN_Q15
            || self.voice_gain_q15() != UNITY_GAIN_Q15
            || self.ducking_enabled()
            || self.muted()
        {
            return true;
        }
        self.slots.iter().any(|slot| {
            slot.slot_id() != 0
                && (slot.muted_for_me() || slot.gain_q15() != UNITY_GAIN_Q15 || slot.pan_q15() != 0)
        })
    }

    pub fn slot(&self, index: usize) -> Option<&SlotControl> {
        self.slots.get(index)
    }

    /// Finds or binds the control slot matching `slot_id`.
    pub fn set_slot_override(
        &self,
        bus_index: usize,
        slot_id: u32,
        muted_for_me: bool,
        gain_q15: u16,
        pan_q15: i16,
    ) {
        if let Some(ctrl) = self.slots.get(bus_index) {
            ctrl.slot_id.store(slot_id, Ordering::Release);
            ctrl.set(muted_for_me, gain_q15, pan_q15);
        }
    }

    /// Reads the per-slot override for `(bus_index, slot_id)`, falling back to unity/center.
    fn read_slot(&self, bus_index: usize, slot_id: u32) -> (bool, f32, i16) {
        if let Some(ctrl) = self.slots.get(bus_index)
            && ctrl.slot_id.load(Ordering::Acquire) == slot_id
        {
            return (
                ctrl.muted_for_me.load(Ordering::Relaxed),
                f32::from(ctrl.gain_q15.load(Ordering::Relaxed)) * Q15_SCALE,
                ctrl.pan_q15.load(Ordering::Relaxed),
            );
        }
        (false, 1.0, 0)
    }
}

/// Equal-power stereo panner (`L^2 + R^2 == 1.0`).
#[inline]
pub fn equal_power_pan(pan_q15: i16) -> (f32, f32) {
    let pan = (f32::from(pan_q15.clamp(MIN_PAN_Q15, MAX_PAN_Q15)) * PAN_SCALE).clamp(-1.0, 1.0);
    let angle = (pan + 1.0) * FRAC_PI_4;
    (angle.cos(), angle.sin())
}

/// Exponential voice-ducking envelope (15 ms attack, 250 ms release).
#[derive(Clone, Copy, Debug)]
pub struct DuckEnvelope {
    gain: f32,
    attack_alpha: f32,
    release_alpha: f32,
}

impl Default for DuckEnvelope {
    fn default() -> Self {
        Self::new()
    }
}

impl DuckEnvelope {
    pub fn new() -> Self {
        Self {
            gain: 1.0,
            attack_alpha: 1.0 - (-1.0 / ((DUCK_ATTACK_MS * 0.001) * SAMPLE_RATE_HZ)).exp(),
            release_alpha: 1.0 - (-1.0 / ((DUCK_RELEASE_MS * 0.001) * SAMPLE_RATE_HZ)).exp(),
        }
    }

    #[inline]
    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Advances one sample toward `target` using attack when dropping and release when rising.
    #[inline]
    pub fn next(&mut self, target: f32) -> f32 {
        let alpha = if target < self.gain {
            self.attack_alpha
        } else {
            self.release_alpha
        };
        self.gain += (target - self.gain) * alpha;
        self.gain = self.gain.clamp(0.25, 1.0);
        self.gain
    }

    pub fn reset(&mut self) {
        self.gain = 1.0;
    }
}

/// Clickless linear gain ramp (10 ms / 480 frames for a 1.0 step).
#[derive(Clone, Copy, Debug)]
struct GainRamp {
    current: f32,
}

impl Default for GainRamp {
    fn default() -> Self {
        Self { current: 1.0 }
    }
}

impl GainRamp {
    #[inline]
    fn next(&mut self, target: f32) -> f32 {
        let diff = target - self.current;
        if diff.abs() <= GAIN_STEP_PER_FRAME {
            self.current = target;
        } else if diff > 0.0 {
            self.current += GAIN_STEP_PER_FRAME;
        } else {
            self.current -= GAIN_STEP_PER_FRAME;
        }
        self.current
    }
}

/// Pre-allocated audio-thread mixer state for one stream.
pub struct PartyMixer {
    game_ramp: GainRamp,
    voice_ramp: GainRamp,
    duck: DuckEnvelope,
    /// Per-slot private read cursors so multiple streams read the same voice bus independently.
    read_pos: [u64; MAX_SLOTS],
    /// Last seen logical slot ID per index so slot reuse resets the read cursor cleanly.
    seen_slot_id: [u32; MAX_SLOTS],
    /// Pre-allocated mono voice scratch (zero allocations on audio thread).
    slot_scratch: [f32; MAX_PACKET_FRAMES],
    /// Pre-allocated stereo voice sum scratch (`[L0, R0, L1, R1, ...]`).
    voice_stereo: [f32; MAX_PACKET_FRAMES * 2],
    /// Set if any non-finite sample was sanitized during party mixing.
    bad_samples: bool,
}

impl Default for PartyMixer {
    fn default() -> Self {
        Self::new()
    }
}

impl PartyMixer {
    pub fn new() -> Self {
        Self {
            game_ramp: GainRamp::default(),
            voice_ramp: GainRamp::default(),
            duck: DuckEnvelope::new(),
            read_pos: [0; MAX_SLOTS],
            seen_slot_id: [0; MAX_SLOTS],
            slot_scratch: [0.0; MAX_PACKET_FRAMES],
            voice_stereo: [0.0; MAX_PACKET_FRAMES * 2],
            bad_samples: false,
        }
    }

    /// Returns whether NaN/Inf samples were replaced since the last check.
    pub fn take_bad_samples(&mut self) -> bool {
        std::mem::take(&mut self.bad_samples)
    }

    /// Processes an interleaved `channels`-channel packet in place.
    ///
    /// Returns `true` if party processing ran (meaning the caller should ensure safety clipping
    /// if Night mode is off), or `false` on the zero-overhead solo bypass fast path.
    pub fn process(
        &mut self,
        packet: &mut [f32],
        channels: usize,
        controls: &PartyControls,
        bus: &PartyVoiceBus,
    ) -> bool {
        // Fast path: 1 relaxed atomic load when solo/inactive => 0.00 ms overhead, bit-identical output.
        if !controls.is_active() {
            return false;
        }
        if channels == 0 || packet.is_empty() {
            return false;
        }
        let total_frames = packet.len() / channels;
        if total_frames == 0 {
            return false;
        }

        // Process in chunks of at most MAX_PACKET_FRAMES so we never allocate.
        let self_slot = controls.self_slot_id();
        let target_game = f32::from(controls.game_gain_q15().min(MAX_GAME_GAIN_Q15)) * Q15_SCALE;
        let muted = controls.muted();
        let target_voice = if muted {
            0.0
        } else {
            f32::from(controls.voice_gain_q15()) * Q15_SCALE
        };
        let duck_enabled = controls.ducking_enabled() && !muted;
        let duck_depth =
            f32::from(controls.duck_depth_q15().clamp(MIN_DUCK_Q15, DUCK_OFF_Q15)) * Q15_SCALE;

        let mut frame_offset = 0usize;
        while frame_offset < total_frames {
            let frames = (total_frames - frame_offset).min(MAX_PACKET_FRAMES);
            self.voice_stereo[..frames * 2].fill(0.0);

            let mut any_other_speaking = false;
            let mut active_talkers = 0usize;

            for (idx, slot) in bus.slots().iter().enumerate() {
                let slot_id = slot.slot_id();
                if !slot.occupied() || slot_id == 0 {
                    self.seen_slot_id[idx] = 0;
                    continue;
                }
                if self.seen_slot_id[idx] != slot_id {
                    self.seen_slot_id[idx] = slot_id;
                    self.read_pos[idx] = slot.write_pos.load(Ordering::Acquire);
                }
                // Self-echo prevention: never mix this stream's own microphone slot into its own bus.
                if slot_id == self_slot {
                    self.read_pos[idx] = slot.write_pos.load(Ordering::Acquire);
                    continue;
                }
                let (slot_muted, slot_gain, slot_pan) = controls.read_slot(idx, slot_id);
                if slot_muted || muted {
                    // Advance cursor without mixing so unmuting resumes at live edge.
                    self.read_pos[idx] = slot.write_pos.load(Ordering::Acquire);
                    continue;
                }
                let read = slot
                    .read_for_consumer(&mut self.read_pos[idx], &mut self.slot_scratch[..frames]);
                let speaking = slot.speaking();
                if speaking {
                    any_other_speaking = true;
                }
                if read == 0 || active_talkers >= MAX_CONCURRENT_TALKERS {
                    continue;
                }
                active_talkers += 1;
                let (pan_l, pan_r) = equal_power_pan(slot_pan);
                let gain_l = slot_gain * pan_l;
                let gain_r = slot_gain * pan_r;
                for i in 0..read {
                    let raw = self.slot_scratch[i];
                    let sample = if raw.is_finite() {
                        night::flush(raw)
                    } else {
                        self.bad_samples = true;
                        0.0
                    };
                    self.voice_stereo[i * 2] += sample * gain_l;
                    self.voice_stereo[i * 2 + 1] += sample * gain_r;
                }
            }

            let duck_target = if duck_enabled && any_other_speaking {
                duck_depth
            } else {
                1.0
            };

            let slice_start = frame_offset * channels;
            let slice_end = (frame_offset + frames) * channels;
            let chunk = &mut packet[slice_start..slice_end];

            for (i, frame) in chunk.chunks_exact_mut(channels).enumerate() {
                let g = self.game_ramp.next(target_game) * self.duck.next(duck_target);
                let v = self.voice_ramp.next(target_voice);
                for sample in frame.iter_mut() {
                    if !sample.is_finite() {
                        *sample = 0.0;
                        self.bad_samples = true;
                    } else {
                        *sample = night::flush(*sample * g);
                    }
                }
                let vl = self.voice_stereo[i * 2] * v;
                let vr = self.voice_stereo[i * 2 + 1] * v;
                if channels >= 2 {
                    frame[0] = night::flush(frame[0] + vl);
                    frame[1] = night::flush(frame[1] + vr);
                } else {
                    frame[0] = night::flush(frame[0] + 0.5 * (vl + vr));
                }
            }

            frame_offset += frames;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_dsp::{Chain, Settings};
    use rubylight_protocol::party_audio::{DUCK_CLEAR_Q15, DUCK_SUBTLE_Q15};

    #[test]
    fn solo_bypass_is_bit_identical() {
        let mut chain_a = Chain::new(2, 2).unwrap();
        let mut chain_b = Chain::new(2, 2).unwrap();
        let controls = PartyControls::new(); // active == false by default
        let bus = PartyVoiceBus::new();
        assert!(!controls.is_active());

        let original: Vec<f32> = (0..PACKET_FRAMES * 2)
            .map(|i| ((i as f32) * 0.037).sin() * 0.5)
            .collect();
        let mut a = original.clone();
        let mut b = original;
        chain_a.process(&mut a, Settings::default());
        chain_b.process_with_party(&mut b, Settings::default(), Some((&controls, &bus)));
        for (sa, sb) in a.iter().zip(&b) {
            assert_eq!(
                sa.to_bits(),
                sb.to_bits(),
                "solo bypass must be bit-identical"
            );
        }
    }

    #[test]
    fn self_echo_is_excluded_while_other_slot_hears_full_voice() {
        let bus = PartyVoiceBus::new();
        bus.slot(0).unwrap().assign(1);
        bus.slot(1).unwrap().assign(2);

        let voice: Vec<f32> = (0..PACKET_FRAMES)
            .map(|i| (i as f32 * 0.1).sin() * 0.5)
            .collect();

        // Prime both mixers after slots are assigned.
        let ctrl_slot1 = PartyControls::new();
        ctrl_slot1.set_active(true);
        ctrl_slot1.set_self_slot_id(1);
        ctrl_slot1.set_own_mix(0, UNITY_GAIN_Q15, DUCK_OFF_Q15, false, false);

        let ctrl_slot2 = PartyControls::new();
        ctrl_slot2.set_active(true);
        ctrl_slot2.set_self_slot_id(2);
        ctrl_slot2.set_own_mix(0, UNITY_GAIN_Q15, DUCK_OFF_Q15, false, false);

        let mut mixer1 = PartyMixer::new();
        let mut mixer2 = PartyMixer::new();

        // First call binds slot IDs; then push voice from slot 1.
        let mut warmup = vec![0.0f32; PACKET_FRAMES * 2];
        mixer1.process(&mut warmup, 2, &ctrl_slot1, &bus);
        mixer2.process(&mut warmup, 2, &ctrl_slot2, &bus);

        bus.slot(0).unwrap().push_mono(&voice);

        let mut out1 = vec![0.0f32; PACKET_FRAMES * 2];
        let mut out2 = vec![0.0f32; PACKET_FRAMES * 2];
        mixer1.process(&mut out1, 2, &ctrl_slot1, &bus);
        mixer2.process(&mut out2, 2, &ctrl_slot2, &bus);

        let energy1: f32 = out1.iter().map(|s| s * s).sum();
        let energy2: f32 = out2.iter().map(|s| s * s).sum();
        assert_eq!(energy1, 0.0, "slot 1 must hear zero self-echo");
        assert!(
            energy2 > 10.0,
            "slot 2 must hear slot 1 voice, got {energy2}"
        );
    }

    #[test]
    fn click_free_gain_ramp_and_ducking_attenuation_accuracy() {
        let bus = PartyVoiceBus::new();
        bus.slot(0).unwrap().assign(1);
        bus.slot(1).unwrap().assign(2);

        let controls = PartyControls::new();
        controls.set_active(true);
        controls.set_self_slot_id(1);
        // Step game gain from 1.0 down to 0.0: verify smooth monotonic ramp over 480 frames
        // with no sample-to-sample step > 0.02.
        controls.set_own_mix(0, UNITY_GAIN_Q15, DUCK_OFF_Q15, false, false);

        let mut mixer = PartyMixer::new();
        let mut packet = vec![1.0f32; RAMP_FRAMES * 2];
        mixer.process(&mut packet, 2, &controls, &bus);

        let mut prev = 1.0f32;
        for frame in packet.as_chunks::<2>().0 {
            let cur = frame[0];
            assert!(cur <= prev + 1e-6, "ramp must be monotonically decreasing");
            assert!(
                (prev - cur) <= 0.02,
                "step {} exceeded click threshold 0.02",
                prev - cur
            );
            prev = cur;
        }
        assert!(
            prev.abs() < 1e-4,
            "ramp must reach target 0.0 in 480 frames, got {prev}"
        );

        // Verify -6 dB and -12 dB ducking attenuation within +-0.2 dB.
        for (depth_q15, expected_db) in [(DUCK_SUBTLE_Q15, -6.0f32), (DUCK_CLEAR_Q15, -12.0f32)] {
            let mut duck_mixer = PartyMixer::new();
            let duck_ctrl = PartyControls::new();
            duck_ctrl.set_active(true);
            duck_ctrl.set_self_slot_id(1);
            duck_ctrl.set_own_mix(UNITY_GAIN_Q15, 0, depth_q15, true, false);
            let mut pkt = vec![0.5f32; PACKET_FRAMES * 2];
            duck_mixer.process(&mut pkt, 2, &duck_ctrl, &bus);

            // Feed continuous speech into slot 2 for ~150 ms so the 15 ms attack settles.
            let speech = vec![0.4f32; PACKET_FRAMES];
            let mut steady_sample = 0.0f32;
            for _ in 0..30 {
                bus.slot(1).unwrap().push_mono(&speech);
                pkt.fill(0.5);
                duck_mixer.process(&mut pkt, 2, &duck_ctrl, &bus);
                steady_sample = pkt[pkt.len() - 2];
            }
            let measured_db = 20.0 * (steady_sample / 0.5).log10();
            assert!(
                (measured_db - expected_db).abs() <= 0.2,
                "duck {depth_q15}: expected {expected_db} dB, got {measured_db:.3} dB"
            );

            // Stop speech and verify smooth release back toward 0 dB over 250 ms+.
            bus.slot(1).unwrap().set_mic_idle();
            let mut released = steady_sample;
            for _ in 0..200 {
                pkt.fill(0.5);
                duck_mixer.process(&mut pkt, 2, &duck_ctrl, &bus);
                let next = pkt[pkt.len() - 2];
                assert!(next >= released - 1e-5, "duck release must be monotonic");
                released = next;
            }
            assert!(
                (released - 0.5).abs() < 0.02,
                "duck release did not return to unity: {released}"
            );
        }
    }

    #[test]
    fn equal_power_panner_preserves_constant_power() {
        for pan in [MIN_PAN_Q15, -16_384, 0, 16_384, MAX_PAN_Q15] {
            let (l, r) = equal_power_pan(pan);
            let power = l * l + r * r;
            assert!((power - 1.0).abs() < 1e-4, "pan={pan} power={power}");
        }
        let (l_left, r_left) = equal_power_pan(MIN_PAN_Q15);
        assert!(l_left > 0.99 && r_left < 0.01);
        let (l_right, r_right) = equal_power_pan(MAX_PAN_Q15);
        assert!(l_right < 0.01 && r_right > 0.99);
    }

    #[test]
    fn sanitizes_nan_and_inf_samples() {
        let bus = PartyVoiceBus::new();
        bus.slot(0).unwrap().assign(1);
        let controls = PartyControls::new();
        controls.set_active(true);
        controls.set_self_slot_id(1);
        let mut mixer = PartyMixer::new();
        let mut packet = vec![0.25f32; PACKET_FRAMES * 2];
        packet[4] = f32::NAN;
        packet[5] = f32::INFINITY;
        mixer.process(&mut packet, 2, &controls, &bus);
        assert!(mixer.take_bad_samples());
        assert!(packet.iter().all(|s| s.is_finite()));
        assert_eq!(packet[4], 0.0);
        assert_eq!(packet[5], 0.0);
    }
}

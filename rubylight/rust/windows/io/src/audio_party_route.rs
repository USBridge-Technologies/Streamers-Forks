//! Couch-mirror WASAPI shared-mode render thread and crash-safe endpoint recovery journal.
//!
//! When the session owner enables `couch_mirror`, the host renders the processed stereo mix
//! to the PC's pre-stream physical speakers on a dedicated background thread while streaming
//! continues over the virtual sink. Endpoint mute and scalar volume are recorded in
//! `party-audio-recovery.json` before any mutation and restored cleanly on teardown or crash.

use anyhow::{Context, Result, bail};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Media::Audio::{Endpoints::IAudioEndpointVolume, *},
        System::Com::CLSCTX_ALL,
    },
    core::PCWSTR,
};

use crate::audio_route::{self, Endpoint, endpoints, hooks};

/// Recovery journal schema version.
pub const JOURNAL_VERSION: u32 = 1;
/// Recovery journal file name stored beside `audio-recovery.json`.
pub const JOURNAL_FILE: &str = "party-audio-recovery.json";
/// Interleaved stereo 48 kHz ring capacity (4096 stereo frames = ~85 ms).
const RING_SAMPLES: usize = 8192;
const RING_MASK: usize = RING_SAMPLES - 1;

/// Persistent recovery record written before mutating the PC's physical speaker endpoint.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PartyRecoveryJournal {
    pub version: u32,
    pub physical_endpoint_id: String,
    pub was_muted_before: bool,
    pub previous_scalar_volume: f32,
    pub mirror_active: bool,
    pub written_unix_ms: u64,
}

/// Path to `party-audio-recovery.json` inside the host configuration directory.
pub fn journal_path(directory: &Path) -> PathBuf {
    directory.join(JOURNAL_FILE)
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Lock-free single-producer / single-consumer stereo 48 kHz ring buffer feeding the couch
/// mirror render thread. Overruns drop oldest audio rather than ever blocking the audio thread.
pub struct CouchMirrorRing {
    samples: Box<[AtomicU32; RING_SAMPLES]>,
    write_pos: AtomicU64,
    read_pos: AtomicU64,
}

impl Default for CouchMirrorRing {
    fn default() -> Self {
        Self::new()
    }
}

impl CouchMirrorRing {
    pub fn new() -> Self {
        let samples = (0..RING_SAMPLES)
            .map(|_| AtomicU32::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("ring size is fixed"));
        Self {
            samples,
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
        }
    }

    /// Push interleaved PCM samples (1, 2, or multichannel) downmixed to stereo without locking
    /// or allocating.
    pub fn push_interleaved(&self, pcm: &[f32], channels: usize) {
        if channels == 0 || pcm.is_empty() {
            return;
        }
        let frames = pcm.len() / channels;
        if frames == 0 {
            return;
        }
        // Single-writer ring (matching `PartyVoiceSlot`): producer owns `write_pos` exclusively
        // and never touches `read_pos`; the consumer snaps `read_pos` forward on overflow.
        let mut w = self.write_pos.load(Ordering::Relaxed);
        match channels {
            2 => {
                for &sample in &pcm[..frames * 2] {
                    let clean = if sample.is_finite() {
                        sample.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    self.samples[(w as usize) & RING_MASK]
                        .store(clean.to_bits(), Ordering::Relaxed);
                    w = w.wrapping_add(1);
                }
            }
            1 => {
                for &sample in &pcm[..frames] {
                    let clean = if sample.is_finite() {
                        sample.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    let bits = clean.to_bits();
                    self.samples[(w as usize) & RING_MASK].store(bits, Ordering::Relaxed);
                    self.samples[((w + 1) as usize) & RING_MASK].store(bits, Ordering::Relaxed);
                    w = w.wrapping_add(2);
                }
            }
            _ => {
                // Multichannel fold-down: L + 0.707*C + 0.5*LS, R + 0.707*C + 0.5*RS (ITU-like).
                for frame in pcm.chunks_exact(channels) {
                    let mut l = frame[0];
                    let mut r_ch = frame[1];
                    if channels >= 3 {
                        let c = frame[2] * 0.707_106_77;
                        l += c;
                        r_ch += c;
                    }
                    if channels >= 6 {
                        l += frame[4] * 0.5;
                        r_ch += frame[5] * 0.5;
                    }
                    if channels >= 8 {
                        l += frame[6] * 0.5;
                        r_ch += frame[7] * 0.5;
                    }
                    let cl = if l.is_finite() {
                        l.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    let cr = if r_ch.is_finite() {
                        r_ch.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    self.samples[(w as usize) & RING_MASK].store(cl.to_bits(), Ordering::Relaxed);
                    self.samples[((w + 1) as usize) & RING_MASK]
                        .store(cr.to_bits(), Ordering::Relaxed);
                    w = w.wrapping_add(2);
                }
            }
        }
        self.write_pos.store(w, Ordering::Release);
    }

    /// Pop up to `out.len()` interleaved stereo samples (rounded down to whole stereo frames).
    /// Returns the number of stereo frames popped.
    pub fn pop_stereo_frames(&self, out: &mut [f32]) -> usize {
        let max_frames = out.len() / 2;
        if max_frames == 0 {
            return 0;
        }
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let mut avail_samples = w.wrapping_sub(r);
        if avail_samples > RING_SAMPLES as u64 {
            // Producer wrapped past us; snap consumer-owned `read_pos` to a stereo-aligned
            // half-ring window so the producer keeps half a ring of headroom while we copy.
            r = w.wrapping_sub((RING_SAMPLES / 2) as u64) & !1;
            avail_samples = w.wrapping_sub(r);
        }
        let avail_frames = ((avail_samples / 2) as usize).min(RING_SAMPLES / 2);
        let take_frames = avail_frames.min(max_frames);
        let start_r = r;
        for slot in out.iter_mut().take(take_frames * 2) {
            let bits = self.samples[(r as usize) & RING_MASK].load(Ordering::Relaxed);
            *slot = f32::from_bits(bits);
            r = r.wrapping_add(1);
        }
        // Re-check `write_pos` after copying: if the producer lapped `start_r` mid-copy,
        // discard the potentially torn L/R frames and snap forward with half-ring headroom.
        std::sync::atomic::fence(Ordering::Acquire);
        let w_after = self.write_pos.load(Ordering::Acquire);
        if w_after.wrapping_sub(start_r) > RING_SAMPLES as u64 {
            let snapped = w_after.wrapping_sub((RING_SAMPLES / 2) as u64) & !1;
            self.read_pos.store(snapped, Ordering::Release);
            return 0;
        }
        self.read_pos.store(r, Ordering::Release);
        take_frames
    }
}

/// Returns the pre-stream physical speaker endpoint if one is currently active.
pub fn physical_speaker_available(directory: &Path) -> Option<Endpoint> {
    audio_route::pre_stream_physical_endpoint(directory)
}

/// Availability of the PC's physical speaker endpoint for couch mirroring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorEndpoint {
    /// A physical speaker exists and Windows playback is redirected onto a distinct virtual sink.
    Available(Endpoint),
    /// A physical speaker exists, but Windows playback is not redirected onto a virtual sink
    /// (for example `hostAudio=1`, no virtual sink active, capture-only sink, or game-only
    /// capture), so PC audio is already playing directly on speakers.
    AlreadyPlayingOnHost(Endpoint),
    /// No active physical speaker endpoint exists on the host.
    Unavailable,
}

pub(crate) fn classify_mirror_endpoint(
    endpoint: Option<Endpoint>,
    redirected_to_virtual: impl FnOnce(&str) -> bool,
) -> MirrorEndpoint {
    let Some(endpoint) = endpoint else {
        return MirrorEndpoint::Unavailable;
    };
    if endpoint.virtual_sink
        || butterpollo_media_policy::audio_defaults::host_owned(&endpoint.name, &endpoint.adapter)
    {
        return MirrorEndpoint::Unavailable;
    }
    if redirected_to_virtual(&endpoint.id) {
        MirrorEndpoint::Available(endpoint)
    } else {
        MirrorEndpoint::AlreadyPlayingOnHost(endpoint)
    }
}

/// Checks whether couch mirroring can safely target a physical speaker endpoint without causing
/// WASAPI loopback feedback or delayed double audio.
pub fn mirror_endpoint(directory: &Path) -> MirrorEndpoint {
    classify_mirror_endpoint(physical_speaker_available(directory), |id| {
        audio_route::redirects_to_virtual_sink(directory, id)
    })
}

/// Restore mute and scalar volume from `party-audio-recovery.json` if a previous couch-mirror
/// session ended uncleanly or during normal teardown. Never mutates a host-owned virtual endpoint.
pub fn recover(directory: &Path) -> Result<()> {
    let all = endpoints().unwrap_or_default();
    let _ = recover_with(
        directory,
        |id| is_host_owned_endpoint(&all, id),
        restore_windows_endpoint_volume,
    )?;
    Ok(())
}

fn is_host_owned_endpoint(endpoints: &[Endpoint], id: &str) -> bool {
    endpoints.iter().any(|ep| {
        ep.id.eq_ignore_ascii_case(id)
            && (ep.virtual_sink
                || butterpollo_media_policy::audio_defaults::host_owned(&ep.name, &ep.adapter))
    })
}

pub(crate) fn recover_with(
    directory: &Path,
    is_host_owned: impl Fn(&str) -> bool,
    mut restore_volume: impl FnMut(&str, bool, f32) -> Result<()>,
) -> Result<bool> {
    let path = journal_path(directory);
    if !path.exists() {
        return Ok(false);
    }
    let bytes = std::fs::read(&path)?;
    let journal: PartyRecoveryJournal = match serde_json::from_slice(&bytes) {
        Ok(journal) => journal,
        Err(error) => {
            tracing::warn!(%error, "ignoring unreadable party-audio recovery journal");
            let _ = std::fs::remove_file(&path);
            return Ok(false);
        }
    };
    if !journal.mirror_active || journal.physical_endpoint_id.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(false);
    }
    if is_host_owned(&journal.physical_endpoint_id) {
        tracing::warn!(
            endpoint = %journal.physical_endpoint_id,
            "refusing to restore party-audio recovery journal onto a host-owned virtual endpoint"
        );
        let _ = std::fs::remove_file(&path);
        return Ok(false);
    }
    let scalar = if journal.previous_scalar_volume.is_finite() {
        journal.previous_scalar_volume.clamp(0.0, 1.0)
    } else {
        1.0
    };
    restore_volume(
        &journal.physical_endpoint_id,
        journal.was_muted_before,
        scalar,
    )?;
    let _ = std::fs::remove_file(&path);
    Ok(true)
}

fn restore_windows_endpoint_volume(endpoint_id: &str, muted: bool, scalar: f32) -> Result<()> {
    let _com = crate::os_helpers::ComGuard::new()?;
    let wide = crate::text::to_wide(endpoint_id);
    // SAFETY: COM is initialized on this thread by `_com`, `wide` is NUL-terminated and outlives
    // `GetDevice`, and `volume` is a live `IAudioEndpointVolume`.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            windows::Win32::System::Com::CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = match enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
            Ok(device) => device,
            Err(error) => {
                tracing::warn!(
                    endpoint = %endpoint_id,
                    %error,
                    "physical speaker endpoint gone during party-audio restore; clearing journal"
                );
                return Ok(());
            }
        };
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
        volume.SetMute(muted, std::ptr::null())?;
        volume.SetMasterVolumeLevelScalar(scalar.clamp(0.0, 1.0), std::ptr::null())?;
    }
    tracing::info!(
        endpoint = %endpoint_id,
        muted,
        scalar,
        "restored physical speaker state after couch mirror"
    );
    Ok(())
}

/// Live couch-mirror handle running a dedicated shared-mode WASAPI render thread on the host's
/// physical speakers. Dropping it stops the render thread and restores mute/volume cleanly.
pub struct CouchMirror {
    ring: Arc<CouchMirrorRing>,
    stop: Arc<AtomicBool>,
    faulted: Arc<AtomicBool>,
    fault_reason: Arc<Mutex<Option<String>>>,
    endpoint_id: String,
    endpoint_name: String,
    directory: PathBuf,
    thread: Option<JoinHandle<()>>,
}

impl CouchMirror {
    /// Start couch mirroring on the PC's pre-stream physical speaker endpoint.
    /// Fails cleanly if no active non-virtual speaker endpoint exists, Windows audio is not
    /// currently redirected onto a distinct virtual sink, or WASAPI open fails.
    pub fn start(
        directory: &Path,
        on_fault: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Result<Self> {
        let endpoint = match mirror_endpoint(directory) {
            MirrorEndpoint::Available(endpoint) => endpoint,
            MirrorEndpoint::AlreadyPlayingOnHost(_) => {
                bail!(
                    "PC audio is already playing directly on speakers; couch mirroring requires an active redirected virtual audio sink"
                );
            }
            MirrorEndpoint::Unavailable => {
                bail!("No physical speaker endpoint available for couch mirroring");
            }
        };
        let ring = Arc::new(CouchMirrorRing::new());
        let stop = Arc::new(AtomicBool::new(false));
        let faulted = Arc::new(AtomicBool::new(false));
        let fault_reason = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let thread_ring = ring.clone();
        let thread_stop = stop.clone();
        let thread_faulted = faulted.clone();
        let thread_fault_reason = fault_reason.clone();
        let endpoint_id = endpoint.id.clone();
        let endpoint_name = endpoint.name.clone();
        let dir = directory.to_path_buf();
        let thread = thread::Builder::new()
            .name("party-audio-mirror".into())
            .spawn(move || {
                mirror_thread(
                    dir,
                    endpoint_id,
                    thread_ring,
                    thread_stop,
                    thread_faulted,
                    thread_fault_reason,
                    on_fault,
                    ready_tx,
                );
            })
            .context("spawning party-audio mirror thread")?;
        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                ring,
                stop,
                faulted,
                fault_reason,
                endpoint_id: endpoint.id,
                endpoint_name,
                directory: directory.to_path_buf(),
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                bail!("Timed out opening physical speaker endpoint for couch mirroring")
            }
        }
    }

    /// Push processed audio samples into the mirror ring without blocking or allocating.
    pub fn push(&self, samples: &[f32], channels: usize) {
        if !self.faulted.load(Ordering::Relaxed) {
            self.ring.push_interleaved(samples, channels);
        }
    }

    pub fn ring(&self) -> &Arc<CouchMirrorRing> {
        &self.ring
    }

    pub fn fault_reason(&self) -> Option<String> {
        self.fault_reason.lock().unwrap().clone()
    }

    pub fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    pub fn endpoint_name(&self) -> &str {
        &self.endpoint_name
    }
}

impl Drop for CouchMirror {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let on_mirror_thread = self
            .thread
            .as_ref()
            .is_some_and(|handle| handle.thread().id() == thread::current().id());
        if let Some(handle) = self.thread.take()
            && !on_mirror_thread
        {
            let _ = handle.join();
        }
        if !on_mirror_thread && let Err(error) = recover(&self.directory) {
            tracing::warn!(%error, "party-audio recovery will retry on startup");
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mirror_thread(
    directory: PathBuf,
    endpoint_id: String,
    ring: Arc<CouchMirrorRing>,
    stop: Arc<AtomicBool>,
    faulted: Arc<AtomicBool>,
    fault_reason: Arc<Mutex<Option<String>>>,
    on_fault: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ready_tx: std::sync::mpsc::SyncSender<Result<()>>,
) {
    let mut fault_to_notify: Option<String> = None;
    {
        // Hold COM initialized for the entire lifetime of `IAudioClient` / `IAudioRenderClient`,
        // including `client.Stop()` and interface drop before `CoUninitialize()`.
        let _com = match crate::os_helpers::ComGuard::new() {
            Ok(guard) => guard,
            Err(error) => {
                let _ = ready_tx.send(Err(error));
                return;
            }
        };
        let open_result = open_mirror_client(&directory, &endpoint_id);
        let (client, render, buffer_frames) = match open_result {
            Ok(opened) => {
                let _ = ready_tx.send(Ok(()));
                opened
            }
            Err(error) => {
                let _ = recover(&directory);
                let _ = ready_tx.send(Err(error));
                return;
            }
        };
        let mut scratch = vec![0.0f32; (buffer_frames as usize).saturating_mul(2).max(960)];
        while !stop.load(Ordering::Acquire) {
            // SAFETY: `client` and `render` are live COM interfaces opened on this thread under `_com`.
            let step = unsafe { render_step(&client, &render, buffer_frames, &ring, &mut scratch) };
            if let Err(error) = step {
                let reason = format!(
                    "Host speaker mirror stopped ({error:#}); remote streams continue unaffected."
                );
                tracing::warn!(endpoint = %endpoint_id, "{reason}");
                *fault_reason.lock().unwrap() = Some(reason.clone());
                faulted.store(true, Ordering::Release);
                fault_to_notify = Some(reason);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // SAFETY: `client` is live and started on this thread under `_com`.
        unsafe {
            let _ = client.Stop();
        }
        drop(render);
        drop(client);
    }
    // Restore physical speaker mute/volume BEFORE notifying `on_fault` (which may drop `CouchMirror`).
    let _ = recover(&directory);
    if let Some(reason) = fault_to_notify
        && let Some(cb) = &on_fault
    {
        cb(reason);
    }
}

/// Caller must hold an active [`crate::os_helpers::ComGuard`] on the current thread for the full
/// lifetime of the returned COM interfaces.
fn open_mirror_client(
    directory: &Path,
    endpoint_id: &str,
) -> Result<(IAudioClient, IAudioRenderClient, u32)> {
    let wide = crate::text::to_wide(endpoint_id);
    // SAFETY: COM is initialized on this thread; `wide` outlives `GetDevice`; format lives across
    // `Initialize`.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            windows::Win32::System::Com::CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator
            .GetDevice(PCWSTR(wide.as_ptr()))
            .with_context(|| format!("opening physical speaker endpoint {endpoint_id}"))?;
        let volume: IAudioEndpointVolume = device
            .Activate(CLSCTX_ALL, None)
            .context("activating endpoint volume on physical speakers")?;
        let was_muted_before = volume.GetMute()?.as_bool();
        let previous_scalar_volume = volume.GetMasterVolumeLevelScalar().unwrap_or(1.0);
        let journal = PartyRecoveryJournal {
            version: JOURNAL_VERSION,
            physical_endpoint_id: endpoint_id.to_owned(),
            was_muted_before,
            previous_scalar_volume,
            mirror_active: true,
            written_unix_ms: unix_ms_now(),
        };
        // Persist journal and arm crash recovery BEFORE any endpoint mutation.
        butterpollo_session::state::write_json(&journal_path(directory), &journal)?;
        hooks::mark_audio(true)?;
        if was_muted_before {
            volume.SetMute(false, std::ptr::null())?;
        }
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .context("activating WASAPI render client on physical speakers")?;
        let format = WAVEFORMATEX {
            wFormatTag: 3, // IEEE float
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            300_000, // 30 ms shared-mode buffer
            0,
            &format,
            None,
        )?;
        let buffer_frames = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;
        client.Start()?;
        Ok((client, render, buffer_frames))
    }
}

/// # Safety
/// `client` and `render` must be live WASAPI render interfaces initialized on this thread with
/// 2-channel 32-bit float PCM and `buffer_frames` capacity.
unsafe fn render_step(
    client: &IAudioClient,
    render: &IAudioRenderClient,
    buffer_frames: u32,
    ring: &CouchMirrorRing,
    scratch: &mut [f32],
) -> Result<()> {
    // SAFETY: Caller guarantees live WASAPI interfaces and 2-ch float format.
    unsafe {
        let padding = client.GetCurrentPadding()?;
        let free_frames = buffer_frames.saturating_sub(padding) as usize;
        if free_frames == 0 {
            return Ok(());
        }
        let max_frames = free_frames.min(scratch.len() / 2);
        let popped = ring.pop_stereo_frames(&mut scratch[..max_frames * 2]);
        if popped == 0 {
            // Keep render clock clean with silence if ring temporarily drained.
            if padding == 0 {
                let quiet_frames = max_frames.min(240) as u32;
                let _ = render.GetBuffer(quiet_frames)?;
                render.ReleaseBuffer(quiet_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            }
            return Ok(());
        }
        let dst = render.GetBuffer(popped as u32)?;
        std::ptr::copy_nonoverlapping(
            scratch.as_ptr().cast::<u8>(),
            dst,
            popped * 2 * std::mem::size_of::<f32>(),
        );
        render.ReleaseBuffer(popped as u32, 0)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_pushes_and_pops_stereo_and_drops_oldest_on_overrun() {
        let ring = CouchMirrorRing::new();
        let input: Vec<f32> = (0..480).map(|i| (i as f32) / 480.0 - 0.5).collect();
        ring.push_interleaved(&input, 2);
        let mut out = vec![0.0f32; 480];
        let popped = ring.pop_stereo_frames(&mut out);
        assert_eq!(popped, 240);
        assert_eq!(out, input);

        // Overrun: push more than capacity without popping; producer never blocks.
        let big = vec![0.25f32; RING_SAMPLES * 2];
        ring.push_interleaved(&big, 2);
        let mut drained = vec![0.0f32; RING_SAMPLES];
        let frames = ring.pop_stereo_frames(&mut drained);
        // Snaps to half-ring stereo-aligned headroom (RING_SAMPLES / 4 stereo frames).
        assert_eq!(frames, RING_SAMPLES / 4);
        assert!(
            drained[..frames * 2]
                .iter()
                .all(|&s| (s - 0.25).abs() < 1e-6)
        );
    }

    #[test]
    fn ring_overrun_preserves_stereo_alignment_and_half_ring_headroom() {
        let ring = CouchMirrorRing::new();
        // Push 1.5x ring capacity with distinct L (+0.5) and R (-0.5) channels so
        // any stereo misalignment would swap L/R polarity.
        let total_frames = (RING_SAMPLES / 2) + (RING_SAMPLES / 4);
        let mut stereo = Vec::with_capacity(total_frames * 2);
        for _ in 0..total_frames {
            stereo.push(0.5);
            stereo.push(-0.5);
        }
        ring.push_interleaved(&stereo, 2);
        let mut out = vec![0.0f32; RING_SAMPLES];
        let popped = ring.pop_stereo_frames(&mut out);
        assert_eq!(popped, RING_SAMPLES / 4);
        assert_eq!(ring.read_pos.load(Ordering::Acquire) & 1, 0);
        for frame in out[..popped * 2].as_chunks::<2>().0 {
            assert_eq!(*frame, [0.5, -0.5]);
        }
    }

    #[test]
    fn ring_downmixes_multichannel_and_sanitizes_nan() {
        let ring = CouchMirrorRing::new();
        let surround = [0.2, -0.2, 0.4, 0.0, 0.1, -0.1];
        ring.push_interleaved(&surround, 6);
        let mut out = [0.0f32; 2];
        assert_eq!(ring.pop_stereo_frames(&mut out), 1);
        assert!((out[0] - (0.2 + 0.4 * 0.707_106_77 + 0.05)).abs() < 1e-5);
        assert!((out[1] - (-0.2 + 0.4 * 0.707_106_77 - 0.05)).abs() < 1e-5);

        ring.push_interleaved(&[f32::NAN, f32::INFINITY], 2);
        assert_eq!(ring.pop_stereo_frames(&mut out), 1);
        assert_eq!(out, [0.0, 0.0]);
    }

    #[test]
    fn crash_recovery_restores_mute_and_volume_and_clears_journal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let journal = PartyRecoveryJournal {
            version: JOURNAL_VERSION,
            physical_endpoint_id: "{0.0.0.00000000}.{realtek-speakers}".into(),
            was_muted_before: true,
            previous_scalar_volume: 0.62,
            mirror_active: true,
            written_unix_ms: 1_770_000_000_000,
        };
        butterpollo_session::state::write_json(&journal_path(dir.path()), &journal)?;
        let mut restored = Vec::new();
        let did_restore = recover_with(
            dir.path(),
            |_| false,
            |id, muted, scalar| {
                restored.push((id.to_owned(), muted, scalar));
                Ok(())
            },
        )?;
        assert!(did_restore);
        assert_eq!(
            restored,
            vec![("{0.0.0.00000000}.{realtek-speakers}".into(), true, 0.62)]
        );
        assert!(!journal_path(dir.path()).exists());
        // Second call is an idempotent no-op.
        assert!(!recover_with(
            dir.path(),
            |_| false,
            |_, _, _| unreachable!()
        )?);
        Ok(())
    }

    #[test]
    fn crash_recovery_never_restores_onto_host_owned_virtual_endpoint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let journal = PartyRecoveryJournal {
            version: JOURNAL_VERSION,
            physical_endpoint_id: "{steam-virtual}".into(),
            was_muted_before: false,
            previous_scalar_volume: 0.8,
            mirror_active: true,
            written_unix_ms: 1_770_000_000_000,
        };
        butterpollo_session::state::write_json(&journal_path(dir.path()), &journal)?;
        let endpoints = [Endpoint {
            id: "{steam-virtual}".into(),
            name: "Speakers (Steam Streaming Speakers)".into(),
            description: "Speakers".into(),
            adapter: "Steam Streaming Speakers".into(),
            default: false,
            virtual_sink: true,
        }];
        let mut touched = false;
        let did_restore = recover_with(
            dir.path(),
            |id| is_host_owned_endpoint(&endpoints, id),
            |_, _, _| {
                touched = true;
                Ok(())
            },
        )?;
        assert!(!did_restore);
        assert!(!touched);
        assert!(!journal_path(dir.path()).exists());
        Ok(())
    }

    #[test]
    fn dropping_couch_mirror_from_its_own_thread_does_not_self_join_deadlock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let holder: Arc<Mutex<Option<CouchMirror>>> = Arc::new(Mutex::new(None));
        let holder_for_thread = holder.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(0);
        let handle = thread::spawn(move || {
            // Wait until the main thread has placed the `CouchMirror` handle into `holder`.
            let _ = rx.recv();
            let mirror = holder_for_thread.lock().unwrap().take();
            // Dropping `CouchMirror` on its own thread must skip `handle.join()` rather than deadlock.
            drop(mirror);
        });
        *holder.lock().unwrap() = Some(CouchMirror {
            endpoint_id: "{test}".into(),
            endpoint_name: "Test Speakers".into(),
            ring: Arc::new(CouchMirrorRing::new()),
            stop: Arc::new(AtomicBool::new(false)),
            faulted: Arc::new(AtomicBool::new(false)),
            fault_reason: Arc::new(Mutex::new(None)),
            directory: dir.path().to_path_buf(),
            thread: Some(handle),
        });
        tx.send(()).unwrap();
        // Wait up to 2 s for the thread to drop `CouchMirror` and clear the slot cleanly.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while holder.lock().unwrap().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "CouchMirror::drop deadlocked on self-join"
            );
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    #[test]
    fn mirror_endpoint_blocks_when_windows_audio_is_not_redirected_to_virtual_sink() {
        let physical = Endpoint {
            id: "{realtek}".into(),
            name: "Speakers (Realtek)".into(),
            description: "Speakers".into(),
            adapter: "Realtek".into(),
            default: true,
            virtual_sink: false,
        };
        let virtual_ep = Endpoint {
            id: "{steam}".into(),
            name: "Speakers (Steam Streaming Speakers)".into(),
            description: "Speakers".into(),
            adapter: "Steam Streaming Speakers".into(),
            default: false,
            virtual_sink: true,
        };
        assert_eq!(
            classify_mirror_endpoint(None, |_| true),
            MirrorEndpoint::Unavailable
        );
        assert_eq!(
            classify_mirror_endpoint(Some(virtual_ep), |_| true),
            MirrorEndpoint::Unavailable
        );
        assert_eq!(
            classify_mirror_endpoint(Some(physical.clone()), |_| false),
            MirrorEndpoint::AlreadyPlayingOnHost(physical.clone())
        );
        assert_eq!(
            classify_mirror_endpoint(Some(physical.clone()), |id| id == "{realtek}"),
            MirrorEndpoint::Available(physical)
        );
    }

    #[test]
    fn couch_mirror_start_refuses_without_live_redirected_virtual_sink() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // With no active redirected virtual sink in `audio_route::ACTIVE`, `CouchMirror::start`
        // must fail cleanly before spawning WASAPI render or writing a recovery journal.
        let err = CouchMirror::start(dir.path(), None)
            .err()
            .expect("CouchMirror::start must refuse without a live redirected virtual sink");
        assert!(
            !journal_path(dir.path()).exists(),
            "refused start must not write a recovery journal (err={err:#})"
        );
        Ok(())
    }
}

//! First-party UMDF2 VHF virtual keyboard, relative/absolute mouse, and Windows
//! Precision Touchpad host client (`rubylight-vgamepad-proto` IOCTLs `0x820..=0x829`).
//!
//! When the Rubylight VHF driver is installed and advertises `VIRTUAL_KEYBOARD`,
//! `VIRTUAL_MOUSE`, and `VIRTUAL_TOUCHPAD` in `IOCTL_QUERY_INFO`, input flows
//! directly through hardware-origin VHF HID children without requiring `usbip-win2`.
//! When the driver is absent, disabled, or an older build without these bits, every
//! caller falls back cleanly to `usbip-win2` / `SendInput`.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use std::time::{Duration, Instant};

use butterpollo_input_policy::{
    hid_keymap::HidKey,
    virtual_hid::{Contact, MAX_CONTACTS},
};
use rubylight_vgamepad_proto::protocol::{
    IOCTL_QUERY_INFO, IOCTL_VHID_CLOSE_KEYBOARD, IOCTL_VHID_CLOSE_MOUSE, IOCTL_VHID_CLOSE_TOUCHPAD,
    IOCTL_VHID_OPEN_KEYBOARD, IOCTL_VHID_OPEN_MOUSE, IOCTL_VHID_OPEN_TOUCHPAD,
    IOCTL_VHID_QUERY_TOUCHPAD, IOCTL_VHID_SUBMIT_KEYBOARD, IOCTL_VHID_SUBMIT_MOUSE,
    IOCTL_VHID_SUBMIT_TOUCHPAD, PROTOCOL_VERSION, QueryInfoRequest, QueryInfoResponse,
    VhidKeyboardSubmitRequest, VhidMouseSubmitRequest, VhidOpenTouchpadRequest, VhidSimpleRequest,
    VhidTouchpadContact, VhidTouchpadStatusResponse, VhidTouchpadSubmitRequest, feature_mask,
};
use windows::Win32::Foundation::{CloseHandle, E_HANDLE, ERROR_DEVICE_REMOVED, HANDLE};
use windows::Win32::System::IO::DeviceIoControl;

use super::{
    gamepad_backend::VHF_INTERFACE,
    open_interface,
    virtual_hid::{Availability, Op},
};

/// How long a negative probe or failed open is cached before retrying the driver.
const RETRY: Duration = Duration::from_secs(5);

struct ProbeCache {
    checked_at: Option<Instant>,
    features: u32,
}

static PROBE_CACHE: Mutex<ProbeCache> = Mutex::new(ProbeCache {
    checked_at: None,
    features: 0,
});
static CACHED_FEATURES: AtomicU32 = AtomicU32::new(0);

/// Sends one `METHOD_BUFFERED` IOCTL to a `rubylight-vgamepad` device handle.
fn ioctl(
    handle: HANDLE,
    code: u32,
    input: &[u8],
    out_len: usize,
) -> windows::core::Result<Vec<u8>> {
    let mut out = vec![0u8; out_len];
    let mut returned = 0u32;
    // SAFETY: `handle` is an open VHF control handle; `input` and `out` are valid buffers
    // for their lengths and `returned` is a valid stack out-parameter.
    unsafe {
        DeviceIoControl(
            handle,
            code,
            (!input.is_empty()).then_some(input.as_ptr().cast()),
            input.len() as u32,
            (!out.is_empty()).then_some(out.as_mut_ptr().cast()),
            out.len() as u32,
            Some(&mut returned),
            None,
        )?;
    }
    out.truncate(returned as usize);
    Ok(out)
}

/// Queries `available_features` from the installed VHF driver, returning `0` when
/// the driver is absent, incompatible, or predates the VHF HID input endpoints.
pub fn available_features_cached() -> u32 {
    if cfg!(test) {
        return 0;
    }
    let fast = CACHED_FEATURES.load(Ordering::Acquire);
    if fast != 0 {
        return fast;
    }
    let mut cache = PROBE_CACHE.lock().unwrap();
    if let Some(at) = cache.checked_at
        && at.elapsed() < RETRY
    {
        return cache.features;
    }
    let features = probe_driver_features();
    cache.checked_at = Some(Instant::now());
    cache.features = features;
    CACHED_FEATURES.store(features, Ordering::Release);
    features
}

fn invalidate_probe_cache() {
    CACHED_FEATURES.store(0, Ordering::Release);
    if let Ok(mut cache) = PROBE_CACHE.lock() {
        cache.checked_at = None;
        cache.features = 0;
    }
}

fn probe_driver_features() -> u32 {
    let Ok(handle) = open_interface(VHF_INTERFACE) else {
        return 0;
    };
    let req = QueryInfoRequest::new().to_bytes();
    let res = ioctl(handle, IOCTL_QUERY_INFO, &req, QueryInfoResponse::WIRE_SIZE);
    // SAFETY: `handle` was opened above and is no longer used after close.
    let _ = unsafe { CloseHandle(handle) };
    let Ok(bytes) = res else {
        return 0;
    };
    let Some(info) = QueryInfoResponse::from_bytes(&bytes) else {
        return 0;
    };
    if info.header.version != PROTOCOL_VERSION {
        return 0;
    }
    info.available_features
}

pub fn touchpad_available() -> bool {
    available_features_cached() & feature_mask::VIRTUAL_TOUCHPAD != 0
}

struct OwnedHandle(HANDLE);
// SAFETY: Win32 file handles are process-wide kernel handles safe to send/use under a Mutex.
unsafe impl Send for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is exclusively owned by `OwnedHandle` and closed once on drop.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn open_verified_handle(required_feature: u32) -> Result<OwnedHandle, Availability> {
    let handle = match open_interface(VHF_INTERFACE) {
        Ok(h) => OwnedHandle(h),
        Err(_) => return Err(Availability::NoDriver),
    };
    let req = QueryInfoRequest::new().to_bytes();
    let Ok(bytes) = ioctl(
        handle.0,
        IOCTL_QUERY_INFO,
        &req,
        QueryInfoResponse::WIRE_SIZE,
    ) else {
        return Err(Availability::Failed("VHF driver query failed".into()));
    };
    let Some(info) = QueryInfoResponse::from_bytes(&bytes) else {
        return Err(Availability::Failed(
            "VHF driver returned malformed query info".into(),
        ));
    };
    if info.header.version != PROTOCOL_VERSION {
        return Err(Availability::NoDriver);
    }
    if info.available_features & required_feature == 0 {
        return Err(Availability::NoDriver);
    }
    Ok(handle)
}

fn is_handle_lost(err: &windows::core::Error) -> bool {
    err.code() == E_HANDLE || err.code() == ERROR_DEVICE_REMOVED.to_hresult()
}

// ── Shared VHF Keyboard Slot ─────────────────────────────────────────────────

struct KeyboardInner {
    users: usize,
    handle: Option<OwnedHandle>,
    failed_at: Option<Instant>,
}

pub struct VhfKeyboardSlot {
    inner: Mutex<KeyboardInner>,
    ready: AtomicBool,
}

pub static VHF_KEYBOARD: VhfKeyboardSlot = VhfKeyboardSlot {
    inner: Mutex::new(KeyboardInner {
        users: 0,
        handle: None,
        failed_at: None,
    }),
    ready: AtomicBool::new(false),
};

impl VhfKeyboardSlot {
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn acquire(&self) -> bool {
        if cfg!(test) {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.handle.is_some() {
            inner.users += 1;
            self.ready.store(true, Ordering::Release);
            return true;
        }
        if inner.failed_at.is_some_and(|at| at.elapsed() < RETRY) {
            return false;
        }
        match open_verified_handle(feature_mask::VIRTUAL_KEYBOARD) {
            Ok(handle) => {
                let open_req = VhidSimpleRequest::new().to_bytes();
                if let Err(err) = ioctl(handle.0, IOCTL_VHID_OPEN_KEYBOARD, &open_req, 0) {
                    tracing::warn!(%err, "VHF virtual keyboard open failed; falling back to SendInput");
                    inner.failed_at = Some(Instant::now());
                    self.ready.store(false, Ordering::Release);
                    return false;
                }
                tracing::info!("first-party VHF virtual keyboard ready");
                inner.users += 1;
                inner.handle = Some(handle);
                inner.failed_at = None;
                self.ready.store(true, Ordering::Release);
                true
            }
            Err(_) => {
                inner.failed_at = Some(Instant::now());
                self.ready.store(false, Ordering::Release);
                false
            }
        }
    }

    pub fn release(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.users = inner.users.saturating_sub(1);
        if inner.users > 0 {
            return;
        }
        self.ready.store(false, Ordering::Release);
        if let Some(handle) = inner.handle.take() {
            let rel = VhidKeyboardSubmitRequest::release_all().to_bytes();
            let _ = ioctl(handle.0, IOCTL_VHID_SUBMIT_KEYBOARD, &rel, 0);
            let close = VhidSimpleRequest::new().to_bytes();
            let _ = ioctl(handle.0, IOCTL_VHID_CLOSE_KEYBOARD, &close, 0);
            drop(handle);
            tracing::info!("first-party VHF virtual keyboard closed");
        }
    }

    pub fn submit_key(&self, key: HidKey, pressed: bool) -> bool {
        if !self.ready() {
            return false;
        }
        let req = match key {
            HidKey::Keyboard(usage) => VhidKeyboardSubmitRequest::key(usage, pressed),
            HidKey::Consumer(usage) => VhidKeyboardSubmitRequest::consumer(usage, pressed),
        };
        self.send_request(&req)
    }

    pub fn release_all(&self) -> bool {
        if !self.ready() {
            return false;
        }
        self.send_request(&VhidKeyboardSubmitRequest::release_all())
    }

    fn send_request(&self, req: &VhidKeyboardSubmitRequest) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(handle) = inner.handle.as_ref() else {
            self.ready.store(false, Ordering::Release);
            return false;
        };
        let bytes = req.to_bytes();
        match ioctl(handle.0, IOCTL_VHID_SUBMIT_KEYBOARD, &bytes, 0) {
            Ok(_) => true,
            Err(err) => {
                if is_handle_lost(&err) {
                    invalidate_probe_cache();
                }
                tracing::warn!(%err, "VHF virtual keyboard submit failed; falling back to SendInput");
                inner.handle = None;
                inner.failed_at = Some(Instant::now());
                self.ready.store(false, Ordering::Release);
                false
            }
        }
    }
}

// ── Shared VHF Mouse Slot ────────────────────────────────────────────────────

struct MouseInner {
    users: usize,
    handle: Option<OwnedHandle>,
    failed_at: Option<Instant>,
}

pub struct VhfMouseSlot {
    inner: Mutex<MouseInner>,
    ready: AtomicBool,
}

pub static VHF_MOUSE: VhfMouseSlot = VhfMouseSlot {
    inner: Mutex::new(MouseInner {
        users: 0,
        handle: None,
        failed_at: None,
    }),
    ready: AtomicBool::new(false),
};

impl VhfMouseSlot {
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn acquire(&self) -> Availability {
        if cfg!(test) {
            return Availability::NoDriver;
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.handle.is_some() {
            inner.users += 1;
            self.ready.store(true, Ordering::Release);
            return Availability::Ready;
        }
        if inner.failed_at.is_some_and(|at| at.elapsed() < RETRY) {
            return Availability::NoDriver;
        }
        match open_verified_handle(feature_mask::VIRTUAL_MOUSE) {
            Ok(handle) => {
                let open_req = VhidSimpleRequest::new().to_bytes();
                if let Err(err) = ioctl(handle.0, IOCTL_VHID_OPEN_MOUSE, &open_req, 0) {
                    let msg = format!("VHF virtual mouse open failed: {err}");
                    tracing::warn!("{msg}");
                    inner.failed_at = Some(Instant::now());
                    self.ready.store(false, Ordering::Release);
                    return Availability::Failed(msg);
                }
                tracing::info!("first-party VHF virtual mouse ready");
                inner.users += 1;
                inner.handle = Some(handle);
                inner.failed_at = None;
                self.ready.store(true, Ordering::Release);
                Availability::Ready
            }
            Err(avail) => {
                inner.failed_at = Some(Instant::now());
                self.ready.store(false, Ordering::Release);
                avail
            }
        }
    }

    pub fn release(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.users = inner.users.saturating_sub(1);
        if inner.users > 0 {
            return;
        }
        self.ready.store(false, Ordering::Release);
        if let Some(handle) = inner.handle.take() {
            let rel = VhidMouseSubmitRequest::release_all().to_bytes();
            let _ = ioctl(handle.0, IOCTL_VHID_SUBMIT_MOUSE, &rel, 0);
            let close = VhidSimpleRequest::new().to_bytes();
            let _ = ioctl(handle.0, IOCTL_VHID_CLOSE_MOUSE, &close, 0);
            drop(handle);
            tracing::info!("first-party VHF virtual mouse closed");
        }
    }

    pub fn apply(&self, ops: &[Op]) -> bool {
        if !self.ready() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        let Some(handle) = inner.handle.as_ref() else {
            self.ready.store(false, Ordering::Release);
            return false;
        };
        for op in ops {
            let req = match *op {
                Op::Motion(dx, dy) => VhidMouseSubmitRequest::relative(dx, dy),
                Op::Absolute(x, y) => VhidMouseSubmitRequest::absolute(x, y),
                Op::Button(bit, down) => VhidMouseSubmitRequest::button(bit, down),
                Op::Scroll(amount, horizontal) => {
                    VhidMouseSubmitRequest::scroll(amount, horizontal)
                }
            };
            let bytes = req.to_bytes();
            if let Err(err) = ioctl(handle.0, IOCTL_VHID_SUBMIT_MOUSE, &bytes, 0) {
                if is_handle_lost(&err) {
                    invalidate_probe_cache();
                }
                tracing::warn!(%err, "VHF virtual mouse submit failed; falling back");
                inner.handle = None;
                inner.failed_at = Some(Instant::now());
                self.ready.store(false, Ordering::Release);
                return false;
            }
        }
        true
    }

    pub fn wake_cursor(&self) -> bool {
        if !self.ready() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        let Some(handle) = inner.handle.as_ref() else {
            self.ready.store(false, Ordering::Release);
            return false;
        };
        let bytes = VhidMouseSubmitRequest::wake_cursor().to_bytes();
        match ioctl(handle.0, IOCTL_VHID_SUBMIT_MOUSE, &bytes, 0) {
            Ok(_) => true,
            Err(err) => {
                if is_handle_lost(&err) {
                    invalidate_probe_cache();
                }
                inner.handle = None;
                inner.failed_at = Some(Instant::now());
                self.ready.store(false, Ordering::Release);
                false
            }
        }
    }
}

// ── Shared VHF Precision Touchpad Slot ───────────────────────────────────────

struct TouchpadInner {
    users: usize,
    handle: Option<OwnedHandle>,
    epoch: Option<Instant>,
    failed_at: Option<Instant>,
    confirmed_active: bool,
}

pub struct VhfTouchpadSlot {
    inner: Mutex<TouchpadInner>,
    ready: AtomicBool,
}

pub static VHF_TOUCHPAD: VhfTouchpadSlot = VhfTouchpadSlot {
    inner: Mutex::new(TouchpadInner {
        users: 0,
        handle: None,
        epoch: None,
        failed_at: None,
        confirmed_active: false,
    }),
    ready: AtomicBool::new(false),
};

fn norm_f32_to_u16(v: f32) -> u16 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16
}

impl VhfTouchpadSlot {
    pub fn acquire(&self) {
        self.inner.lock().unwrap().users += 1;
    }

    pub fn release(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.users = inner.users.saturating_sub(1);
        if inner.users > 0 {
            return;
        }
        self.ready.store(false, Ordering::Release);
        if let Some(handle) = inner.handle.take() {
            let rel = VhidTouchpadSubmitRequest::release_all(0).to_bytes();
            let _ = ioctl(handle.0, IOCTL_VHID_SUBMIT_TOUCHPAD, &rel, 0);
            let close = VhidSimpleRequest::new().to_bytes();
            let _ = ioctl(handle.0, IOCTL_VHID_CLOSE_TOUCHPAD, &close, 0);
            drop(handle);
            tracing::info!("first-party VHF Precision Touchpad closed");
        }
        inner.epoch = None;
        inner.confirmed_active = false;
    }

    /// Opens the VHF Precision Touchpad lazily on first packet with the device's physical dimensions.
    pub fn open(&self, width_mm: u16, height_mm: u16) -> Availability {
        if cfg!(test) {
            return Availability::NoDriver;
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.handle.is_some() {
            return Availability::Ready;
        }
        if inner.failed_at.is_some_and(|at| at.elapsed() < RETRY) {
            return Availability::NoDriver;
        }
        match open_verified_handle(feature_mask::VIRTUAL_TOUCHPAD) {
            Ok(handle) => {
                let req = VhidOpenTouchpadRequest::new(width_mm, height_mm).to_bytes();
                if let Err(err) = ioctl(handle.0, IOCTL_VHID_OPEN_TOUCHPAD, &req, 0) {
                    let msg = format!("VHF Precision Touchpad open failed: {err}");
                    tracing::warn!("{msg}");
                    inner.failed_at = Some(Instant::now());
                    self.ready.store(false, Ordering::Release);
                    return Availability::Failed(msg);
                }
                tracing::info!(
                    width_mm,
                    height_mm,
                    "first-party VHF Precision Touchpad ready"
                );
                inner.handle = Some(handle);
                inner.epoch = Some(Instant::now());
                inner.failed_at = None;
                inner.confirmed_active = false;
                self.ready.store(true, Ordering::Release);
                Availability::Ready
            }
            Err(avail) => {
                inner.failed_at = Some(Instant::now());
                self.ready.store(false, Ordering::Release);
                avail
            }
        }
    }

    /// Submits touchpad contacts and returns `Some((active, early_contacts))`, or `None` if not open.
    pub fn apply(&self, contacts: &[Contact], buttons: u8, now: Instant) -> Option<(bool, u64)> {
        if !self.ready.load(Ordering::Acquire) {
            return None;
        }
        let mut inner = self.inner.lock().unwrap();
        let raw_handle = inner.handle.as_ref()?.0;
        let epoch = *inner.epoch.get_or_insert(now);
        let scan_time = ((now.saturating_duration_since(epoch).as_micros() / 100) % 65536) as u16;
        let mut req = VhidTouchpadSubmitRequest {
            header: rubylight_vgamepad_proto::protocol::RequestHeader::new(
                VhidTouchpadSubmitRequest::WIRE_SIZE as u32,
            ),
            buttons,
            contact_count: contacts.len().min(MAX_CONTACTS) as u8,
            flags: 0,
            scan_time,
            reserved: 0,
            contacts: [VhidTouchpadContact::default(); MAX_CONTACTS],
        };
        for (dst, src) in req
            .contacts
            .iter_mut()
            .zip(contacts.iter().take(MAX_CONTACTS))
        {
            *dst = VhidTouchpadContact {
                id: src.id,
                event: src.event,
                reserved: [0; 3],
                x: norm_f32_to_u16(src.x),
                y: norm_f32_to_u16(src.y),
            };
        }
        let submit_bytes = req.to_bytes();
        if let Err(err) = ioctl(raw_handle, IOCTL_VHID_SUBMIT_TOUCHPAD, &submit_bytes, 0) {
            let lost = is_handle_lost(&err);
            if lost {
                invalidate_probe_cache();
            }
            tracing::warn!(%err, lost, "VHF Precision Touchpad submit failed");
            inner.handle = None;
            inner.confirmed_active = false;
            // On sleep/resume (`ERROR_DEVICE_REMOVED` / lost handle), allow immediate re-open
            // without poisoning `failed_at` so `touchpad_packet()` recreates VHF instead of
            // permanently falling back to usbip-win2.
            inner.failed_at = (!lost).then(Instant::now);
            self.ready.store(false, Ordering::Release);
            return None;
        }
        if inner.confirmed_active {
            return Some((true, 0));
        }
        let q = VhidSimpleRequest::new().to_bytes();
        let status = ioctl(
            raw_handle,
            IOCTL_VHID_QUERY_TOUCHPAD,
            &q,
            VhidTouchpadStatusResponse::WIRE_SIZE,
        )
        .ok()
        .and_then(|bytes| VhidTouchpadStatusResponse::from_bytes(&bytes));
        match status {
            Some(s) => {
                if s.active != 0 {
                    inner.confirmed_active = true;
                }
                Some((s.active != 0, u64::from(s.early_contacts)))
            }
            None => Some((true, 0)),
        }
    }

    pub fn release_all(&self, now: Instant) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let inner = self.inner.lock().unwrap();
        let Some(handle) = inner.handle.as_ref() else {
            return;
        };
        let scan_time = inner.epoch.map_or(0, |e| {
            ((now.saturating_duration_since(e).as_micros() / 100) % 65536) as u16
        });
        let bytes = VhidTouchpadSubmitRequest::release_all(scan_time).to_bytes();
        let _ = ioctl(handle.0, IOCTL_VHID_SUBMIT_TOUCHPAD, &bytes, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vhf_mouse_and_touchpad_descriptors_match_usbip_byte_for_byte() {
        assert_eq!(
            rubylight_vgamepad_proto::profiles::vhid_input::MOUSE_REPORT_DESCRIPTOR,
            butterpollo_input_policy::virtual_hid::MOUSE_REPORT_DESCRIPTOR,
            "VHF mouse descriptor must match USB/IP mouse descriptor byte-for-byte"
        );
        for (w, h) in [(0, 0), (105, 70), (130, 85), (4000, 4000)] {
            assert_eq!(
                rubylight_vgamepad_proto::profiles::vhid_input::ptp_report_descriptor(w, h)
                    .as_slice(),
                butterpollo_input_policy::virtual_hid::touchpad_report_descriptor(w, h).as_slice(),
                "VHF Precision Touchpad descriptor ({w}x{h}) must match USB/IP descriptor byte-for-byte"
            );
        }
        assert_eq!(
            rubylight_vgamepad_proto::profiles::vhid_input::PTP_CERTIFICATION_BLOB,
            butterpollo_input_policy::virtual_hid::PTP_CERTIFICATION_BLOB
        );
    }

    #[test]
    fn norm_f32_scaling_clamps_non_finite_and_bounds() {
        assert_eq!(norm_f32_to_u16(0.0), 0);
        assert_eq!(norm_f32_to_u16(1.0), 65535);
        assert_eq!(norm_f32_to_u16(-5.0), 0);
        assert_eq!(norm_f32_to_u16(2.5), 65535);
        assert_eq!(norm_f32_to_u16(f32::NAN), 0);
        assert_eq!(norm_f32_to_u16(f32::INFINITY), 0);
    }

    #[test]
    fn handle_lost_detects_e_handle_and_error_device_removed() {
        let e_handle = windows::core::Error::from_hresult(E_HANDLE);
        let removed = windows::core::Error::from_hresult(ERROR_DEVICE_REMOVED.to_hresult());
        let other = windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL);
        assert!(is_handle_lost(&e_handle));
        assert!(is_handle_lost(&removed));
        assert!(!is_handle_lost(&other));
    }
}

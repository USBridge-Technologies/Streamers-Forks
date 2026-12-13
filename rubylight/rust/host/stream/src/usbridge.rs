//! USBridge agent integration: the client's USB devices are built by the USBridge USB broker.
//!
//! When this host runs under the USBridge agent, `USBRIDGE_USB_BROKER_CONTROL` names the
//! broker's control port on this machine. Three things then go to it instead of local
//! drivers/injectors, over a `hid_stream` connection (rust-shine `bin/usb-broker/src/hid_stream.rs`):
//!
//! - **Raw HID** (`UB_RAW_HID_MAGIC`): a client's HID device (a Wacom tablet) sent as its
//!   model plus every input report. Offered to the client with [`SS_FF_USBRIDGE_RAW_HID`].
//! - **Gamepads** ([`Pads`]): each controller becomes a virtual pad on a USB/IP port via
//!   `usbip-win2` (Xbox 360, DualShock 4, DualSense, DualSense Edge), so Rubylight's own
//!   `rubylight-vgamepad` driver is not needed. Enabled by default on Windows when
//!   `USBRIDGE_USB_BROKER_CONTROL` is set (`USBRIDGE_PAD_BRIDGE=1|0` overrides).
//! - **Keyboard** ([`Keyboard`]): key events and UTF-8 text go to the broker (`USBRIDGE_KEYBOARD_BRIDGE=0`
//!   turns it off; while the broker can't be reached Rubylight's injector types instead).
//!
//! Without `USBRIDGE_USB_BROKER_CONTROL` nothing here runs and nothing is advertised.

use butterpollo_input_policy::input::Input;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const BROKER_ENV: &str = "USBRIDGE_USB_BROKER_CONTROL";
const PAD_ENV: &str = "USBRIDGE_PAD_BRIDGE";
const KEYBOARD_ENV: &str = "USBRIDGE_KEYBOARD_BRIDGE";

const KIND_KEY: u8 = 0x20;
const KIND_TEXT: u8 = 0x21;

/// `LI_FF_USBRIDGE_RAW_HID`: this host takes `LiSendRawHidEvent`. Stock clients ignore it.
pub const SS_FF_USBRIDGE_RAW_HID: u32 = 0x10000;

const UB_RAW_HID_MAGIC: u32 = 0x5542_0001;
/// `kind slot endpoint reserved total:LE16 offset:LE16 length:LE16`, then the data.
const FRAME_HEADER_LEN: usize = 10;

const KIND_PAD_STATE: u8 = 0x10;
const KIND_PAD_GONE: u8 = 0x11;
const KIND_PAD_RUMBLE: u8 = 0x12;
const KIND_PAD_ARRIVAL: u8 = 0x13;
const KIND_PAD_TOUCH: u8 = 0x14;
const KIND_PAD_MOTION: u8 = 0x15;
const KIND_PAD_BATTERY: u8 = 0x16;
const KIND_PAD_LIGHT: u8 = 0x17;
const KIND_PAD_MOTION_REQUEST: u8 = 0x18;
const KIND_PAD_TRIGGERS: u8 = 0x19;
const KIND_PAD_PACKET: u8 = 0x1A;
const MAX_PADS: u16 = 16;

const MAGIC_CONTROLLER_ARRIVAL: u32 = 0x5500_0004;
const MAGIC_CONTROLLER_TOUCH: u32 = 0x5500_0005;
const MAGIC_CONTROLLER_MOTION: u32 = 0x5500_0006;
const MAGIC_CONTROLLER_BATTERY: u32 = 0x5500_0007;

const RUMBLE_TYPE: u16 = 0x010B;
const SET_MOTION_EVENT_TYPE: u16 = 0x5501;
const SET_RGB_LED_TYPE: u16 = 0x5502;
const ADAPTIVE_TRIGGERS_TYPE: u16 = 0x5503;
const LI_MOTION_TYPE_ACCEL: u8 = 0x01;
const LI_MOTION_TYPE_GYRO: u8 = 0x02;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const REPLY_TIMEOUT: Duration = Duration::from_millis(500);
const WRITE_TIMEOUT: Duration = Duration::from_millis(200);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// What `butterpollo.exe --usbridge-bridge` prints so the USBridge agent knows this
/// build forwards USB/HID/gamepad/keyboard to the broker.
pub const PROBE_LINE: &str = "usbridge-bridge 1";

fn broker_addr() -> Option<SocketAddr> {
    std::env::var(BROKER_ENV).ok()?.trim().parse().ok()
}

pub fn under_agent() -> bool {
    broker_addr().is_some()
}

fn open(addr: SocketAddr) -> std::io::Result<(TcpStream, bool)> {
    open_reply(addr).map(|(conn, reply)| (conn, reply.contains("\"raw_hid\":true")))
}

fn open_reply(addr: SocketAddr) -> std::io::Result<(TcpStream, String)> {
    let mut conn = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    conn.set_nodelay(true)?;
    conn.set_read_timeout(Some(REPLY_TIMEOUT))?;
    conn.set_write_timeout(Some(WRITE_TIMEOUT))?;
    conn.write_all(b"{\"cmd\":\"hid_stream\"}\n")?;
    let mut reply = String::new();
    let mut reader = BufReader::with_capacity(1, conn.try_clone()?);
    reader.read_line(&mut reply)?;
    if !reply.contains("\"ok\":true") {
        return Err(std::io::Error::other(format!(
            "the USB broker refused hid_stream: {}",
            reply.trim()
        )));
    }
    conn.set_read_timeout(None)?;
    Ok((conn, reply))
}

/// Whether to advertise [`SS_FF_USBRIDGE_RAW_HID`]: a broker is there and builds raw HID devices.
pub fn raw_hid_offered() -> bool {
    broker_addr().is_some_and(|broker| matches!(open(broker), Ok((_, true))))
}

/// Whether this session's gamepads are the broker's.
pub fn pads_via_broker() -> bool {
    if broker_addr().is_none() {
        return false;
    }
    match std::env::var(PAD_ENV).ok().as_deref().map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => cfg!(target_os = "windows"),
    }
}

/// Whether this host's keyboard is the broker's.
pub fn keyboard_via_broker() -> bool {
    broker_addr().is_some()
        && std::env::var(KEYBOARD_ENV).ok().as_deref().map(str::trim) != Some("0")
}

/// Extracts the raw HID frame from a decrypted `0x0206` input payload (without the 4-byte
/// control packet header), if its magic is [`UB_RAW_HID_MAGIC`].
pub fn raw_hid_frame(payload: &[u8]) -> Option<&[u8]> {
    if u32::from_le_bytes(payload.get(4..8)?.try_into().ok()?) != UB_RAW_HID_MAGIC {
        return None;
    }
    let body = payload.get(8..)?;
    let length = u16::from_le_bytes([*body.get(8)?, *body.get(9)?]) as usize;
    body.get(..FRAME_HEADER_LEN + length)
}

/// Extracts a controller extension frame `(kind, controller, data)` from a decrypted `0x0206`
/// input payload, or `None` for any other packet.
pub fn controller_frame(payload: &[u8]) -> Option<(u8, u8, Vec<u8>)> {
    let magic = u32::from_le_bytes(payload.get(4..8)?.try_into().ok()?);
    let b = payload.get(8..)?;
    let slot = *b.first()?;
    match magic {
        MAGIC_CONTROLLER_ARRIVAL => Some((KIND_PAD_ARRIVAL, slot, b.get(1..8)?.to_vec())),
        MAGIC_CONTROLLER_TOUCH => {
            let mut d = vec![*b.get(1)?];
            d.extend_from_slice(b.get(4..16)?);
            Some((KIND_PAD_TOUCH, slot, d))
        }
        MAGIC_CONTROLLER_MOTION => {
            let mut d = vec![*b.get(1)?];
            d.extend_from_slice(b.get(4..16)?);
            Some((KIND_PAD_MOTION, slot, d))
        }
        MAGIC_CONTROLLER_BATTERY => Some((KIND_PAD_BATTERY, slot, b.get(1..3)?.to_vec())),
        _ => None,
    }
}

/// One host -> client control packet a broker pad produced.
#[derive(Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub packet_type: u16,
    pub payload: Vec<u8>,
    pub channel: Option<u8>,
}

fn read_feedback(conn: &mut impl Read) -> Option<(u8, u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    conn.read_exact(&mut head).ok()?;
    let size = match head[0] {
        KIND_PAD_RUMBLE | KIND_PAD_MOTION_REQUEST => 2,
        KIND_PAD_LIGHT => 3,
        KIND_PAD_TRIGGERS => 23,
        KIND_PAD_PACKET => 5,
        other => {
            tracing::warn!(
                kind = other,
                "usbridge: unknown message from the USB broker"
            );
            return None;
        }
    };
    let mut body = vec![0u8; size];
    conn.read_exact(&mut body).ok()?;
    if head[0] == KIND_PAD_PACKET {
        let len = u16::from_le_bytes([body[3], body[4]]) as usize;
        let mut payload = vec![0u8; len];
        conn.read_exact(&mut payload).ok()?;
        body.extend_from_slice(&payload);
    }
    Some((head[0], head[1], body))
}

fn outgoing(kind: u8, slot: u8, body: &[u8]) -> Vec<Outgoing> {
    let cn = u16::from(slot).to_le_bytes();
    let reliable = |packet_type: u16, payload: Vec<u8>| Outgoing {
        packet_type,
        payload,
        channel: None,
    };
    match kind {
        KIND_PAD_RUMBLE => {
            let wide = |v: u8| u16::from(v) << 8 | u16::from(v);
            let mut p = 0x00C0_FFEEu32.to_le_bytes().to_vec();
            p.extend_from_slice(&cn);
            p.extend_from_slice(&wide(body[0]).to_le_bytes());
            p.extend_from_slice(&wide(body[1]).to_le_bytes());
            vec![reliable(RUMBLE_TYPE, p)]
        }
        KIND_PAD_LIGHT => vec![reliable(
            SET_RGB_LED_TYPE,
            vec![cn[0], cn[1], body[0], body[1], body[2]],
        )],
        KIND_PAD_MOTION_REQUEST => [LI_MOTION_TYPE_ACCEL, LI_MOTION_TYPE_GYRO]
            .into_iter()
            .map(|t| {
                reliable(
                    SET_MOTION_EVENT_TYPE,
                    vec![cn[0], cn[1], body[0], body[1], t],
                )
            })
            .collect(),
        KIND_PAD_TRIGGERS => {
            let mut p = cn.to_vec();
            p.extend_from_slice(body);
            vec![reliable(ADAPTIVE_TRIGGERS_TYPE, p)]
        }
        KIND_PAD_PACKET => vec![Outgoing {
            packet_type: u16::from_le_bytes([body[1], body[2]]),
            payload: body[5..].to_vec(),
            channel: Some(body[0]),
        }],
        _ => Vec::new(),
    }
}

fn frame(kind: u8, slot: u8, data: &[u8]) -> Vec<u8> {
    let len = (data.len() as u16).to_le_bytes();
    let mut f = Vec::with_capacity(FRAME_HEADER_LEN + data.len());
    f.extend_from_slice(&[kind, slot, 0, 0, len[0], len[1], 0, 0, len[0], len[1]]);
    f.extend_from_slice(data);
    f
}

struct Link {
    broker: Option<SocketAddr>,
    conn: Option<TcpStream>,
    feedback: Option<Receiver<(u8, u8, Vec<u8>)>>,
    retry_at: Option<Instant>,
    keyboard: bool,
}

impl Link {
    fn to(broker: Option<SocketAddr>) -> Self {
        Self {
            broker,
            conn: None,
            feedback: None,
            retry_at: None,
            keyboard: false,
        }
    }

    fn connect(&mut self) -> Option<&mut TcpStream> {
        if self.conn.is_none() {
            if self.retry_at.is_some_and(|at| Instant::now() < at) {
                return None;
            }
            match self.broker.map(open_reply) {
                Some(Ok((conn, reply))) => {
                    self.keyboard = reply.contains("\"keyboard\":true");
                    self.feedback = conn.try_clone().ok().map(spawn_feedback_reader);
                    self.conn = Some(conn);
                    self.retry_at = None;
                    tracing::info!("usbridge: connected to the USB broker");
                }
                Some(Err(e)) => {
                    tracing::warn!(
                        error = %e,
                        "usbridge: USB broker unreachable — the device does not reach this machine"
                    );
                    self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
                }
                None => self.retry_at = Some(Instant::now() + RETRY_INTERVAL),
            }
        }
        self.conn.as_mut()
    }

    fn send(&mut self, bytes: &[u8]) -> bool {
        let Some(conn) = self.connect() else {
            return false;
        };
        if let Err(e) = conn.write_all(bytes) {
            tracing::warn!(error = %e, "usbridge: USB broker connection lost");
            self.close();
            self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
            return false;
        }
        true
    }

    fn close(&mut self) {
        if let Some(conn) = self.conn.take() {
            let _ = conn.shutdown(Shutdown::Both);
        }
        self.feedback = None;
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.close();
    }
}

fn spawn_feedback_reader(mut conn: TcpStream) -> Receiver<(u8, u8, Vec<u8>)> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("usbridge-feedback".into())
        .spawn(move || {
            while let Some(msg) = read_feedback(&mut conn) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
    rx
}

/// The session's keyboard on the broker. Closing it releases what it holds there.
pub struct Keyboard {
    link: Option<Link>,
}

impl Default for Keyboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Keyboard {
    pub fn new() -> Self {
        Self {
            link: keyboard_via_broker().then(|| Link::to(broker_addr())),
        }
    }

    /// Forwards `Input::Keyboard` and `Input::Text` events to the broker, leaving everything
    /// else (and any keyboard/text events when the broker is unreachable) in `events`.
    pub fn forward(&mut self, events: &mut Vec<Input>) {
        let Some(link) = self.link.as_mut() else {
            return;
        };
        if link.connect().is_none() || !link.keyboard {
            return;
        }
        let taken = std::mem::take(events);
        let mut text = String::new();
        let mut text_events: Vec<Input> = Vec::new();
        let flush = |link: &mut Link,
                     text: &mut String,
                     text_events: &mut Vec<Input>,
                     rest: &mut Vec<Input>| {
            if text.is_empty() {
                return;
            }
            if !link.send(&frame(KIND_TEXT, 0, text.as_bytes())) {
                rest.append(text_events);
            }
            text.clear();
            text_events.clear();
        };
        for ev in taken {
            match ev {
                Input::Text(s) => {
                    text.push_str(&s);
                    text_events.push(Input::Text(s));
                }
                Input::Keyboard {
                    key,
                    modifiers,
                    down,
                    ..
                } => {
                    flush(link, &mut text, &mut text_events, events);
                    let key_code = (key & 0xFF) as u8;
                    let key_msg = [key_code, modifiers, u8::from(down)];
                    if key > 0xFF || !link.send(&frame(KIND_KEY, 0, &key_msg)) {
                        events.push(Input::Keyboard {
                            key,
                            modifiers,
                            flags: 0,
                            down,
                        });
                    }
                }
                other => {
                    flush(link, &mut text, &mut text_events, events);
                    events.push(other);
                }
            }
        }
        flush(link, &mut text, &mut text_events, events);
    }
}

/// The session's raw HID devices.
pub struct RawHid {
    link: Link,
}

impl Default for RawHid {
    fn default() -> Self {
        Self::new()
    }
}

impl RawHid {
    pub fn new() -> Self {
        Self {
            link: Link::to(broker_addr()),
        }
    }

    pub fn forward(&mut self, raw_frame: &[u8]) {
        self.link.send(raw_frame);
    }
}

/// The session's gamepads as virtual pads on the broker's side.
pub struct Pads {
    link: Link,
    live: u16,
    arrivals: HashMap<u8, Vec<u8>>,
}

impl Default for Pads {
    fn default() -> Self {
        Self::new()
    }
}

impl Pads {
    pub fn new() -> Self {
        Self {
            link: Link::to(broker_addr()),
            live: 0,
            arrivals: HashMap::new(),
        }
    }

    fn send(&mut self, bytes: &[u8]) -> bool {
        if self.link.conn.is_none() && self.link.connect().is_some() {
            let replay: Vec<Vec<u8>> = self.arrivals.values().cloned().collect();
            for a in replay {
                self.link.send(&a);
            }
        }
        self.link.send(bytes)
    }

    pub fn extension(&mut self, (kind, slot, data): (u8, u8, Vec<u8>)) {
        if u16::from(slot) >= MAX_PADS {
            return;
        }
        let f = frame(kind, slot, &data);
        if kind == KIND_PAD_ARRIVAL {
            self.send(&f);
            self.arrivals.insert(slot, f);
        } else if self.live & (1 << slot) != 0 {
            self.send(&f);
        }
    }

    /// Forwards `Input::Controller` events to the broker and removes them from `events`.
    pub fn forward(&mut self, events: &mut Vec<Input>) {
        events.retain(|ev| {
            let Input::Controller {
                id,
                active,
                buttons,
                left_trigger,
                right_trigger,
                sticks,
            } = *ev
            else {
                return true;
            };
            self.handle_state(id, active, buttons, left_trigger, right_trigger, sticks);
            false
        });
    }

    fn handle_state(
        &mut self,
        index: u16,
        active_mask: u16,
        buttons: u32,
        left_trigger: u8,
        right_trigger: u8,
        sticks: [i16; 4],
    ) {
        for slot in 0..MAX_PADS {
            let bit = 1 << slot;
            if self.live & bit != 0 && active_mask & bit == 0 {
                self.live &= !bit;
                self.arrivals.remove(&(slot as u8));
                self.send(&frame(KIND_PAD_GONE, slot as u8, &[]));
            }
        }
        if index >= MAX_PADS || active_mask & (1 << index) == 0 {
            return;
        }
        let state = pad_state(buttons, left_trigger, right_trigger, sticks);
        if self.send(&frame(KIND_PAD_STATE, index as u8, &state)) {
            self.live |= 1 << index;
        } else {
            self.live = 0;
        }
    }

    pub fn pump(&mut self, mut out: impl FnMut(Outgoing)) {
        let Some(rx) = self.link.feedback.as_ref() else {
            return;
        };
        while let Ok((kind, slot, body)) = rx.try_recv() {
            outgoing(kind, slot, &body).into_iter().for_each(&mut out);
        }
    }
}

fn pad_state(buttons: u32, left_trigger: u8, right_trigger: u8, sticks: [i16; 4]) -> [u8; 14] {
    let mut d = [0u8; 14];
    d[0..2].copy_from_slice(&(buttons as u16).to_le_bytes());
    d[2] = left_trigger;
    d[3] = right_trigger;
    d[4..6].copy_from_slice(&sticks[0].to_le_bytes());
    d[6..8].copy_from_slice(&sticks[1].to_le_bytes());
    d[8..10].copy_from_slice(&sticks[2].to_le_bytes());
    d[10..12].copy_from_slice(&sticks[3].to_le_bytes());
    d[12..14].copy_from_slice(&((buttons >> 16) as u16).to_le_bytes());
    d
}

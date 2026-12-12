# Protocol ID, Capability & Native API Reservations (Rubylight & Nightjar 7.0.0)

Status: design reservation table (Phase 0 contract). Rebased onto post-refactoring `origin/main` `955ef39598` (`v6.4.1`, ready for `6.4.2`).

This single document reserves every new control-stream message ID, input packet magic, `/serverinfo` element, RTSP `DESCRIBE` / `ANNOUNCE` attribute, launch parameter, `rubylight-native-api` v1 feature string, HTTP route, and `HostCapabilities::Feature` variant across Waves 1–3 of the 7.0.0 roadmap. Parallel implementer branches MUST NOT allocate IDs outside this table.

Follow `origin/main`'s official workflow skills when wiring any entry here:
- `.agents/skills/add-control-message/SKILL.md` (`python tools/scaffold.py control-message <name> --id 0x55XX`)
- `.agents/skills/add-native-endpoint/SKILL.md` (`python tools/scaffold.py native-endpoint <name> ...`)

## 1. Non-Negotiable Compatibility Invariants

1. **`PROTOCOL_VERSION` stays unchanged.** Stock Moonlight clients and older Nightjar builds negotiate and stream byte-for-byte as before; any client that opts into nothing new sees nothing new (`tests/host/tests/reconnect_tests/extension_tests.rs`).
2. **`rubylight_native_api::API_VERSION` stays `1`.** All native API changes are strictly additive: new endpoints under `/api/native/v1`, new optional response fields (`#[serde(default)]`), `#[serde(deny_unknown_fields)]` on request bodies, and `Unknown` catch-all enum variants. The existing `ErrorBody { error: ApiError { code, message, setting, retry_after_ms } }` envelope in `client/protocol/native-api/src/error.rs` is preserved intact (any new fields are optional additions inside `ApiError`).
3. **Capability-gated, never brand-gated.** Nightjar gates every feature strictly via `HostCapabilities::has(Feature::...)` (both Rust `client/protocol/policy/src/http/capabilities.rs` and Java `client/app/src/main/java/com/limelight/nvstream/http/HostCapabilities.java`), never on `Family::Rubylight` or version strings (`tools/arch_check.py` enforces this).
4. **Protocol changes land with their client side** in the same change (`rubylight-protocol`, `rubylight-wire`, `rubylight-native-api`, `nightjar-policy`, `nightjar-core`, `nightjar-desktop-*`, `nightjar-android` / Java, plus contract & `tests/interop/` tests).
5. **No collisions with reserved/foreign ranges** in `client/protocol/core/src/ids.rs`:
   - Existing `RUBYLIGHT_3_CONTROL_IDS = 0x5539..=0x5546` (`0x5542` remains reserved for cursor position), followed by `0x5547` (`transport_feedback::TRANSPORT_FEEDBACK_MESSAGE_TYPE`).
   - Foreign client range: `0x5506..=0x5510` (untouched; only adopted `0x5508`, `0x5510`).
   - DualSense haptics: `0x5601`; capability bit mask `HAPTICS_CAPABILITY = 0x8000` (all reserved IDs keep bit 15 clear).
   - Existing input magics up to `0x5500_0080` (`CONTROLLER_IDENTITY_MAGIC`), reserved touchpad magics `[0x5500_0009, 0x5500_000A]`.
6. **Per-route body limits**: `rust/host/web/src/native_api.rs` enforces a router-wide `DefaultBodyLimit::max(16 * 1024)` (16 KiB). Routes accepting larger JSON payloads (`PUT /hub/profiles/{id}` and `PUT /input/decks/{id}`, up to 64 KiB) MUST attach an explicit per-route `.layer(DefaultBodyLimit::disable())` and read the body via `axum::body::to_bytes(req.into_body(), 64 * 1024)`, rejecting oversize payloads with structured JSON `ErrorBody` (`ErrorCode::TooLarge`, `"too_large"`, HTTP `413`) instead of Axum's plain-text `LengthLimitError`.

## 2. Control-Stream Message IDs (`client/protocol/core/src/ids.rs`)

Add `pub const RUBYLIGHT_7_CONTROL_IDS: RangeInclusive<u16> = 0x5548..=0x554F;` (with `0x5548..=0x554E` active and `0x554F` in `RESERVED_CONTROL_IDS`) and extend `ids.rs` uniqueness/range tests.

| ID | Constant & Module (`client/protocol/core/src/`) | Item | Direction | Delivery | Summary |
| --- | --- | --- | --- | --- | --- |
| `0x5548` | `launch_curtain::LAUNCH_CURTAIN_STATE_MESSAGE_TYPE` | 03 `launch-curtain` | Host → Client | Reliable | Launch progress phase, launcher prompt metadata, curtain lift / timeout / error reason |
| `0x5549` | `frame_warp_v2::FRAME_WARP_V2_META_MESSAGE_TYPE` | 04 `frame-warp-2` | Host → Client | Unreliable | Frame Warp per-frame meta: camera confidence, HUD stability, gyro packet and gain, edge fill and HUD probe hints. Frame Warp 2 replaces Frame Warp 1: `0x5543` keeps its ID but carries only the 12-byte version 2 request (`frame_warp_v2::RequestV2`; a host ignores the 8-byte version 1 request), `0x5544`..`0x5546` keep their layouts |
| `0x554A` | `stream_dvr::DVR_STATE_MESSAGE_TYPE` | 05 `stream-dvr` | Bidirectional | Reliable | Instant-replay clip save / manual record toggle and host DVR ring status / clip result |
| `0x554B` | `quick_suspend::QUICK_SUSPEND_MESSAGE_TYPE` | 08 `quick-suspend` | Bidirectional | Reliable | Freeze / unfreeze active game process tree, state confirmation, refusal reason |
| `0x554C` | `party_audio::PARTY_AUDIO_CONTROL_MESSAGE_TYPE` | 10 `couch-party-audio` | Bidirectional | Reliable | Live per-guest audio mix, voice ducking, and local/remote speaker balance |
| `0x554D` | `input_deck::INPUT_DECK_ACTION_MESSAGE_TYPE` | 13 `client-input-deck` | Bidirectional | Reliable | Radial/chord action trigger, virtual pad slot profile switch, active layer sync |
| `0x554E` | `coherence::COHERENCE_WINDOW_MESSAGE_TYPE` | 14 `coherence-workstation` | Bidirectional | Reliable | Multi-window list, active window focus/bounds/DPI change, close/minimize command |
| `0x554F` | *(Reserved in `RESERVED_CONTROL_IDS`)* | 7.0.x headroom | — | — | Kept free and asserted unused in `ids.rs::tests::reserved_ids_stay_free` |

## 3. Input Packet Magics (`client/protocol/core/src/ids.rs`)

| Magic (`u32` LE) | Constant & Module | Item | Direction | Summary |
| --- | --- | --- | --- | --- |
| `0x5500_0081` | `input_deck::INPUT_DECK_VIRTUAL_AXIS_MAGIC` | 13 `client-input-deck` | Client → Host | High-rate virtual analog stick / radial dial / gyro-mapped axis routed to `rubylight-vgamepad` VHF slots (no unsigned KMDF) |

## 4. `/serverinfo` Elements, RTSP `DESCRIBE` / `ANNOUNCE`, and Launch Parameters

All fields appear in `rust/core/media-policy/src/extensions.rs` (`Offered`) only when the host has the capability enabled and ready.

| Item | `/serverinfo` Element | Value | `DESCRIBE` Line | Launch / `ANNOUNCE` Opt-In |
| --- | --- | --- | --- | --- |
| 03 `launch-curtain` | `LaunchCurtainVersion` | `1` | `a=x-rl-control:0x5548` | Launch `rlLaunchCurtain=1` |
| 04 `frame-warp-2` | `FrameWarpProtocol` *(replaces `FrameWarpVersion`, which 7.0 hosts no longer send)* | `2` | `a=x-rl-control:0x5549` *(with `0x5543..0x5546`)* | Request `0x5543` version 2 (12 bytes) |
| 05 `stream-dvr` | `StreamDvrVersion` | `1` | `a=x-rl-control:0x554A` | Control `0x554A` or Native API |
| 06 `hdr-sdr-tonemap` | `HdrToneMapVersion` | `1` | `a=x-rl-video.sdrToneMap:1` | Launch `rlSdrToneMap=auto\|bt2390\|off` |
| 08 `quick-suspend` | `QuickSuspendVersion` | `1` | `a=x-rl-control:0x554B` | Control `0x554B` or Native API |
| 09 `host-hub-sync` | *(via `NativeApiVersion`)* | `1` | *(none)* | Native API v1 `hub.sync` |
| 10 `couch-party-audio` | `PartyAudioVersion` | `1` | `a=x-rl-control:0x554C` | Launch `rlPartyAudio=1` + control `0x554C` |
| 11 `stream-doctor` | *(via `NativeApiVersion`)* | `1` | *(reuses `0x5536`, `0x5538`, `0x5539`, `0x553D`)* | Native API v1 `stream.doctor_v2` |
| 12 `phone-safe-area` | *(client-only)* | — | *(reuses existing `0x5532` reconfigure)* | None |
| 13 `client-input-deck` | `InputDeckVersion` | `1` | `a=x-rl-control:0x554D` | Launch `rlInputDeck=1` + control `0x554D` |
| 14 `coherence-workstation` | `CoherenceVersion` | `1` | `a=x-rl-control:0x554E` | Launch `rlCoherence=1` |
| 15 `away-wake-relay` | `AwayWakeRelayVersion` | `1` | *(none; `rubylight-traverse` peer relay)* | Native API v1 `wake.relay` |

## 5. Native API v1 Features & Routes (`client/protocol/native-api/src/` & `rust/host/web/src/native_api/`)

All routes live under `/api/native/v1`, authenticate paired device TLS certificates, verify device permissions on every call, and use `client/protocol/native-api/src/error.rs` status codes (`not_paired` → `403`, `permission_required` → `403`, `not_session_owner` → `409`, `not_writable` → `409`, `too_large` → `413`).

| Item | `feature::*` Constant & Wire String | Routes | Required Permission |
| --- | --- | --- | --- |
| 03 `launch-curtain` | `LAUNCH_CURTAIN = "session.launch_curtain"` | `GET /session/curtain`, `POST /session/curtain/dismiss` | `view` (read), `launch` (dismiss) |
| 05 `stream-dvr` | `STREAM_DVR = "stream.dvr"` | `GET /dvr`, `POST /dvr/clip`, `POST /dvr/record`, `GET /dvr/clips`, `DELETE /dvr/clips/{id}` | `view` (read), `launch` (clip/record), `host_control` (delete) |
| 06 `hdr-sdr-tonemap` | `STREAM_SETTINGS = "stream.settings"`, `HDR_SDR_TONEMAP = "video.sdr_tonemap"` | **New** `GET /stream/settings`, `POST /stream/settings` (`client/protocol/native-api/src/stream.rs`, `rust/host/web/src/native_api/stream_settings.rs`) | `launch` |
| 08 `quick-suspend` | `QUICK_SUSPEND = "session.quick_suspend"` | `GET /session/suspend`, `POST /session/suspend`, `POST /session/resume` | `view` (read), `launch` (owner) or `host_control` |
| 09 `host-hub-sync` | `HUB_SYNC = "hub.sync"` | `GET /hub/snapshot`, `PUT /hub/profiles/{id}` *(64 KiB body limit)*, `DELETE /hub/profiles/{id}`, `GET /hub/covers/{app_id}` | `list` (read), `launch` (own device profiles) |
| 10 `couch-party-audio` | `AUDIO_PARTY = "audio.party"` | `GET /audio/party`, `POST /audio/party` | `view` (read), `launch` or active guest (own slot) |
| 11 `stream-doctor` | `STREAM_DOCTOR_V2 = "stream.doctor_v2"` | `GET /stream/doctor`, `POST /stream/doctor/apply` | `view` (read), `launch` (apply safe recommendation) |
| 13 `client-input-deck` | `INPUT_DECK = "input.deck"` | `GET /input/decks`, `PUT /input/decks/{id}` *(64 KiB body limit)*, `DELETE /input/decks/{id}`, `POST /input/decks/active` | `launch` (own device decks) |
| 14 `coherence-workstation` | `COHERENCE = "session.coherence"` | `GET /session/windows`, `POST /session/windows/select`, `POST /session/windows/action` | `view` (list), `launch` (select/action) |
| 15 `away-wake-relay` | `WAKE_RELAY = "wake.relay"` | `GET /wake/relay`, `POST /wake/relay/enroll` (`/wake/relay/wake` stays reserved, unused: a device asks a relay over Traverse) | `host_control` (enroll), `launch` (keys) |

## 6. Nightjar `HostCapabilities::Feature` Mapping

Every new capability is added in lockstep to `client/protocol/policy/src/http/capabilities.rs` (`Feature`, `Feature::ALL`, `Evidence`, `with_native`) AND `client/app/src/main/java/com/limelight/nvstream/http/HostCapabilities.java`, backed by recorded fixtures in `client/app/src/test/resources/protocol/capabilities/` verified by `client/protocol/client/tests/capabilities_contract.rs`.

| Item | Rust `Feature` / Java `HostCapabilities.Feature` | Proven By |
| --- | --- | --- |
| 03 | `LaunchCurtain` / `LAUNCH_CURTAIN` | `LaunchCurtainVersion >= 1` or native `session.launch_curtain` |
| 04 | `FrameWarp` / `FRAME_WARP` *(no new feature)* | `FrameWarpProtocol >= 2`; `FrameWarpVersion` without it is `Unsupported(UpdateHost)` |
| 05 | `StreamDvr` / `STREAM_DVR` | `StreamDvrVersion >= 1` and native `stream.dvr` |
| 06 | `HdrSdrToneMap` / `HDR_SDR_TONEMAP` | `HdrToneMapVersion >= 1` or native `video.sdr_tonemap` |
| 08 | `QuickSuspend` / `QUICK_SUSPEND` | `QuickSuspendVersion >= 1` and native `session.quick_suspend` |
| 09 | `HubSync` / `HUB_SYNC` | Native `hub.sync` |
| 10 | `PartyAudio` / `PARTY_AUDIO` | `PartyAudioVersion >= 1` and native `audio.party` |
| 11 | `StreamDoctorV2` / `STREAM_DOCTOR_V2` | Native `stream.doctor_v2` |
| 13 | `InputDeck` / `INPUT_DECK` | `InputDeckVersion >= 1` and native `input.deck` |
| 14 | `Coherence` / `COHERENCE` | `CoherenceVersion >= 1` and native `session.coherence` |
| 15 | `AwayWakeRelay` / `AWAY_WAKE_RELAY` | `AwayWakeRelayVersion >= 1` and native `wake.relay` |

## 7. Items Requiring Zero Wire Changes

- **Wave 0 (`01`, `02`)**, **Wave 1 (`07`, `21`, `27`, `28`, `29`)**, **Wave 2 (`12`, `24`)**, **Wave 4 (`16`, `17`)**, and **Wave 5 (`18`, `19`, `20`)** require zero new control message IDs or wire protocol changes (`12` reuses existing `0x5532` reconfigure; `24` reuses existing `0x553A` TLS USB tunnel).

## 8. Vibepollo Interop & Adopted Wire Contracts (`22`, `23`, `25`, `26`)

Zero collision with `RUBYLIGHT_7_CONTROL_IDS = 0x5548..=0x554F`, `INPUT_DECK_VIRTUAL_AXIS_MAGIC = 0x5500_0081`, or `OTHER_CLIENTS_CONTROL_IDS = 0x5506..=0x5510`:

| Item | Surface / ID | Exact Wire Contract & Collision Safeguard |
| --- | --- | --- |
| **22** | `/launch`, `/resume` XML `<clientWarning>` & `<clientWarningMessage>`; query `&psmap=<mask>` | Depth-2 `<root>` XML emitted ONLY on HTTP 200 `<gamesession>1` or `<resume>1` (sanitized: `<=16 KiB`, no DTD, no duplicates, plain text, strip `Cc`/`Cf` except ZWJ/ZWNJ, `<=3` `\n`, `<=512` UTF-8 bytes); `&psmap=` masks `LI_CTYPE_PS` slots by `gcmap & 0xFFFF`. `"gpu_encoder_percent"` added inside existing `/api/native/v1/hardware-metrics`. |
| **23** | RTSP `a=x-ss-audio-codec-offer:AC3\|EAC3`, `a=x-ss-audio-codec-accept:AC3\|EAC3`, response `X-SS-Audio-Codec` | Used ONLY when `a=x-rl-audio.codecs` is absent and channels in `{2, 6}`; case-insensitive response confirms Dolby (`32 ms`, unchunked `4096 + 64` B receive/RS cap, NO `assemble_frames()` / `ChunkHeader`). |
| **25** | Control `0x5602` (unreliable ENet ch `0x08`, 992 B), `x-ml-general.featureFlags` bit `0x08`, PS cap `0x4000` (`type == 0x02`), Input `0x5500_0009` (20 B) | **Strict `0x5500_0009` length disambiguation:** `20 B` (`declared==16`) -> Vibepollo `ControllerSpeakerBinding` (ONLY with `ml_features & 0x08` + encrypted proto 13); `40 B` (`declared==36`) -> Foundation `Touchpad` (ONLY with `native_touchpad`). **`0x4000` scoping:** PS speaker ONLY on `type == 0x02`; `type == 0x04` keeps `LI_CCAP_STEAM_ATTRIBUTES`. Client NEVER emits `0x5500_0009`/`0x08`/`0x4000` if host offers `0x5533` in `a=x-rl-control` OR Foundation `x-ss-general.featureFlags & 0x10`. `0x5602` is right beside `0x5601`, bit-15 clear. |
| **26** | Existing `0x5500_0008`, `0x5504`, `0x5505` | Reuses already-registered `STEAM_ATTRIBUTES_MAGIC` (`0x5500_0008`), `STEAM_HAPTIC_MESSAGE_TYPE` (`0x5504`), and `STEAM_SETTINGS_MESSAGE_TYPE` (`0x5505`) for physical Steam Controller (2026) (`28de:1302`/`1304`), preserving `0x40_0000` Switch 2 C-button vs `LEFT_GRIP_TOUCH_FLAG` guard. |

## 9. Item 30: Automatic mouse mode

[`30-automatic-mouse-mode.md`](30-automatic-mouse-mode.md) allocates **no control message id**. It extends the cursor shape extension (`0x5540`..`0x5542`, [`cursor-shape.md`](../../client/docs/protocol/cursor-shape.md)) to version 3:

| Surface | Reservation | Notes |
| --- | --- | --- |
| `/serverinfo` `CursorShapeVersion` | value `3` (`cursor_shape::SERVERINFO_VERSION`) | A host that sends 3 also speaks 1 and 2. DESCRIBE is unchanged (`a=x-rl-control:0x5540,0x5542` under the existing rules). |
| `0x5540` request, v2 `flags` | bit 1 `CURSOR_REQUEST_FLAG_WANT_STATE` | Valid only with bit 0 (positions); a version 2 host ignores it. Bits 2..7 stay 0. |
| `0x5542` version 2 | 20-byte cursor state (`cursor_shape::CursorState`): `0 version = 2`, `1 flags` (bit 0 `VISIBLE`, bit 1 `CLIPPED`, bit 2 `COMPOSITED`), `2 x_norm u16`, `4 y_norm u16`, `6 reserved u16`, `8 seq u32`, `12..20` clip left/top/right/bottom `u16` (inclusive, normalized like positions) | Sent only to a client that set bit 1. Position-only changes go unreliable; changes of a flag or the clip go both unreliable and reliable with the same `seq`. `0x5542` keeps its id (`ids.rs`: "cursor position and state"). |
| `HostCapabilities::Feature` | `AutomaticMouse` / Java `AUTOMATIC_MOUSE` | Proven by `CursorShapeVersion >= 3`. |

## 10. Rubylight 7.4 Parity Reservations ([`30-r71-parity.md`](30-r71-parity.md))

Reserved originally 2026-11-29 and reconciled for Rubylight 7.4.0. Same invariants as §1: `PROTOCOL_VERSION` and `API_VERSION = 1` unchanged, every client extra gated by `HostCapabilities`, a client that asks for nothing new sees nothing new, and each entry lands with its client side. Names marked *(in code)* are implemented in Wave 1.

### 10.1 Control-Stream Message IDs (`client/protocol/core/src/ids.rs`)

Add `pub const RUBYLIGHT_71_CONTROL_IDS: RangeInclusive<u16> = 0x5550..=0x555F;` when the first `0x555x` message lands, extend `reserved_ids_stay_free` to accept the new range, and add a range test listing one id per line. Verified free: `CONTROL_IDS` and `RESERVED_CONTROL_IDS` hold nothing in `0x5550..=0x555F`; every id keeps bit 15 (`HAPTICS_CAPABILITY`) clear and stays out of `OTHER_CLIENTS_CONTROL_IDS = 0x5506..=0x5510`. Note: Automatic mouse mode shipped in 7.2.0 via `CursorShapeVersion` 3 (§9) without consuming `0x5554`.

| ID | Constant & Module (`client/protocol/core/src/`) | Wave / Item | Direction | Delivery | Summary |
| --- | --- | --- | --- | --- | --- |
| `0x0350` | *(stock, Sunshine family)* `SS_LTR_FRAME_ACK`, already sent by `client/protocol/client/src/control/wire.rs::ptype::LTR_FRAME_ACK` | W1 acked long-term references | Client → Host | Reliable (urgent channel) | **No new id.** Register it in `CONTROL_IDS` as `"LTR frame ack"`; the host honours it and marks LTR frames via `extra_flags` bit `0x1` when the client opts in with `rlLtrAck=1`. |
| `0x5550` | `stream_stats::STREAM_STATS_MESSAGE_TYPE` | W4 live statistics | Host → Client | Unreliable, 1 Hz | Host stage p50/p95 (capture, convert, encode, packetize, send), encoder bitrate, FEC scheme and percentage, bitrate controller verdict. Drives the HUD and the statistics file. |
| `0x5551` | `recovery_anchor::RECOVERY_ANCHOR_MESSAGE_TYPE` | W1/W4 recovery gate | Host → Client | Reliable | `{frame_index: u32, kind: u8}`: IDR, acknowledged-LTR anchor, intra-refresh wave start, intra-refresh wave close. Lets the client's recovery gate lift only on a proven anchor. |
| `0x5552` | `display_disturbance::DISPLAY_DISTURBANCE_MESSAGE_TYPE` | W2 display immunity | Host → Client | Reliable | `{phase: u8 (disturbed, recovering, recovered, failed), cause: u8, hold_ms: u16}`: the PC's display changed under the stream; the client holds the last picture and shows a quiet notice instead of a black frame. |
| `0x5553` | `pad_audio::PAD_AUDIO_MESSAGE_TYPE` | W3 DualSense pad audio | Host → Client | Unreliable | `{slot: u8, seq: u16, opus}`: four-channel 48 kHz Opus (speaker pair, haptic voice-coil pair) for one controller slot. Beside, not replacing, `0x5601` haptics and `0x5602` speaker PCM. |
| `0x5554` | *(Free — Automatic mouse mode shipped via §9 `CursorShapeVersion` 3)* | — | — | — | Kept free. |
| `0x5555` | `copilot::COPILOT_MESSAGE_TYPE` | W3 co-pilot | Bidirectional | Reliable | Join, leave and state of a co-pilot: a second device's controller merged into an existing player slot. |
| `0x5556` | `access::ACCESS_UPDATE_MESSAGE_TYPE` | W5 expiring access | Host → Client | Reliable | `{remaining_s: u32 (0 = permanent), grants: u32, warning: u8 (none, five_minutes, one_minute, ended)}`. |
| `0x5557` | `glass_clock::GLASS_CLOCK_MESSAGE_TYPE` | W4 glass clock | Client → Host | Unreliable, 1 Hz | Client on-glass present samples (p50/p95 decode-to-glass, unshown count, estimate flag) so host statistics show the whole path. |
| `0x5558..=0x555F` | *(Reserved in `RESERVED_CONTROL_IDS`)* | Headroom | — | — | Asserted unused in `ids.rs::tests::reserved_ids_stay_free`. |

### 10.2 Video Header Bits & Input Magics

| Surface | Value | Wave / Item | Summary |
| --- | --- | --- | --- |
| Video packet header byte 26, flag `0x20` *(in code)* | multi-FEC / GF(2^16) block | W1 GF(2^16) FEC | Set only on streams whose ANNOUNCE chose GF(2^16); stock streams keep the byte unchanged. |
| Video packet header byte 25, flag `0x01` *(in code)* | `EXTRA_FLAG_LTR_FRAME` | W1 acked LTR | Set on AMF long-term reference frames when `rlLtrAck=1` is negotiated, prompting clients to send `0x0350` (`SS_LTR_FRAME_ACK`). |
| Input magics | *(none)* | — | Reuses existing magics (`0x5500_0002` touch, `0x5500_0009`/`0x5500_000A` touchpad, `0x5500_0004`..`0x5500_0007` controller, `0x5500_0080` identity). Next free stays `0x5500_0082`. |

### 10.3 `/serverinfo` Elements, RTSP `DESCRIBE` / `ANNOUNCE`, and Launch Parameters

All fields are filled from `rust/core/media-policy/src/extensions.rs` (`Offered`) only when the host has the capability on and ready.

| Item | `/serverinfo` Element | Value | `DESCRIBE` Line | `ANNOUNCE` / Launch Opt-In |
| --- | --- | --- | --- | --- |
| W1 GF(2^16) FEC | `FecGf16Version` *(in code)* | `1` | `a=x-rl-video.fecGf16:1` *(in code)* | ANNOUNCE `x-rl-video[0].fecGf16:1` *(in code)* |
| W1 Hi-Res PCM | `AudioHiResPcmVersion` *(in code)* | `1` | `a=x-rl-audio.pcmFormats:<maxHz>,<maxBits>` *(in code)* | ANNOUNCE `x-rl-audio.pcmFormat:<Hz>,<bits>` *(in code)* |
| W1/W3 loss-gated audio redundancy | *(rides `AudioHiResPcmVersion`)* | — | *(none)* | ANNOUNCE `x-rl-audio.redundancy:1` *(in code)*; gating reads the existing loss statistics (`0x0201`) and transport feedback (`0x5547`) |
| W1 SPAKE2 pairing | `PairingPakeVersion` *(in code)* | `1` | *(none)* | HTTPS routes in §10.5 |
| W1 ChaCha20-Poly1305 / AEAD audio | `SessionCiphers` *(in code)* | mask: `1` AES-128-GCM (implied), `2` ChaCha20-Poly1305, `4` AEAD audio and microphone | `a=x-rl-cipher:<mask>` | ANNOUNCE `x-rl-cipher.choice:<one bit>`, `x-rl-audio.aead:1`. ChaCha key: HKDF-SHA256(ikm = `rikey`, salt = `rikeyid` big-endian, info = `"rubylight chacha20-poly1305 v1"`), 32 bytes |
| W1 acked long-term references | `LtrAckVersion` *(in code)* | `1` | *(stock `0x0350`)* | Launch `rlLtrAck=1` |
| W1/W4 recovery anchors | `RecoveryAnchorVersion` | `1` | `a=x-rl-control:0x5551` | Launch `rlRecoveryAnchor=1` |
| W2 display immunity notice | `DisplayNoticeVersion` | `1` | `a=x-rl-control:0x5552` | Launch `rlDisplayNotice=1` |
| W2 physical display size (EDID DPI) | `DisplayPhysicalSizeVersion` | `1` | *(none)* | Launch `rlDisplayMm=<w>x<h>` (millimetres, each `50..=3000`; anything else is refused at launch) |
| W3 DualSense pad audio | `PadAudioVersion` | `1` | `a=x-rl-control:0x5553` | Launch `rlPadAudio=1` |
| W3 co-pilot | `CopilotVersion` | `1` | `a=x-rl-control:0x5555` | Launch `rlCopilot=1` |
| W4 live statistics & glass clock | `StreamStatsVersion` | `1` | `a=x-rl-control:0x5550,0x5557` | Launch `rlStreamStats=1` |
| W4 all monitors | `AllMonitorsVersion` | `1` | *(none)* | Launch `rlCaptureAll=1` (desktop streams only; refused with an app) |
| W4 match window | *(reuses `0x5532` reconfigure + `DisplayScaleVersion`)* | — | — | None |
| W5 expiring access | *(via native `session.access`)* | — | `a=x-rl-control:0x5556` | Launch `rlAccessNotice=1` |
| W5 Request Access | `RequestAccessVersion` | `1` | *(none)* | HTTPS routes in §10.5 |

### 10.4 Native API v1 Features & Routes (`client/protocol/native-api/src/`, `rust/host/web/src/native_api/`)

All under `/api/native/v1`, same authentication, permission and error rules as §5.

| Item | `feature::*` Constant & Wire String | Routes | Required Permission |
| --- | --- | --- | --- |
| W5 host events | `HOST_EVENTS = "host.events"` | `GET /events` (SSE, `text/event-stream`, `?since=<seq>`, `Last-Event-ID`) | `view` (events of the caller's own sessions), `host_control` (all) |
| W5 expiring access | `SESSION_ACCESS = "session.access"` | `GET /session/access` | any paired device (its own grant) |
| W5 Request Access approval | `ACCESS_REQUESTS = "access.requests"` | `GET /access/requests`, `POST /access/requests/{id}/approve`, `POST /access/requests/{id}/deny` | `host_control` |
| W5 take turns | `TAKE_TURNS = "session.take_turns"` | `GET /session/accounts`, `POST /session/accounts/switch` | `launch` |
| W5 shared stream overrides | `SHARED_OVERRIDES = "stream.shared_overrides"` | `GET /stream/overrides`, `PUT /stream/overrides/shared` *(64 KiB body limit, §1.6)*, `DELETE /stream/overrides/shared` | `list` (read), `launch` (write the caller's own), `host_control` (write for every device) |
| W4 live statistics | `STREAM_STATS = "stream.stats"` | `GET /stream/stats` | `view` or `launch` |
| W2/W4 display map | `DISPLAY_MAP = "display.map"` | `GET /display/map` | `view` |

### 10.5 Other HTTP Routes

| Route | Port / Auth | Item | Summary |
| --- | --- | --- | --- |
| `POST /access/v1/pake/start`, `POST /access/v1/pake/finish` | HTTPS stream port; unpaired TLS client certificate | W1 SPAKE2 pairing | Certificate-fingerprint-bound SPAKE2 PIN exchange; 5 attempts per PIN, then the PIN is void. |
| `POST /access/v1/request`, `GET /access/v1/request/{id}` | HTTPS stream port; unpaired TLS client certificate | W5 Request Access | A device asks to pair without a PIN; the answer carries a six-digit device code shown on both screens; the admin approves in the console or from a device with `host_control`. |
| `GET /api/v1/events` | Console: sign-in or API token scope `events` | W5 host events | SSE stream of host lifecycle events. The first versioned console route: its JSON is additive-only within `schema_version`. |
| `GET /api/hooks`, `POST /api/hooks`, `POST /api/hooks/delete`, `POST /api/hooks/test` | Console: sign-in or token scope `hooks` | W5 command hooks | Command hooks beside `/api/webhooks`; an `elevated` hook needs the CLI opt-in (`butterpollo.exe hooks allow-elevated on`), never the console or the API. |
| `POST /api/holds/{token}/release` | Console: sign-in or token scope `hooks` | W5 launch holds | A hook or automation releases a launch it holds. |
| `GET /api/displays/map`, `POST /api/displays/map` | Console | W5 display map | Interactive arrangement of physical and virtual displays, journaled like every display change. |
| `POST /api/perf/record`, `GET /api/perf/records`, `GET /api/perf/records/{id}`, `DELETE /api/perf/records/{id}` | Console | W5 performance recorder | Start and stop a timing record of a live stream; list, read and delete records. |
| `GET /api/controllers/live` | Console | W5 controller view | SSE stream of the live controller state for the console's controller view. |
| `GET /api/access/requests`, `POST /api/access/requests/{id}/approve`, `POST /api/access/requests/{id}/deny`, `POST /api/clients/access` | Console | W5 Request Access, expiring access | Approve or deny waiting devices; set a device's access expiry. |
| `GET /play/ws`, `GET /guest/ws` | Browser play | W4 WebSocket fallback | WebSocket transport for browser play where WebRTC's UDP is blocked. |

### 10.6 Host Event Names (`GET /api/v1/events`, `GET /api/native/v1/events`, hooks)

Existing webhook names stay as they are (`pairing.paired`, `pairing.unpaired`, `app.started`, `app.stopped`, `power.restart`, `power.shutdown`, `webhook.test`, … in `rust/core/session/src/webhook.rs`). New names: `stream.started`, `stream.ended`, `game.launching` (holdable), `access.requested`, `access.expiring`, `access.ended`, `host.sleeping`, `host.waking`, `display.disturbed`, `display.recovered`, `console.switching` (take turns).

### 10.7 Nightjar `HostCapabilities::Feature` Mapping

Added in lockstep to `client/protocol/policy/src/http/capabilities/types.rs` (`Feature`, `Feature::ALL`, `Evidence`), `capabilities.rs` (`with_native`) and `HostCapabilities.java`, with recorded fixtures in `client/app/src/test/resources/protocol/capabilities/`.

| Item | Rust `Feature` / Java `HostCapabilities.Feature` | Proven By |
| --- | --- | --- |
| W1 | `Gf16Fec` / `GF16_FEC` | `FecGf16Version >= 1` |
| W1 | `HiResPcm` / `HI_RES_PCM` | `AudioHiResPcmVersion >= 1` |
| W1 | `AudioRedundancy` / `AUDIO_REDUNDANCY` | `AudioHiResPcmVersion >= 1` |
| W1 | `PakePairing` / `PAKE_PAIRING` | `PairingPakeVersion >= 1` |
| W1 | `ChaChaCipher` / `CHACHA_CIPHER` | `SessionCiphers & 2` |
| W1 | `AeadAudio` / `AEAD_AUDIO` | `SessionCiphers & 4` |
| W1 | `AckedLtr` / `ACKED_LTR` | `LtrAckVersion >= 1` |
| W1/W4 | `RecoveryAnchor` / `RECOVERY_ANCHOR` | `RecoveryAnchorVersion >= 1` |
| W2 | `DisplayNotice` / `DISPLAY_NOTICE` | `DisplayNoticeVersion >= 1` |
| W2 | `DisplayPhysicalSize` / `DISPLAY_PHYSICAL_SIZE` | `DisplayPhysicalSizeVersion >= 1` |
| W3 | `PadAudio` / `PAD_AUDIO` | `PadAudioVersion >= 1` |
| W3 | `Copilot` / `COPILOT` | `CopilotVersion >= 1` |
| W4 | `StreamStats` / `STREAM_STATS` | `StreamStatsVersion >= 1` (native `stream.stats` adds the snapshot route) |
| W4 | `AllMonitors` / `ALL_MONITORS` | `AllMonitorsVersion >= 1` |
| W2/W4 | `DisplayMap` / `DISPLAY_MAP` | native `display.map` |
| W5 | `HostEvents` / `HOST_EVENTS` | native `host.events` |
| W5 | `ExpiringAccess` / `EXPIRING_ACCESS` | native `session.access` |
| W5 | `RequestAccess` / `REQUEST_ACCESS` | `RequestAccessVersion >= 1` (approving from a device also needs native `access.requests` and `host_control`) |
| W5 | `TakeTurns` / `TAKE_TURNS` | native `session.take_turns` and `launch` |
| W5 | `SharedStreamOverrides` / `SHARED_STREAM_OVERRIDES` | native `stream.shared_overrides` |

### 10.8 Items Requiring Zero Wire Changes

Deterministic bitrate simulator (W1), direct encoding in the virtual display driver and its fallback (landed in 7.1.0), 24H2 wide colour gamut, AMF colour range probe, NVIDIA Instant Replay pause and the HDR Vulkan layer (W2), UMDF2 virtual peripherals, Linux pro audio and voice chat routing (W3), native decoders, the recovery gate's local decisions, present-mode and present-timing choices, the foldable split and companion panel and WebGPU HDR (W4), the three-mode controller mouse, tiered Hold-Select, and the user CLI and shortcuts (W5) change no wire format. The AMF range probe changes only what the stream's own bitstream signals (VUI `video_full_range_flag`), which every client already reads.

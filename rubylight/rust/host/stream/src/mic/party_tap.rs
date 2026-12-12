//! Multi-talker microphone voice tap feeding `PartyHub`'s lock-free `PartyVoiceBus`.
//!
//! `mic.rs` keeps its existing single-speaker virtual microphone handover for Windows in-game
//! VoIP, while this tap decodes every authenticated party participant's microphone stream into
//! its own lock-free `PartyVoiceSlot` ring so couch party chat supports simultaneous multi-talker
//! mixing without ever taking a lock on any stream's audio thread.

use crate::{
    state::{Session, Shared},
    stream::party_audio::PartyHub,
};
use butterpollo_session::mic::{Arrival, Sequencer};
use butterpollo_win_io::audio::OpusDecoder;
use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

const IDLE_VOICE: Duration = Duration::from_millis(600);

struct Talker {
    bus_index: usize,
    slot_id: u32,
    sequencer: Sequencer,
    decoder: Option<OpusDecoder>,
    last_packet: Instant,
    last_owner_check: Instant,
    idle: bool,
}

/// Per-receiver tap state owned exclusively by the microphone receiver thread (no locks).
#[derive(Default)]
pub(super) struct PartyTap {
    talkers: HashMap<String, Talker>,
    pcm: Vec<f32>,
}

impl PartyTap {
    /// Decodes `opus` for `session` and pushes mono 48 kHz PCM into its lock-free `PartyVoiceSlot`.
    /// Runs before `mic.rs`'s single-speaker handover refusal so concurrent talkers are mixed in
    /// couch party audio.
    pub(super) fn on_packet(
        &mut self,
        h: &Shared,
        directory: &Path,
        native: bool,
        session: &Session,
        sequence: u16,
        opus: &[u8],
    ) {
        if !native || opus.is_empty() {
            return;
        }
        // Fast path: reuse cached `(bus_index, slot_id)` verified lock-free against `PartyVoiceBus`
        // so normal 20 ms voice packets never take `PartyHub::inner`'s mutex.
        let (bus_index, slot_id) = match self.talkers.get(&session.launch.id) {
            Some(existing)
                if h.party_audio
                    .voice_bus()
                    .slot(existing.bus_index)
                    .is_some_and(|slot| slot.occupied() && slot.slot_id() == existing.slot_id) =>
            {
                (existing.bus_index, existing.slot_id)
            }
            _ => {
                let Some(resolved) = h.party_audio.slot_for_launch(&session.launch.id) else {
                    return;
                };
                resolved
            }
        };
        let now = Instant::now();
        let talker = self
            .talkers
            .entry(session.launch.id.clone())
            .or_insert_with(|| Talker {
                bus_index,
                slot_id,
                sequencer: Sequencer::default(),
                decoder: None,
                last_packet: now,
                last_owner_check: now,
                idle: false,
            });
        talker.bus_index = bus_index;
        talker.slot_id = slot_id;
        talker.last_packet = now;
        talker.idle = false;
        let arrival = talker.sequencer.arrive(sequence);
        if arrival == Arrival::Late {
            return;
        }
        if talker.decoder.is_none() {
            match OpusDecoder::new(directory) {
                Ok(decoder) => talker.decoder = Some(decoder),
                Err(_) => return,
            }
        }
        let Some(decoder) = talker.decoder.as_mut() else {
            return;
        };
        self.pcm.clear();
        if matches!(arrival, Arrival::Restart) {
            decoder.reset();
        }
        if let Arrival::AfterLoss { missing } = arrival {
            for _ in 1..missing.min(4) {
                let _ = decoder.decode(None, false, &mut self.pcm);
            }
            if decoder.decode(Some(opus), true, &mut self.pcm).is_err() {
                let _ = decoder.decode(None, false, &mut self.pcm);
            }
        }
        if decoder.decode(Some(opus), false, &mut self.pcm).is_err() {
            let _ = decoder.decode(None, false, &mut self.pcm);
        }
        if !self.pcm.is_empty() {
            h.party_audio.push_voice_pcm(bus_index, slot_id, &self.pcm);
        }
    }

    /// Whether any party talker currently needs periodic silence/idle sweeps.
    pub(super) fn has_talkers(&self) -> bool {
        !self.talkers.is_empty()
    }

    /// Marks silent talkers idle and evicts ended sessions.
    pub(super) fn sweep(&mut self, h: &Shared) {
        self.sweep_hub(&h.party_audio, Instant::now());
    }

    fn sweep_hub(&mut self, hub: &PartyHub, now: Instant) {
        let bus = hub.voice_bus();
        self.talkers.retain(|launch_id, talker| {
            let slot_still_occupied = bus
                .slot(talker.bus_index)
                .is_some_and(|slot| slot.occupied() && slot.slot_id() == talker.slot_id);
            if !slot_still_occupied {
                return false;
            }
            let elapsed = now.saturating_duration_since(talker.last_packet);
            if elapsed < IDLE_VOICE {
                // Active talker (< 600 ms since last packet): stay lock-free on every 20 ms sweep.
                return true;
            }
            // Before marking idle (or periodically while idle), verify this exact `launch_id` still
            // owns `(bus_index, slot_id)` so a fast reconnect / slot reuse evicts the ghost talker
            // without ever clearing the new occupant's `speaking` flag.
            if !talker.idle || now.saturating_duration_since(talker.last_owner_check) >= IDLE_VOICE
            {
                if hub.slot_for_launch(launch_id) != Some((talker.bus_index, talker.slot_id)) {
                    return false;
                }
                talker.last_owner_check = now;
                if !talker.idle {
                    hub.mark_voice_idle(talker.bus_index, talker.slot_id);
                    talker.idle = true;
                }
            }
            true
        });
        hub.flush_vad_broadcast();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_support::Fixture;
    use butterpollo_media_policy::rtsp::Negotiated;
    use butterpollo_session::session::Role;

    #[test]
    fn sweep_evicts_ghost_talker_on_reused_slot_without_clearing_new_talker_speaking() {
        let f = Fixture::new();
        let hub = PartyHub::new();

        let mut old_client = f.client(0);
        old_client.uuid = "guest-a".into();
        let old_session = Session::new(f.launch(old_client, Role::Stream), Negotiated::default());
        let old_id = old_session.launch.id.clone();
        let (old_slot_id, _) = hub.register_stream(&old_session);
        let (bus_index, resolved_id) = hub.slot_for_launch(&old_id).unwrap();
        assert_eq!(resolved_id, old_slot_id);

        let t0 = Instant::now();
        let mut tap = PartyTap::default();
        tap.talkers.insert(
            old_id.clone(),
            Talker {
                bus_index,
                slot_id: old_slot_id,
                sequencer: Sequencer::default(),
                decoder: None,
                last_packet: t0,
                last_owner_check: t0,
                idle: false,
            },
        );

        // Old session disconnects and a new session immediately reuses the exact same `(bus_index, slot_id)`.
        hub.unregister_stream(&old_id, &f.host.directory);
        let mut new_client = f.client(0);
        new_client.uuid = "guest-b".into();
        let new_session = Session::new(f.launch(new_client, Role::Stream), Negotiated::default());
        let new_id = new_session.launch.id.clone();
        let (new_slot_id, _) = hub.register_stream(&new_session);
        assert_eq!(hub.slot_for_launch(&new_id), Some((bus_index, new_slot_id)));
        assert_eq!(new_slot_id, old_slot_id);

        // New occupant actively speaks.
        hub.push_voice_pcm(bus_index, new_slot_id, &[0.5f32; 240]);
        assert!(hub.voice_bus().slot(bus_index).unwrap().speaking());

        // Sweeping after IDLE_VOICE must evict the ended talker and leave `new_session` speaking.
        tap.sweep_hub(&hub, t0 + IDLE_VOICE + Duration::from_millis(50));
        assert!(!tap.talkers.contains_key(&old_id));
        assert!(hub.voice_bus().slot(bus_index).unwrap().speaking());
    }
}

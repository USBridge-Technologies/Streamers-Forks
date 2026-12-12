//! Zero-allocation proof for `audio_dsp::party::PartyMixer::process` across 10,000 consecutive
//! 5 ms audio packets.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use butterpollo_media_policy::audio_dsp::party::{
    PACKET_FRAMES, PartyControls, PartyMixer, PartyVoiceBus,
};
use rubylight_protocol::party_audio::{DUCK_SUBTLE_Q15, UNITY_GAIN_Q15};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static COUNTING: AtomicUsize = AtomicUsize::new(0);

// SAFETY: delegates directly to `System` and only increments an atomic counter.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) != 0 {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn party_mixer_performs_zero_heap_allocations_over_10000_packets() {
    let bus = PartyVoiceBus::new();
    bus.slot(0).unwrap().assign(1);
    bus.slot(1).unwrap().assign(2);
    bus.slot(2).unwrap().assign(3);

    let controls = PartyControls::new();
    controls.set_active(true);
    controls.set_self_slot_id(1);
    controls.set_own_mix(28_000, 40_000, DUCK_SUBTLE_Q15, true, false);
    controls.set_slot_override(1, 2, false, UNITY_GAIN_Q15, -10_000);
    controls.set_slot_override(2, 3, false, 36_000, 12_000);

    let mut mixer = PartyMixer::new();
    let mut packet = vec![0.25f32; PACKET_FRAMES * 2];
    let voice_a = [0.2f32; PACKET_FRAMES];
    let voice_b = [-0.15f32; PACKET_FRAMES];

    // Warm up slot binding before starting allocation counter.
    mixer.process(&mut packet, 2, &controls, &bus);

    ALLOC_COUNT.store(0, Ordering::SeqCst);
    COUNTING.store(1, Ordering::SeqCst);
    for _ in 0..10_000 {
        bus.slot(1).unwrap().push_mono(&voice_a);
        bus.slot(2).unwrap().push_mono(&voice_b);
        packet.fill(0.25);
        assert!(mixer.process(&mut packet, 2, &controls, &bus));
    }
    COUNTING.store(0, Ordering::SeqCst);

    let allocs = ALLOC_COUNT.load(Ordering::SeqCst);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations across 10,000 packets, saw {allocs}"
    );
}

//! Arrival pacing, frame cadence, and still-picture resend timing.

use super::source_phase::SourcePhase;
use butterpollo_config::config::Config;
use std::time::{Duration, Instant};

/// Signed slack `due_before - ready` in nanoseconds (`>= 0` when the frame was
/// ready on or before `due_before`, `< 0` on a late miss after `due_before`).
fn signed_slack_ns(due_before: Instant, ready: Instant) -> i64 {
    if due_before >= ready {
        due_before
            .duration_since(ready)
            .as_nanos()
            .min(i64::MAX as u128) as i64
    } else {
        let late = ready
            .duration_since(due_before)
            .as_nanos()
            .min(i64::MAX as u128) as i64;
        -late
    }
}

/// Smoothly aligns a fixed-grid [`Cadence`] to a regular source's host-ready
/// phase (including 480 Hz quantized WGC captures with acquisition jitter and
/// fractional refresh drift) so fresh frames do not wait up to a full stream
/// period or collapse into unpaced immediate dispatch on late misses, while
/// keeping irregular or unlocked-rate sources at the exact stream period.
struct GridPhase {
    /// Sliding ring buffer of signed slacks (`due_before - ready`, in ns),
    /// shifted alongside every `due` slew so entries stay in the active grid's
    /// frame of reference.
    samples: [i64; Self::WINDOW],
    head: usize,
    len: usize,
    last_fresh: Option<Instant>,
    /// Fresh frames remaining before gentle early slewing may resume after a
    /// raw late miss (`ready > due_before`).
    miss_cooldown: usize,
    /// Hysteresis latch for gentle early slewing: engages above
    /// `target_headroom + early_deadband` and releases once `p05_slack` reaches
    /// `target_headroom`.
    pulling_early: bool,
}
impl GridPhase {
    const WINDOW: usize = 32;
    const FAST_WINDOW: usize = 8;

    fn new() -> Self {
        Self {
            samples: [0; Self::WINDOW],
            head: 0,
            len: 0,
            last_fresh: None,
            miss_cooldown: 0,
            pulling_early: false,
        }
    }

    /// Target 5th-percentile slack (`p05_slack`) between frame readiness and
    /// the grid tick: `min(0.75 ms, period / 16)`.
    fn target_headroom_ns(period_ns: i64) -> i64 {
        750_000.min(period_ns / 16)
    }

    /// Maximum per-frame phase shift (6.25% of one period), keeping inter-slot
    /// intervals close to `period` without bursts or judder.
    fn max_step_ns(period_ns: i64) -> i64 {
        period_ns / 16
    }

    /// Gentle steady-state early slew cap (`<= 0.15 ms`/frame, clamped by
    /// `max_step` at very high refresh rates).
    fn early_gentle_step_ns(period_ns: i64) -> i64 {
        150_000.min(Self::max_step_ns(period_ns))
    }

    /// Tolerance below `target_headroom` before pushing the grid later.
    fn late_deadband_ns(period_ns: i64) -> i64 {
        250_000.min(Self::target_headroom_ns(period_ns) / 3)
    }

    /// Tolerance above `target_headroom` before engaging gentle early slewing.
    fn early_deadband_ns(period_ns: i64) -> i64 {
        500_000.min(Self::target_headroom_ns(period_ns) * 2 / 3)
    }

    /// Interquartile range ceiling for steady-state stability, wide enough to
    /// accept 480 Hz `±2.08 ms` quantization steps plus WGC acquisition jitter
    /// while rejecting unlocked/beating rates such as 90 Hz or 144 Hz on 60 fps.
    fn max_iqr_ns(period_ns: i64) -> i64 {
        2_400_000.min(period_ns / 6)
    }

    /// Maximum mean shift between the first and second halves of the window,
    /// rejecting unlocked sources near the stream rate while tracking small
    /// refresh tolerances (such as 59.94 or 59.997 vs 60.00 Hz).
    fn max_half_drift_ns(period_ns: i64) -> i64 {
        750_000.min(period_ns / 16)
    }

    fn reset_window(&mut self) {
        self.head = 0;
        self.len = 0;
        self.last_fresh = None;
        self.miss_cooldown = 0;
        self.pulling_early = false;
    }

    fn push(&mut self, slack_ns: i64) {
        self.samples[self.head] = slack_ns;
        self.head = (self.head + 1) % Self::WINDOW;
        if self.len < Self::WINDOW {
            self.len += 1;
        }
    }

    fn shift_samples(&mut self, delta_ns: i64) {
        if delta_ns == 0 {
            return;
        }
        let start = (self.head + Self::WINDOW - self.len) % Self::WINDOW;
        for i in 0..self.len {
            let idx = (start + i) % Self::WINDOW;
            self.samples[idx] = self.samples[idx].saturating_add(delta_ns);
        }
    }

    fn last_sample(&self) -> Option<i64> {
        (self.len > 0).then(|| self.samples[(self.head + Self::WINDOW - 1) % Self::WINDOW])
    }

    fn ordered(&self) -> ([i64; Self::WINDOW], usize) {
        let mut out = [0i64; Self::WINDOW];
        let start = (self.head + Self::WINDOW - self.len) % Self::WINDOW;
        for (i, slot) in out.iter_mut().take(self.len).enumerate() {
            *slot = self.samples[(start + i) % Self::WINDOW];
        }
        (out, self.len)
    }

    fn half_drift_ns(chron: &[i64]) -> i64 {
        let half = chron.len() / 2;
        if half == 0 {
            return 0;
        }
        let first_sum: i128 = chron[..half].iter().map(|&s| i128::from(s)).sum();
        let second_sum: i128 = chron[chron.len() - half..]
            .iter()
            .map(|&s| i128::from(s))
            .sum();
        let diff = first_sum.abs_diff(second_sum) / half as u128;
        diff.min(i64::MAX as u128) as i64
    }

    /// Whether the collected samples clearly belong to an unlocked or beating
    /// source rate rather than a locked/harmonic source (even one straddling
    /// its availability edge).
    fn is_unlocked_sweep(&self, period_ns: i64) -> bool {
        if self.len < 4 {
            return false;
        }
        let (chron, n) = self.ordered();
        let slice = &chron[..n];
        let max_drift = Self::max_half_drift_ns(period_ns);
        let max_iqr = Self::max_iqr_ns(period_ns);
        if Self::half_drift_ns(slice) > max_drift {
            return true;
        }
        let mut sorted = chron;
        sorted[..n].sort_unstable();
        let iqr = sorted[(n * 3) / 4].saturating_sub(sorted[n / 4]);
        if iqr <= max_iqr {
            return false;
        }
        // Check whether wide spread is merely a regular 1x or 2x source
        // straddling the availability edge (alternating near 0 and period or
        // period/2).
        let half_p = period_ns / 2;
        let mut folded1 = chron;
        for sample in &mut folded1[..n] {
            if *sample >= half_p {
                *sample -= period_ns;
            }
        }
        let mut s1 = folded1;
        s1[..n].sort_unstable();
        let iqr1 = s1[(n * 3) / 4].saturating_sub(s1[n / 4]);
        if iqr1 <= max_iqr && Self::half_drift_ns(&folded1[..n]) <= max_drift {
            return false;
        }
        if half_p > 0 {
            let quarter_p = half_p / 2;
            let mut folded2 = chron;
            for sample in &mut folded2[..n] {
                if *sample >= quarter_p {
                    *sample -= half_p;
                }
            }
            let mut s2 = folded2;
            s2[..n].sort_unstable();
            let iqr2 = s2[(n * 3) / 4].saturating_sub(s2[n / 4]);
            if iqr2 <= max_iqr.min(period_ns / 8) && Self::half_drift_ns(&folded2[..n]) <= max_drift
            {
                return false;
            }
        }
        true
    }
}

/// A frame slot is consumed by a submission, not by checking an unchanged image.
pub struct Cadence {
    due: Instant,
    period: Duration,
    smooth: bool,
    phase: GridPhase,
}
impl Cadence {
    pub fn new(now: Instant, period: Duration, smooth: bool) -> Self {
        Self {
            due: now,
            period,
            smooth,
            phase: GridPhase::new(),
        }
    }
    pub fn deadline(&self) -> Instant {
        self.due
    }
    /// Clears learned phase-alignment state so cadence re-settles cleanly after
    /// capture recovery or when leaving client Phase Lock.
    pub fn reset_phase(&mut self) {
        self.phase.reset_window();
    }
    pub fn submitted(&mut self, now: Instant) {
        let anchored = self.due + self.period;
        // After a static interval, start a new cadence without a catch-up burst.
        if self.smooth && anchored > now {
            self.due = anchored;
        } else {
            self.due = now + self.period;
            self.phase.reset_window();
        }
    }
    /// Like [`Self::submitted`], with the next slot `interval` away instead of
    /// one stream period: phase lock follows the client's display this way.
    pub fn submitted_after(&mut self, now: Instant, interval: Duration) {
        self.reset_phase();
        let anchored = self.due + interval;
        // After a static interval, start a new cadence without a catch-up burst.
        self.due = if self.smooth && anchored > now {
            anchored
        } else {
            now + interval
        };
    }
    /// Like [`Self::submitted`], for a fresh desktop capture that became ready
    /// to claim at `ready` (host acquisition instant) when client Phase Lock is
    /// not driving the grid. Tracks signed slack (`due_before - ready`) over a
    /// 32-frame sliding window, immediately slewing later on late misses within
    /// half a period so Fixed Grid never collapses into unpaced immediate
    /// dispatch, while keeping irregular or unlocked-rate sources at the exact
    /// stream period.
    pub fn submitted_captured(&mut self, now: Instant, ready: Instant) {
        let due_before = self.due;
        let anchored = due_before + self.period;
        let period_ns = self.period.as_nanos().min(i64::MAX as u128) as i64;
        if !self.smooth || anchored <= now || period_ns <= 0 {
            self.due = if self.smooth && anchored > now {
                anchored
            } else {
                now + self.period
            };
            self.phase.reset_window();
            return;
        }
        let slack_ns = signed_slack_ns(due_before, ready);
        // Only reset/discard on genuine multi-frame stalls (`ready - due_before >= period / 2`)
        // or stale captures older than 1.5 periods.
        if slack_ns <= -(period_ns / 2) || slack_ns >= period_ns + period_ns / 2 {
            self.due = anchored;
            self.phase.reset_window();
            return;
        }
        // A long static stretch invalidates earlier phase observations.
        if let Some(prev) = self.phase.last_fresh
            && now.saturating_duration_since(prev) > self.period * 4
        {
            self.phase.reset_window();
        }
        self.phase.last_fresh = Some(now);

        let prev_sample = self.phase.last_sample();
        self.phase.push(slack_ns);

        let target_ns = GridPhase::target_headroom_ns(period_ns);
        let max_step_ns = GridPhase::max_step_ns(period_ns);

        // Normal late miss (`0 < ready - due_before < period / 2`): record the
        // negative slack and slew `due` later immediately (bounded by `max_step`),
        // bypassing the full-window stability gate unless the prior samples already
        // prove an unlocked/drifting rate wrapping past zero.
        if slack_ns < 0 {
            self.phase.miss_cooldown = GridPhase::WINDOW;
            self.phase.pulling_early = false;
            let wrapped_from_high = prev_sample.is_some_and(|prev| prev > period_ns / 2);
            if !wrapped_from_high && !self.phase.is_unlocked_sweep(period_ns) {
                let need_ns = target_ns.saturating_sub(slack_ns);
                self.apply_late_step(anchored, need_ns.min(max_step_ns));
                return;
            }
            self.due = anchored;
            return;
        }

        self.phase.miss_cooldown = self.phase.miss_cooldown.saturating_sub(1);

        if self.phase.len < GridPhase::FAST_WINDOW {
            self.due = anchored;
            return;
        }

        let (chron, n) = self.phase.ordered();
        let half_drift_ns = GridPhase::half_drift_ns(&chron[..n]);
        let mut sorted = chron;
        sorted[..n].sort_unstable();
        let min_slack_ns = sorted[0];
        let max_slack_ns = sorted[n - 1];
        let p05_slack_ns = sorted[n / 20];
        let iqr_ns = sorted[(n * 3) / 4].saturating_sub(sorted[n / 4]);

        if !self.phase.is_unlocked_sweep(period_ns)
            && p05_slack_ns < target_ns - GridPhase::late_deadband_ns(period_ns)
        {
            self.phase.pulling_early = false;
            let need_ns = target_ns.saturating_sub(p05_slack_ns);
            self.apply_late_step(anchored, need_ns.min(max_step_ns));
            return;
        }

        // Fast startup / post-pause acquisition when a tightly locked source
        // sits far behind the grid with zero misses; stops with a safe cushion
        // so initial acquisition never overshoots into late misses.
        if self.phase.miss_cooldown == 0
            && half_drift_ns <= 500_000.min(period_ns / 20)
            && max_slack_ns.saturating_sub(min_slack_ns) <= 1_500_000.min(period_ns / 10)
        {
            let cushion_ns = target_ns + 1_000_000.min(period_ns / 10);
            if min_slack_ns > cushion_ns {
                let step_ns = (min_slack_ns - cushion_ns).min(max_step_ns);
                self.apply_early_step(anchored, now, step_ns);
                return;
            }
        }

        // Gentle steady-state early slew: requires a full 32-frame window,
        // zero misses, and steady IQR/drift spread.
        let steady = self.phase.len >= GridPhase::WINDOW
            && self.phase.miss_cooldown == 0
            && min_slack_ns >= 0
            && iqr_ns <= GridPhase::max_iqr_ns(period_ns)
            && half_drift_ns <= GridPhase::max_half_drift_ns(period_ns);
        if !steady {
            self.phase.pulling_early = false;
            self.due = anchored;
            return;
        }

        if p05_slack_ns > target_ns + GridPhase::early_deadband_ns(period_ns) {
            self.phase.pulling_early = true;
        } else if p05_slack_ns <= target_ns {
            self.phase.pulling_early = false;
        }

        if self.phase.pulling_early {
            let step_ns = p05_slack_ns
                .saturating_sub(target_ns)
                .min(GridPhase::early_gentle_step_ns(period_ns));
            self.apply_early_step(anchored, now, step_ns);
            return;
        }

        self.due = anchored;
    }
    fn apply_early_step(&mut self, anchored: Instant, now: Instant, step_ns: i64) {
        if step_ns <= 0 {
            self.due = anchored;
            return;
        }
        let step = Duration::from_nanos(step_ns as u64);
        let target = anchored.checked_sub(step).unwrap_or(anchored);
        let min_due = (now + self.period / 2).min(anchored);
        self.due = target.max(min_due);
        let applied_ns = anchored
            .saturating_duration_since(self.due)
            .as_nanos()
            .min(i64::MAX as u128) as i64;
        self.phase.shift_samples(-applied_ns);
    }
    fn apply_late_step(&mut self, anchored: Instant, step_ns: i64) {
        if step_ns <= 0 {
            self.due = anchored;
            return;
        }
        let step = Duration::from_nanos(step_ns as u64);
        self.due = anchored + step;
        self.phase.shift_samples(step_ns);
    }
}
/// How the encoder chooses when to claim a captured frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pacing {
    /// Claim each new frame as it arrives, at most at the stream rate. A frame
    /// never waits for a slot that is unrelated to when Windows presented it.
    Arrival,
    /// Claim the newest frame on a fixed grid at the stream rate.
    Grid,
}
impl Pacing {
    pub fn from_config(config: &Config) -> Self {
        match config
            .get("frame_pacing", "arrival")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "grid" | "fixed" => Self::Grid,
            "arrival" | "" => Self::Arrival,
            other => {
                butterpollo_config::config::fallback("frame_pacing", other, "arrival");
                Self::Arrival
            }
        }
    }
}
/// What the encoder should do with the newest unclaimed frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    Claim,
    /// Wait for a fresher frame or this deadline, whichever comes first.
    WaitUntil(Instant),
}

/// Claims frames when they arrive, without exceeding the stream rate on average.
///
/// A source faster than the stream (the 2x virtual display, a 240 Hz monitor)
/// delivers frames the stream cannot use. Claiming the first one that may be
/// claimed would let it age until the claim; instead the pacer waits for the
/// next source frame when it is expected shortly after the claim becomes
/// allowed. A source at or below the stream rate is claimed on arrival.
pub struct Pacer {
    period: Duration,
    pub(super) credit: f64,
    pub(super) credit_at: Instant,
    pub(super) last_claim: Option<Instant>,
    prediction: bool,
    /// The shortest source interval a prediction waits for.
    prediction_floor: Duration,
    pub(super) source_phase: Option<SourcePhase>,
    /// The least time between two claims, in periods.
    spacing: f64,
    /// The source presents faster than the stream rate.
    faster: bool,
    /// The source's mean frame interval, when the capture knows it.
    source_rate: Option<Duration>,
    /// When the source's latest picture was first captured.
    picture: Option<Instant>,
    /// The picture interval nearly all recent pictures arrived within.
    late_picture: Option<Duration>,
    /// The newest capture only extends the focus window's latest picture.
    extends: bool,
    /// The first capture of the picture the latest claim took.
    claimed_picture: Option<Instant>,
    /// Time after which an unchanged picture is encoded again.
    static_period: Duration,
    /// Credit a faster source may be lent, in frames, to repay a deficit.
    grace: f64,
    grace_at: Instant,
    /// The source phase's 1.25-period bound when a wait since the latest
    /// claim ran past it into `PREDICTED_NOTICE` (`claimed`).
    notice_bound: Option<Instant>,
    /// The newest capture `decide` has seen, and how long after their
    /// presents the latest ones first reached it (`notice`).
    noticed: Option<Instant>,
    pub(super) notices: [Duration; 32],
    notice_next: usize,
}
impl Pacer {
    /// Credit above one frame absorbs arrival jitter of a source at the stream rate.
    const CREDIT_CAP: f64 = 1.5;
    pub fn new(now: Instant, period: Duration) -> Self {
        Self {
            period,
            credit: Self::CREDIT_CAP,
            credit_at: now,
            last_claim: None,
            prediction: true,
            prediction_floor: Duration::ZERO,
            source_phase: None,
            spacing: 0.75,
            notice_bound: None,
            noticed: None,
            notices: [Duration::ZERO; 32],
            notice_next: 0,
            faster: false,
            source_rate: None,
            picture: None,
            late_picture: None,
            extends: false,
            claimed_picture: None,
            static_period: Duration::from_millis(50),
            grace: Self::GRACE_CAP,
            grace_at: now,
        }
    }
    /// When an unchanged picture is encoded again (`Rates::static_period`):
    /// another window's update next to a focus picture already claimed waits
    /// as long, unless the focus window changes first.
    pub fn with_static_period(mut self, period: Duration) -> Self {
        self.static_period = period;
        self
    }
    /// Whether the newest capture only extends the focus window's latest
    /// picture (`Freshness::extends_picture`).
    pub fn observe_extension(&mut self, extends: bool) {
        self.extends = extends;
    }
    /// VRR: the display follows each frame, so a game's uneven frame times
    /// should reach it as they are. The average stays capped at the stream
    /// rate; 3/4 of a period between claims distorted that cadence by up to
    /// 3 ms, half a period by about 1 ms.
    /// Phase lock: claims follow the client's refresh period instead of the
    /// stream's own. The source phase keeps its period; the two differ by a
    /// few parts in ten thousand.
    pub fn set_period(&mut self, now: Instant, period: Duration) {
        self.credit = self.credit(now);
        self.credit_at = now;
        self.period = period;
    }
    pub fn with_spacing(mut self, periods: f64) -> Self {
        self.spacing = periods;
        self
    }
    /// Diagnostic comparison: keep the same rate and burst limits, but claim
    /// at the earliest allowed slot instead of waiting for a predicted frame.
    /// Prediction remains enabled unless explicitly disabled.
    pub fn with_prediction(mut self, prediction: bool) -> Self {
        self.prediction = prediction;
        self
    }
    /// Predictive waits only for a source whose frames are at least this far
    /// apart. VRR runs the virtual display at 1000 Hz, whose frame interval is
    /// the display's own refresh, not content: a wait for the next one would
    /// hold every claim up to a quarter period for nothing. A game or desktop
    /// on that display (120 or 240 Hz) shows its own, longer interval.
    pub fn with_prediction_floor(mut self, floor: Duration) -> Self {
        self.prediction_floor = floor;
        self
    }
    /// Learn the dominant phase from observed capture
    /// timestamps. Apply it only when at least 32 recent observations show
    /// capture updates arriving at least 10% faster than the requested rate.
    /// The host enables this for WGC; ordinary arrival pacing is retained
    /// whenever the observed source does not meet those conditions.
    pub fn with_source_phase(mut self, enabled: bool) -> Self {
        self.source_phase = enabled.then(|| SourcePhase::new(self.period));
        self
    }
    /// Observe each newest image seen by the stream, including images replaced
    /// before a claim. Re-reading the same captured timestamp is deduplicated.
    pub fn observe_source(&mut self, presented: Instant) {
        if let Some(phase) = &mut self.source_phase {
            phase.observe(presented);
        }
    }
    /// Turn source-phase learning on or off for the capture that is open now;
    /// a change starts it from scratch, the same state keeps what was learned.
    pub fn set_source_phase(&mut self, enabled: bool) {
        if enabled != self.source_phase.is_some() {
            self.source_phase = enabled.then(|| SourcePhase::new(self.period));
        }
    }
    /// The source's mean frame interval over its recent frames. Whether it is
    /// faster than the stream follows its rate, not its median interval: a
    /// 240 Hz virtual display alternating between one and two refreshes per
    /// picture has an 8 ms median at about 160 frames a second. Judged by the
    /// median, it refilled credit 1% fast, so claims ran at 121 a second off
    /// the source's arrivals and each took a picture up to 4 ms old.
    pub fn observe_source_rate(&mut self, mean_interval: Option<Duration>) {
        self.source_rate = mean_interval;
    }
    /// When the source's latest picture was first captured, and the picture
    /// interval nearly all recent pictures arrived within
    /// (`Freshness::picture_start`, `Freshness::late_picture_interval`). A
    /// prediction counts from the picture's first capture: from a second
    /// composition of the same picture, 1 ms later, it expected the next frame
    /// 1 ms late. A claim waiting for the next picture keeps waiting until the
    /// late interval, at most a quarter period past the median: a 120 Hz
    /// game's frames under VRR came 7.3 to 9.3 ms apart, so a wait that gave up
    /// 1 ms after the median prediction still took 0.5-2 % of frames 8 ms old.
    pub fn observe_picture(&mut self, start: Option<Instant>, late: Option<Duration>) {
        self.picture = start;
        self.late_picture = late;
    }
    /// Capture recovery or replacement invalidates the learned source phase.
    pub fn reset_source_phase(&mut self) {
        if self.source_phase.is_some() {
            self.source_phase = Some(SourcePhase::new(self.period));
        }
    }
    /// Credit refills slightly faster than the stream rate. A source at exactly
    /// the stream rate refills what each claim spends, so a deficit left by a
    /// startup burst would otherwise delay every following claim for the rest
    /// of the session; with the margin it is repaid within about a second.
    /// A faster source always has a frame for the next slot, so it refills at
    /// exactly the stream rate: with the margin, a 240 Hz display streamed at
    /// 120 fps was claimed 121.2 times a second.
    const REFILL: f64 = 1.01;
    fn credit(&self, now: Instant) -> f64 {
        let refill = if self.faster { 1. } else { Self::REFILL };
        let earned = now.saturating_duration_since(self.credit_at).as_secs_f64() * refill
            / self.period.as_secs_f64();
        (self.credit + earned).min(Self::CREDIT_CAP)
    }
    /// A faster source refills at exactly the stream rate, so a deficit
    /// would last the whole session: every claim waited the same fraction of
    /// a frame for credit while a fresh frame was in hand (2-3 ms at 60 fps on
    /// the 2x virtual display). Such a frame may borrow the shortfall from a
    /// grace that refills at a tenth of a frame a second, a quarter frame at
    /// most, so the claim rate stays within 0.1 frames a second of the stream.
    const GRACE_CAP: f64 = 0.25;
    const GRACE_PER_SECOND: f64 = 0.1;
    fn lend_grace(&mut self, now: Instant) {
        let grace = (self.grace
            + now.saturating_duration_since(self.grace_at).as_secs_f64() * Self::GRACE_PER_SECOND)
            .min(Self::GRACE_CAP);
        self.grace_at = now;
        let spaced = self
            .last_claim
            .is_none_or(|claim| now >= claim + self.period.mul_f64(self.spacing));
        let credit = self.credit(now);
        let lent = if spaced {
            (Self::CLAIM_CREDIT - credit).clamp(0., grace)
        } else {
            0.
        };
        self.grace = grace - lent;
        if lent > 0. {
            self.credit = credit + lent;
            self.credit_at = now;
        }
    }
    /// A claim needs this much credit. A frame at the stream rate that arrives
    /// a little before the previous claim's slot (because that claim was itself
    /// late) is claimed at once; waiting would carry the lateness into every
    /// following frame. Each claim still costs a whole frame of credit.
    const CLAIM_CREDIT: f64 = 7. / 8.;
    /// How long after its latest predicted present a frame the claim waits
    /// for gets to be noticed, even when that runs past the prediction budget.
    /// Cut off at the budget, a frame due just before it was noticed just
    /// after: the claim waited the whole budget, then took the frame one
    /// source interval old, and each such claim set the next budget one period
    /// later, so the miss repeated. A missed prediction holds a frame at most
    /// this long past the budget, plus the late picture interval's lead over
    /// the median (`observe_picture`), at most a quarter period.
    pub(super) const PREDICTED_NOTICE: Duration = Duration::from_millis(1);
    /// The earliest instant the next frame may be claimed: no two claims closer
    /// than three quarters of a period, and no more than the stream rate overall.
    pub fn allowed_at(&self, now: Instant) -> Instant {
        let spaced = self
            .last_claim
            .map_or(now, |claim| claim + self.period.mul_f64(self.spacing));
        let credit = self.credit(now);
        let funded = if credit >= Self::CLAIM_CREDIT {
            now
        } else {
            now + self.period.mul_f64(Self::CLAIM_CREDIT - credit)
        };
        spaced.max(funded)
    }
    /// When a still-picture resend due at `due` may go out, asked at `now`:
    /// no closer than the spacing to the last claim, and only with enough
    /// credit left that a new picture a spacing after it is claimed at once.
    /// A resend spends a claim's credit but is never paced by
    /// [`Self::decide`]; on its slot grid, a late resend and an on-time one
    /// went out less than the spacing apart, and the next new picture waited
    /// up to half a period for the credit they spent.
    pub fn resend_at(&self, due: Instant, now: Instant) -> Instant {
        let spaced = self
            .last_claim
            .map_or(now, |claim| claim + self.period.mul_f64(self.spacing));
        // Spent, the resend leaves `reserve - 1`; a spacing later (at the
        // slowest refill, one claim a period) that is a claim's credit.
        let reserve = (1. + Self::CLAIM_CREDIT - self.spacing).min(Self::CREDIT_CAP);
        let credit = self.credit(now);
        let funded = if credit >= reserve {
            now
        } else {
            now + self.period.mul_f64(reserve - credit)
        };
        due.max(spaced).max(funded)
    }
    /// Give an imminent fresh capture a bounded chance to replace an unchanged
    /// image before a minimum-rate repeat consumes its pacing credit. `due`
    /// must be the original repeat deadline, not the current polling time or a
    /// previously deferred deadline; the result is fixed for the same inputs.
    /// A stale prediction adds no wait. This only delays repeats, so it also
    /// protects fresh frames with Desktop Duplication and VRR arrival pacing.
    pub fn repeat_deadline(
        &self,
        due: Instant,
        presented: Instant,
        source_interval: Option<Duration>,
    ) -> Instant {
        let Some(interval) =
            source_interval.filter(|interval| *interval >= self.period.mul_f64(0.875))
        else {
            return due;
        };
        let next = presented + interval;
        let detection = self.period / 4;
        let latest = due + detection + Duration::from_micros(500);
        let detected = next + detection;
        if detected > due && next <= latest {
            detected.min(latest)
        } else {
            due
        }
    }
    /// The first capture of the picture `presented` belongs to, and when the
    /// next picture is due at the latest, by the late interval at most a
    /// quarter period past the median (`observe_picture`).
    fn picture_due(&self, presented: Instant, interval: Duration) -> (Instant, Instant) {
        // Count from the first capture of the picture `presented` belongs
        // to. A start after it is a newer capture this claim has not seen.
        let since = self
            .picture
            .filter(|start| {
                *start <= presented
                    && (self.extends || presented.duration_since(*start) < interval / 2)
            })
            .unwrap_or(presented);
        // A late picture interval that is both at least 1.5x the median and
        // nearly a whole stream period (e.g. an 8.33 ms skipped refresh on a
        // 240 Hz display at 120 fps, or 16.67 ms on 120 Hz at 60 fps) is a
        // skipped display refresh rather than a split median or render jitter:
        // waiting partway into an empty refresh cannot catch the skipped frame
        // and only stretches the held frame into a `late` gap.
        let late = since
            + self
                .late_picture
                .filter(|late| {
                    !(*late >= interval + interval / 2 && *late >= self.period.mul_f64(0.875))
                })
                .map_or(interval, |late| {
                    late.clamp(interval, interval + self.period / 4)
                });
        (since, late)
    }
    /// How long after its present a capture reaches the claim: the longest
    /// of the latest 32 captures' first decisions plus a small jitter margin, at
    /// least `PREDICTED_NOTICE` and at most a quarter period. The quarter period
    /// wins where it is the shorter, above 250 fps: `clamp` would panic there.
    pub(super) fn notice(&self) -> Duration {
        let longest = self.notices.iter().copied().max().unwrap_or_default();
        (longest + Duration::from_micros(750))
            .max(Self::PREDICTED_NOTICE)
            .min(self.period / 4)
    }
    /// Decide for the newest unclaimed frame, presented at `presented`, given
    /// the source's recent frame interval as seen by the capture worker.
    pub fn decide(
        &mut self,
        now: Instant,
        presented: Instant,
        source_interval: Option<Duration>,
    ) -> Pace {
        let threshold = if self.source_phase.is_some() {
            0.90
        } else {
            0.95
        };
        self.faster = self
            .source_rate
            .or(source_interval)
            .is_some_and(|i| i < self.period.mul_f64(threshold))
            && self
                .source_phase
                .as_ref()
                .filter(|phase| phase.count >= 32)
                .is_none_or(|phase| phase.has_surplus());
        if self.faster {
            self.lend_grace(now);
        }
        if self.noticed.is_none_or(|seen| presented > seen) {
            self.noticed = Some(presented);
            self.notices[self.notice_next] = now.saturating_duration_since(presented);
            self.notice_next = (self.notice_next + 1) % self.notices.len();
        }
        let allowed = self.allowed_at(now);
        // Another window's update next to a focus picture already claimed
        // carries no new focus frame: claimed once credit allowed, it showed
        // that frame twice and the next claim skipped one. It waits like an
        // unchanged picture unless the focus window changes first.
        if self.extends
            && self.claimed_picture.is_some()
            && self.picture.filter(|start| *start <= presented) == self.claimed_picture
        {
            let repeat = self
                .last_claim
                .map_or(allowed, |last| last + self.static_period)
                .max(allowed);
            return if now >= repeat {
                Pace::Claim
            } else {
                Pace::WaitUntil(repeat)
            };
        }
        if let Some(phase) = &mut self.source_phase {
            let limit = source_interval.map_or(1, |interval| {
                let interval = interval.as_nanos().max(1);
                ((u128::from(phase.period_ns) + interval / 2) / interval).clamp(1, 4) as u64
            });
            phase.limit_to(limit, now);
        }
        if let Some(phase) = &self.source_phase
            && let Some(center) = phase.center
            && phase.has_surplus()
        {
            let cycle = u128::from(phase.cycle_ns());
            let offset = phase.offset(presented);
            let mut advance = (u128::from(center) + cycle - u128::from(offset)) % cycle;
            // A capture near the learned phase belongs to that update, even
            // when jitter puts it just before the center. Its next update is
            // one cycle later; an old extra composition must not skip this wait.
            if advance <= u128::from(phase.radius_ns()) {
                advance += cycle;
            }
            let mut next = presented + Duration::from_nanos(advance as u64);
            // A compositor update can arrive half a stream period late.
            // Keep the fallback anchored to this capture, not the polling time.
            // With several updates a period, half a cycle late (a missed
            // refresh of a display at twice the source's rate) is the most:
            // later than that, it is the next update.
            let recent_miss = phase.missed.is_some_and(|missed| {
                now.saturating_duration_since(missed) <= SourcePhase::MISS_HOLD
            });
            let detection = if phase.multiple > 1 {
                Duration::from_nanos(phase.cycle_ns() / 2) + Self::PREDICTED_NOTICE
            } else {
                self.period / 2 + Duration::from_micros(500)
            };
            // The update this capture waits for is the first one due once the
            // claim is allowed; an earlier one, if it comes, is decided on its
            // own. Waiting for one due before then (a 120 Hz game's frame
            // 1.3 ms early, just outside the radius, or a game falling to
            // 60 Hz) took the capture 10-14 ms old at that update's fallback,
            // just before the game's next frame was noticed. One whose late
            // window has passed was missed: the capture is claimed.
            if phase.multiple > 1 {
                while next < allowed && now < next + detection {
                    next += Duration::from_nanos(phase.cycle_ns());
                }
            }
            // A source updating several times a period: an in-phase capture's
            // next update is at least a cycle less a radius away, and the
            // slack stays a radius short of that. Past it (a 240 Hz source at
            // 60 fps), a fresh in-phase capture waited for the next one, and
            // every claim ran a cycle late. Up to it, an update half a 120 Hz
            // game's cycle off its phase (another window's on the 240 Hz
            // display's other refresh) waits for the game's next frame, which
            // came 4.1 to 5.3 ms later: a quarter period was too short.
            let slack = if phase.multiple > 1 {
                Duration::from_nanos(phase.cycle_ns().saturating_sub(2 * phase.radius_ns()))
            } else {
                self.period / 4 + Duration::from_micros(500)
            };
            // An in-phase capture of a source updating several times a period
            // is that update, claimed once allowed: noticed later than about
            // two radii after it, it waited for the next update, noticed as
            // late, and so on to the bound (a 240 Hz game at 120 fps noticed
            // 0.9-1.5 ms late: 88-105 claims a second, p95 age 4.3-5.8 ms).
            let in_phase =
                phase.multiple > 1 && phase.distance(offset, center) <= phase.radius_ns();
            if next + detection > allowed && next <= allowed + slack {
                // A new picture can precede the learned phase. Waiting for
                // another composition must not stretch delivery to 1.5 periods.
                // With several updates a period, an update due right at that
                // bound still gets `PREDICTED_NOTICE` to be noticed in: a
                // 120 Hz game frame that missed one 240 Hz refresh came at
                // exactly 1.25 periods, and a cut there took the frame before
                // it, 12.5 ms old. At one update a period the notice only
                // delayed stale claims: a 60 Hz game frame that misses a
                // 120 Hz refresh comes half a period late.
                let (notice, max_hold) = if phase.multiple == 2 && !recent_miss {
                    let notice = Self::PREDICTED_NOTICE.min(self.period / 5);
                    (notice, self.period / 5 - notice)
                } else if phase.multiple > 1 {
                    (Self::PREDICTED_NOTICE, self.period / 4)
                } else {
                    (Duration::ZERO, self.period / 4)
                };
                let bound = self.last_claim.map(|last| last + self.period + max_hold);
                let mut deadline = bound
                    .filter(|bound| *bound + notice < next + detection)
                    .map_or(next + detection, |bound| bound + notice);
                // With several updates a period, the wait ends where the
                // picture interval's would (below), given as long as recent
                // captures took to be noticed: to the bound, a game's frame
                // before a 30 ms hitch or a pause was held for an update that
                // did not come and claimed 14 ms old, against 9.6 ms. A game
                // whose frame missed a refresh within `MISS_HOLD` waits to the
                // bound, where its late frames come: cut where the picture
                // interval's would, one claim in 13 took the frame before,
                // 9.5 ms old, when the game missed every 13th refresh.
                if phase.multiple > 1
                    && let Some(interval) = source_interval
                    && phase.missed.is_none_or(|missed| {
                        now.saturating_duration_since(missed) > SourcePhase::MISS_HOLD
                    })
                {
                    let (_, late) = self.picture_due(presented, interval);
                    deadline = deadline.min(
                        (allowed + self.period / 4 + Duration::from_micros(500))
                            .max(late + self.notice()),
                    );
                }
                // A capture just early of the radius (up to half a radius
                // more) is most likely that update come early: it waits only
                // to the phase center and a notice. Second compositions pull
                // the learned center late, and a jittery 120 Hz game's frame
                // 1.2-1.8 ms early waited for itself to the bound, claimed
                // 6.6 ms old with 21.8 ms gaps. Widening `in_phase` instead
                // took other windows' updates just before game frames.
                if phase.multiple > 1 && now >= allowed {
                    let early = (u128::from(center) + cycle - u128::from(offset)) % cycle;
                    let radius = u128::from(phase.radius_ns());
                    if early > radius && early <= radius + radius / 2 {
                        deadline = deadline
                            .min(presented + Duration::from_nanos(early as u64) + self.notice());
                    }
                }
                // Kept until the claim (`claimed`): the decision that claims
                // can come from a later capture, or skip this wait.
                if let Some(bound) =
                    bound.filter(|bound| notice > Duration::ZERO && deadline > *bound)
                {
                    self.notice_bound = Some(bound);
                }
                // Only an update predicted before the deadline is worth the
                // wait: a fresh frame a missed refresh made late (2 to 5 ms on
                // a 240 or 360 Hz display) was held to the deadline, then
                // claimed anyway.
                if !(in_phase && now >= allowed) && deadline > allowed && next < deadline {
                    return Pace::WaitUntil(deadline);
                }
            }
        }
        if now >= allowed {
            return Pace::Claim;
        }
        // A long pause is a static desktop, not the source cadence. A 1:1 or
        // slower source has no surplus frames to hold past `allowed` for, even
        // during credit repayment.
        if self.prediction
            && let Some(interval) = source_interval.filter(|interval| {
                *interval >= self.prediction_floor && *interval <= self.period * 4
            })
            && !(interval >= self.period.mul_f64(0.875)
                && self
                    .source_rate
                    .is_some_and(|rate| rate >= self.period.mul_f64(0.90)))
        {
            let (since, late) = self.picture_due(presented, interval);
            let next = since + interval;
            let slack = self.period / 4 + Duration::from_micros(500);
            // `next` is when Windows will present the fresher frame; the
            // capture worker notices it up to a detection delay later, which
            // can reach a millisecond with a polled capture. A frame presented
            // just before the claim is allowed may still arrive after it.
            let detection = self.period / 4;
            if late + detection > allowed && next <= allowed + slack {
                // Detection shares the prediction budget: adding it after
                // the latest expected arrival held an available frame for
                // another quarter-period when that prediction was missed.
                // A frame due at the end of the budget still gets
                // `PREDICTED_NOTICE` to be noticed in.
                let noticed = late + Self::PREDICTED_NOTICE;
                return Pace::WaitUntil((late + detection).min((allowed + slack).max(noticed)));
            }
        }
        Pace::WaitUntil(allowed)
    }
    pub fn claimed(&mut self, now: Instant) {
        // The picture of the newest capture, which every claim encodes.
        self.claimed_picture = self.picture;
        self.credit = (self.credit(now) - 1.).max(-1.);
        self.credit_at = now;
        // A claim that waited past the phase bound into the notice spaces the
        // next one from the bound: spaced from the claim, a missed update (a
        // 120 Hz game frame that missed a 120 Hz refresh comes a whole update
        // late) also held the game's next frame on its cadence, and each miss
        // cost two claims.
        self.last_claim = Some(
            self.notice_bound
                .take()
                .filter(|bound| now > *bound)
                .map_or(now, |bound| {
                    now.checked_sub(Self::PREDICTED_NOTICE)
                        .map_or(bound, |early| bound.max(early))
                }),
        );
    }
}
/// When arrival pacing encodes an unchanged picture again. A static repeat
/// is due at `repeat_due`. For a keyframe or reference invalidation the
/// client asked for (`recovery`), a moving source's next new picture carries
/// it: the picture is held for two stream periods or one and a half of the
/// source's own frame intervals after it was presented, whichever is longer,
/// which leaves room for uneven frame times and capture detection. A picture
/// already unchanged that long (a still or slow screen) is encoded again at
/// once. Encoding a moving picture again at once sent an extra keyframe and
/// delayed the game's next frame behind it.
pub fn reencode_at(
    recovery: bool,
    presented: Instant,
    period: Duration,
    source_interval: Option<Duration>,
    repeat_due: Instant,
) -> Instant {
    if recovery {
        let hold = (period * 2).max(source_interval.unwrap_or(period).mul_f64(1.5));
        (presented + hold).min(repeat_due)
    } else {
        repeat_due
    }
}
/// Where the next still-picture resend counts from after an encode that
/// began at `begin`; the resend is due one `static_period` later. A static
/// resend (not `fresh`, not a `recovery` re-encode) stays on the grid of the
/// slot it filled while it was less than a period late, so the loop's wake-up
/// and encode time do not add up to a slower stream (a still desktop at about
/// 170 on a 180 fps stream); a resend a period or more late starts the grid
/// over at `begin`, one picture and never a catch-up of missed slots. A new
/// picture or a recovery re-encode anchors at `begin`, so a real frame is never
/// followed early. Fixed grid and arrival pacing share this; under arrival
/// pacing [`Pacer::resend_at`] also keeps a resend that falls due soon after a
/// late one to the claim spacing and credit.
pub fn resend_anchor(
    previous: Instant,
    begin: Instant,
    static_period: Duration,
    fresh: bool,
    recovery: bool,
) -> Instant {
    if fresh || recovery {
        begin
    } else {
        crate::capture_policy::grid_next(previous + static_period, begin, static_period)
    }
}
/// Whether an encode spends arrival pacing credit. New pictures and static
/// repeats do, so repeats stay within the stream rate. A picture encoded
/// again only for the client's recovery request does not: it would hold the
/// game's next frame back by up to a period, and leave every frame for about
/// a second after it late while the credit is repaid.
pub fn counts_toward_rate(fresh: bool, recovery: bool) -> bool {
    fresh || !recovery
}

/// Whether claims wait for the capture's learned phase, for the backend that
/// opened. Only WGC's frames arrive on a composition beat the wait can align
/// with: Rubylight's display driver pushes every composed frame, and a wait for
/// the next one under GPU load held claims up to 1.25 periods. Capture `auto`
/// is planned as WGC before it opens, so the plan cannot decide this.
/// `frame_pacing_source_phase` set either way wins.
pub fn source_phase(config: &Config, backend: &str) -> bool {
    config.boolean("frame_pacing_source_phase", backend == "wgc")
}

#[cfg(test)]
mod grid_phase_tests {
    use super::*;

    fn percentile_ns(sorted: &[u64], num: usize, den: usize) -> u64 {
        let idx = ((sorted.len() - 1) * num) / den;
        sorted[idx]
    }

    #[test]
    fn fixed_grid_sustains_tight_pacing_on_59_997_fps_480hz_wgc_without_immediate_collapse() {
        // Reproduces VirtualGIT20's 59.997 FPS game on a 480 Hz WGC virtual display:
        // 480 Hz composition ticks (2.083 ms) produce 14.58 / 16.67 / 18.75 ms
        // quantized present intervals, plus 0.35-1.80 ms WGC acquire delay and
        // +833 ns/frame drift against a 60.000 Hz stream grid with limit_static_rate=true.
        const PERIOD_NS: u64 = 16_666_667;
        const REFRESH_480_NS: u64 = 2_083_333;
        const FRAME_COUNT: usize = 1_500;
        const WARMUP: usize = 120;
        const HICCUP_AT: usize = 800;

        let period = Duration::from_nanos(PERIOD_NS);
        for initial_offset_us in [0_u64, 4_000, 8_000, 12_000, 15_500] {
            let origin = Instant::now();
            let mut cadence = Cadence::new(origin + period, period, true);
            let mut rng: u64 = 0x5EED_1440_0000_0001 ^ initial_offset_us.wrapping_mul(0x9E37_79B9);
            let mut next_rand = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };

            let mut last_begin: Option<Instant> = None;
            let mut sub_jitter_ns = Vec::with_capacity(FRAME_COUNT);
            let mut waits_ns = Vec::with_capacity(FRAME_COUNT);
            let mut late_count = 0usize;
            let mut steady_count = 0usize;

            let mut hiccup_ns = 0u64;
            for frame in 0..FRAME_COUNT {
                if frame == HICCUP_AT {
                    // Mid-stream genuine frame stall (> period / 2).
                    hiccup_ns += 24_000_000;
                }
                let ideal_present_ns =
                    (initial_offset_us * 1_000) + (frame as u64) * 16_667_500 + hiccup_ns;
                // Deterministic RTSS wobble (-0.95 ms..+0.95 ms) quantized to 480 Hz.
                let wobble_ns = ((next_rand() % 1_900_001) as i64) - 950_000;
                let wobbled_ns = (ideal_present_ns as i64 + wobble_ns).max(0) as u64;
                let quantized_present_ns =
                    ((wobbled_ns + REFRESH_480_NS / 2) / REFRESH_480_NS) * REFRESH_480_NS;
                // WGC present -> acquired delay in [0.35 ms, 1.80 ms].
                let acquire_delay_ns = 350_000 + (next_rand() % 1_450_001);
                let ready = origin + Duration::from_nanos(quantized_present_ns + acquire_delay_ns);

                let due_before = cadence.deadline();
                let begin = due_before.max(ready);
                cadence.submitted_captured(begin, ready);

                let in_steady = frame >= WARMUP && !(HICCUP_AT..HICCUP_AT + 40).contains(&frame);
                if in_steady {
                    steady_count += 1;
                    if ready > due_before {
                        late_count += 1;
                    }
                    waits_ns.push(begin.saturating_duration_since(ready).as_nanos() as u64);
                    if let Some(prev) = last_begin {
                        let dt_ns = begin.saturating_duration_since(prev).as_nanos() as u64;
                        sub_jitter_ns.push(dt_ns.abs_diff(PERIOD_NS));
                    }
                }
                last_begin = Some(begin);
            }

            sub_jitter_ns.sort_unstable();
            waits_ns.sort_unstable();
            let sub_p95_ns = percentile_ns(&sub_jitter_ns, 95, 100);
            let wait_p50_ns = percentile_ns(&waits_ns, 50, 100);
            assert!(
                sub_p95_ns < 600_000,
                "offset={initial_offset_us}us: submission jitter p95 was {} us (expected < 600 us)",
                sub_p95_ns / 1_000
            );
            assert!(
                (800_000..=3_200_000).contains(&wait_p50_ns),
                "offset={initial_offset_us}us: median acq->sub wait was {} us (expected 800..=3200 us)",
                wait_p50_ns / 1_000
            );
            assert!(
                late_count * 20 < steady_count,
                "offset={initial_offset_us}us: too many late immediate dispatches ({late_count}/{steady_count})"
            );
        }
    }

    #[test]
    fn fixed_grid_recovers_from_late_miss_step_instead_of_trapping_in_black_hole() {
        let period = Duration::from_nanos(16_666_667);
        let origin = Instant::now();
        let mut cadence = Cadence::new(origin + period, period, true);

        // Lock cleanly for 40 frames at 1.0 ms ahead of due.
        let mut ready_ns = 0u64;
        for frame in 0..40_u64 {
            ready_ns = frame * 16_666_667 + 15_666_667;
            let ready = origin + Duration::from_nanos(ready_ns);
            let begin = cadence.deadline().max(ready);
            cadence.submitted_captured(begin, ready);
        }

        // Inject a permanent +2.5 ms arrival step (previously trapped forever in the
        // `captured > due + base_margin` reset black hole).
        let mut recovered_in = None;
        for step in 1..=20_u64 {
            ready_ns += 16_666_667 + if step == 1 { 2_500_000 } else { 0 };
            let ready = origin + Duration::from_nanos(ready_ns);
            let due_before = cadence.deadline();
            let begin = due_before.max(ready);
            cadence.submitted_captured(begin, ready);
            if ready <= due_before && recovered_in.is_none() {
                recovered_in = Some(step);
            }
        }

        let steps = recovered_in.expect("grid phase must slew later and recover from late misses");
        assert!(
            steps <= 8,
            "recovery after +2.5 ms step took {steps} frames (expected <= 8)"
        );
    }

    #[test]
    fn fixed_grid_preserves_phase_lock_precedence() {
        let period = Duration::from_millis(16);
        let origin = Instant::now();
        let mut cadence = Cadence::new(origin, period, true);
        let interval = Duration::from_millis(18);
        cadence.submitted_after(origin, interval);
        assert_eq!(cadence.deadline(), origin + interval);
    }
}

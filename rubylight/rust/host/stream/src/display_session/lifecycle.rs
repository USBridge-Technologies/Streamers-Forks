//! Active display lease lifecycle: [`StreamPreparation`], [`Ready`], [`CaptureTarget`],
//! pause/resume transitions, settings updates, and virtual display [`retime`].
use super::Prepared;
use super::apply::{applied_mode, retry_refused_layout};
use super::mode_report::ModeReport;
use super::monitor_override::MonitorOverride;
use super::policy::{
    frame_policy, joined_report, profile_choice, resumed_profile, stream_mode, take_profile,
};
use super::scale::holds_layout_while_paused;
use crate::state::{Launch, Shared};
use anyhow::{Context, Result};
use butterpollo_config::config::Config;
use butterpollo_media_policy::{
    display_policy::HostDisplay,
    display_session_machine::{display_serves, display_shows_game, mode_resumes},
    framegen::{Policy, Rate},
    rtsp::Negotiated,
};
use butterpollo_session::session::{Preparation, Warnings};
use butterpollo_win_display::{
    display::{self, Guard, Retained},
    display_arrangement, hdr_profile,
};
use butterpollo_win_io::limiter;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Only pending and connected streams own limiter changes. The retained game
/// display must not keep a global frame cap active after transport disconnects.
pub struct StreamPreparation {
    pub display: Arc<Ready>,
    _limiter: limiter::Lease,
}

impl Preparation<StreamPreparation> for StreamPreparation {
    fn prepared(&self) -> &Self {
        self
    }
    fn into_prepared(self: Box<Self>) -> Self {
        *self
    }
}

impl StreamPreparation {
    /// The stream shows Rubylight's virtual display, its own or a running game's.
    pub fn on_virtual_display(&self) -> bool {
        let prepared = self.display._state.lock().unwrap();
        prepared.virtual_mode || prepared.joined
    }

    pub fn report_limiter(
        &self,
        warnings: &butterpollo_session::session::Warnings,
        config: &butterpollo_config::config::Config,
    ) {
        let explicit = butterpollo_media_policy::framegen::limiter_mode(config)
            == butterpollo_media_policy::framegen::LimiterMode::Always;
        let framegen = self.display.framegen.lock().unwrap().clone();
        if let Some(message) = self._limiter.warning(&framegen, explicit) {
            warnings.set("display_limiter", message);
        } else {
            warnings.clear("display_limiter");
        }
    }
}

impl Drop for StreamPreparation {
    fn drop(&mut self) {
        {
            // Capture the choice at the last transport's disconnect, before
            // a paused lease can observe unrelated local Win+P changes. The
            // state lock also serializes this boundary with resume's reapply.
            let mut prepared = self.display._state.lock().unwrap();
            let prev_active = self.display.active.fetch_sub(1, Ordering::AcqRel);
            let detach = prepared.machine.detach_stream();
            debug_assert_eq!(prev_active == 1, detach.capture_chosen_preferences);
            debug_assert_eq!(prev_active.saturating_sub(1), detach.phase.active_streams());
            if detach.capture_chosen_preferences {
                prepared.keep_chosen_layout();
                prepared.keep_chosen_resolution();
                prepared.keep_chosen_scale();
                if self.display.clears_override_on_drop.load(Ordering::Acquire) {
                    self.display.clear_monitor_override();
                }
            }
        }
        if let Some(retained) = &self.display.retained {
            retained.stream_stopped();
        }
    }
}

/// A game may keep its display across transport disconnects. The heartbeat
/// owns the resources, not the Ready Arc, so final teardown cannot form a cycle.
pub struct Ready {
    // Retain the leases until after the worker has joined. Streaming readers
    // use the published target, never the lock held over native display I/O.
    pub(super) _state: Arc<Mutex<Prepared>>,
    target: CaptureTarget,
    pub(super) mode: (u32, u32, u32, bool, bool),
    /// Effective refresh rate in millihertz (initialized from `mode.2` and updated by `retime`
    /// so subsequent `/resume` calls match a retimed display without retiming again).
    effective_rate: std::sync::atomic::AtomicU32,
    display_hdr: Option<bool>,
    virtual_mode: bool,
    client_display: Option<HostDisplay>,
    virtual_layout: Option<String>,
    pub(super) exclusive_layout: bool,
    /// The identity of the virtual display it streams, and whether that is a
    /// running game's it joined ([`super::record_game_display`]).
    pub(super) identity: Option<String>,
    pub(super) joined: bool,
    /// One game window's stream (`Ready::window`): never kept for a
    /// reconnect, whose launch prepares and checks the window again.
    game_window: bool,
    /// Whether detaching this display's last transport clears its shared monitor override
    /// (`true` for owners, `false` for joined guests sharing the owner's override slot).
    clears_override_on_drop: AtomicBool,
    /// The launch's policy, or the stream request's once `retime` raised it.
    pub(super) framegen: Mutex<Policy>,
    mode_report: ModeReport,
    /// The size a stream turned to, for the heartbeat to give its display.
    turned: Arc<Mutex<Option<(u32, u32)>>>,
    stop: Arc<AtomicBool>,
    pub(super) active: Arc<AtomicUsize>,
    retained: Option<Arc<Retained>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Ready {
    pub fn prepare((prepared, limiter): (Prepared, limiter::Lease)) -> Result<StreamPreparation> {
        let target = CaptureTarget::new(prepared.capture_target());
        let mode = prepared.mode;
        let display_hdr = prepared.display_hdr;
        let virtual_mode = prepared.virtual_mode;
        let client_display = prepared.client_display;
        let virtual_layout = prepared.virtual_layout.clone();
        let exclusive_layout = prepared
            ._arrangement
            .as_ref()
            .is_some_and(display_arrangement::Lease::exclusive);
        let framegen = prepared.framegen.clone();
        let mode_report = prepared.mode_report.clone();
        let retained = prepared._retained.clone();
        let identity = prepared.identity.clone();
        let joined = prepared.joined;
        let state = Arc::new(Mutex::new(prepared));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_state = state.clone();
        let worker_target = target.clone();
        let worker_stop = stop.clone();
        let turned = Arc::new(Mutex::new(None));
        let worker_turned = turned.clone();
        let active = Arc::new(AtomicUsize::new(1));
        let worker_active = active.clone();
        let worker = std::thread::Builder::new()
            .name("game-display-lease".into())
            .spawn(move || {
                let mut heartbeat =
                    butterpollo_media_policy::display_policy::HeartbeatThrottle::default();
                while !worker_stop.load(Ordering::Acquire) {
                    let taken = worker_turned.lock().unwrap().take();
                    let active = worker_active.load(Ordering::Acquire) != 0;
                    let needs_work = {
                        let prepared = worker_state.lock().unwrap();
                        prepared.needs_heartbeat(active) || taken.is_some()
                    };
                    if needs_work {
                        butterpollo_win_io::input::keep_on_input_desktop();
                    }
                    let mut prepared = worker_state.lock().unwrap();
                    let result = if needs_work {
                        prepared.feed(active)
                    } else {
                        Ok(())
                    };
                    if let Some(to) = taken {
                        let followed = prepared.follow_shape(to);
                        prepared.mode_report.followed(&followed);
                    }
                    let has_armed_work = prepared.needs_heartbeat(active);
                    let base_tick = if !has_armed_work && result.is_ok() {
                        Duration::from_secs(1)
                    } else if active || result.is_err() || prepared.machine.recovery.pending {
                        Duration::from_millis(100)
                    } else {
                        Duration::from_millis(250)
                    };
                    let current = prepared.capture_target();
                    worker_target.publish(current);
                    drop(prepared);
                    match &result {
                        Ok(()) => {
                            if heartbeat.note_ok() {
                                tracing::info!("game display heartbeat recovered");
                            }
                        }
                        Err(error) => {
                            if heartbeat.note_error(&error.to_string()) {
                                tracing::warn!(%error, "game display heartbeat failed");
                            }
                        }
                    }
                    let tick = heartbeat.next_tick(base_tick, Duration::from_secs(1));
                    std::thread::park_timeout(tick);
                }
            })?;
        if let Some(retained) = &retained {
            retained.stream_started();
        }
        let display = Arc::new(Self {
            _state: state,
            target,
            mode,
            effective_rate: std::sync::atomic::AtomicU32::new(mode.2),
            display_hdr,
            virtual_mode,
            client_display,
            virtual_layout,
            exclusive_layout,
            identity,
            joined,
            game_window: false,
            clears_override_on_drop: AtomicBool::new(true),
            framegen: Mutex::new(framegen),
            mode_report,
            turned,
            stop,
            active,
            retained,
            worker: Some(worker),
        });
        Ok(StreamPreparation {
            display,
            _limiter: limiter,
        })
    }

    /// A stream of one game window, a Nucleus Co-op player's: no display is
    /// prepared, changed or kept, and no frame limit is set.
    pub fn window(
        h: &Shared,
        stream: &Negotiated,
        config: &Config,
        first: String,
        mut follow: Box<dyn FnMut() -> Result<String> + Send>,
        warnings: Arc<Warnings>,
    ) -> Result<StreamPreparation> {
        let mut framegen =
            Policy::resolve(config, Rate(stream.fps_millihz()), false, "none", false)?;
        framegen.capture = "wgc".into();
        framegen.enabled = false;
        let limiter = limiter::Lease::acquire(&h.directory, config, &framegen)?;
        let target = CaptureTarget::new((first.clone(), 0));
        let mode_report =
            ModeReport::new(warnings.clone(), (None, None, None), stream.fps_millihz());
        let display_hdr = butterpollo_media_policy::display_policy::requested_display_hdr(
            config, stream.hdr, false,
        );
        let prepared = Prepared::bare(
            h,
            first.clone(),
            framegen.clone(),
            stream_mode(stream),
            display_hdr,
            mode_report.clone(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let worker = std::thread::Builder::new()
            .name("game-window".into())
            .spawn({
                let (target, stop) = (target.clone(), stop.clone());
                move || {
                    let mut last = first;
                    while !stop.load(Ordering::Acquire) {
                        match follow() {
                            Ok(next) => {
                                if next != last {
                                    tracing::info!(from = %last, to = %next, "the stream's game window was replaced");
                                    target.publish((next.clone(), 0));
                                    last = next;
                                }
                                warnings.clear("capture_window");
                            }
                            Err(error) => warnings.set(
                                "capture_window",
                                format!("{error:#}; the stream waits for it to return"),
                            ),
                        }
                        std::thread::park_timeout(Duration::from_millis(100));
                    }
                }
            })?;
        let mode = stream_mode(stream);
        let display = Arc::new(Self {
            _state: Arc::new(Mutex::new(prepared)),
            target,
            mode,
            effective_rate: std::sync::atomic::AtomicU32::new(mode.2),
            display_hdr,
            virtual_mode: false,
            client_display: None,
            virtual_layout: None,
            exclusive_layout: false,
            identity: None,
            joined: false,
            game_window: true,
            clears_override_on_drop: AtomicBool::new(true),
            framegen: Mutex::new(framegen),
            mode_report,
            turned: Arc::new(Mutex::new(None)),
            stop,
            active: Arc::new(AtomicUsize::new(1)),
            retained: None,
            worker: Some(worker),
        });
        Ok(StreamPreparation {
            display,
            _limiter: limiter,
        })
    }

    pub fn resume(
        self: Arc<Self>,
        directory: &std::path::Path,
        config: &Config,
        warnings: Arc<Warnings>,
    ) -> Result<StreamPreparation> {
        let framegen = self.framegen.lock().unwrap().clone();
        let limiter = limiter::Lease::acquire(directory, config, &framegen)?;
        retry_refused_layout(|| {
            butterpollo_win_io::input::on_input_desktop(|| -> Result<()> {
                let mut prepared = self._state.lock().unwrap();
                let has_arrangement = prepared._arrangement.is_some();
                let warm = prepared.try_warm_resume();
                resume_or_fallback(
                    warm,
                    |applied| {
                        if has_arrangement {
                            self.mode_report.publish(Ok(applied));
                        }
                    },
                    || {
                        let fed = prepared.display.as_mut().map_or(Ok(false), Guard::resume);
                        prepared.finish_feed_with(fed, false)?;
                        if prepared._arrangement.is_some() {
                            prepared.lay_out_again()?;
                            if let Some(display) = &prepared.display {
                                display.apply_virtual_mode("after resume layout");
                            }
                            self.mode_report.publish(applied_mode(&prepared.output));
                        }
                        prepared.put_scale_back()
                    },
                )?;
                if self.clears_override_on_drop.load(Ordering::Acquire) {
                    self.target.set_monitor_override(None);
                }
                self.target.publish(prepared.capture_target());
                self.active.fetch_add(1, Ordering::AcqRel);
                prepared.machine.attach_stream();
                Ok(())
            })
        })?;
        self.mode_report.attach(warnings);
        if let Some(retained) = &self.retained {
            retained.stream_started();
        }
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
        Ok(StreamPreparation {
            display: self,
            _limiter: limiter,
        })
    }

    pub fn note_hdr_fallback(&self) {
        self.mode_report.hdr_fell_back();
    }

    pub fn clear_hdr_fallback(&self) {
        self.mode_report.hdr_restored();
    }

    /// Re-query the display's active mode after preparation commands have run (#229).
    /// Zero overhead when the display already matched the requested resolution; when
    /// `display_resolution` was warned (e.g. a multiseat RDP display or QRes script),
    /// polls briefly for the resize to settle and republishes the updated mode.
    pub fn recheck_mode_after_prep(&self) {
        if self.game_window {
            return;
        }
        let Some(requested) = self.mode_report.needs_resolution_recheck() else {
            return;
        };
        let output = self.output();
        let actual = poll_mode_for_resolution(
            requested,
            10,
            Duration::from_millis(25),
            || butterpollo_win_io::input::on_input_desktop(|| applied_mode(&output)),
            std::thread::sleep,
        );
        if let Ok((w, h, _, _)) = &actual
            && (*w, *h) == requested
        {
            tracing::info!(
                output = %output,
                width = w,
                height = h,
                "display resolution now matches after preparation commands"
            );
        }
        self.mode_report.publish(actual);
    }

    pub fn follow_settings(
        &self,
        app: Option<&butterpollo_session::state::App>,
        launch: &Launch,
        stream: &Negotiated,
        config: &Config,
    ) -> Result<()> {
        let virtual_mode = self._state.lock().unwrap().virtual_mode;
        let (framegen, _) = frame_policy(app, launch, stream, config, virtual_mode)?;
        let choice = profile_choice(launch);
        let mut prepared = self._state.lock().unwrap();
        prepared.framegen = framegen.clone();
        *self.framegen.lock().unwrap() = framegen;
        prepared.machine.hold_layout_while_paused = holds_layout_while_paused(
            config,
            prepared
                ._arrangement
                .as_ref()
                .is_some_and(display_arrangement::Lease::exclusive),
        );
        let applies = prepared.mode.3 && !prepared.joined;
        let Some(profile) = resumed_profile(
            applies,
            prepared.profile_choice.as_deref(),
            choice.as_deref(),
        ) else {
            return Ok(());
        };
        tracing::info!(output = %prepared.output, profile = ?profile, "the device's HDR profile changed while its stream was paused; the resume applies it");
        prepared.recovery_profile = profile.clone();
        let state: &mut Prepared = &mut prepared;
        let applied = butterpollo_win_io::input::on_input_desktop(|| {
            take_profile(
                &mut state._profile,
                profile.as_deref(),
                |held, profile| match held {
                    Some(lease) => lease.switch(&state.output, profile).map(|()| None),
                    None => hdr_profile::Lease::acquire(&state.output, profile).map(Some),
                },
            )
        });
        applied.context("the HDR profile could not be applied on resume")?;
        prepared.profile_choice = choice;
        Ok(())
    }

    pub fn kept_for_reconnect(&self) -> bool {
        !self.game_window
    }

    fn matches_display_hdr(&self, stream: &Negotiated, config: &Config) -> bool {
        self.display_hdr
            == butterpollo_media_policy::display_policy::requested_display_hdr(
                config,
                stream.hdr,
                self.virtual_mode,
            )
    }

    pub fn matches(&self, stream: &Negotiated, config: &Config) -> bool {
        let mode = (
            self.mode.0,
            self.mode.1,
            self.effective_rate.load(Ordering::Acquire),
            self.mode.3,
            self.mode.4,
        );
        mode == stream_mode(stream) && self.matches_display_hdr(stream, config)
    }

    pub fn resumes(&self, stream: &Negotiated, config: &Config) -> bool {
        mode_resumes(self.mode, stream_mode(stream)) && self.matches_display_hdr(stream, config)
    }

    pub fn serves(&self, requested: Option<HostDisplay>, layout: &str) -> bool {
        display_serves(
            self.client_display,
            self.virtual_layout.as_deref(),
            requested,
            layout,
        )
    }

    pub fn shows(&self, game: Option<&str>) -> bool {
        display_shows_game(self.identity.as_deref(), game)
    }

    pub fn output(&self) -> String {
        self.target.current().0
    }

    pub fn exclusive_layout(&self) -> bool {
        self.exclusive_layout
    }

    pub fn capture_target(&self) -> (String, u64) {
        self.target.current()
    }

    pub fn capture_target_with_override(&self) -> ((String, u64), bool) {
        self.target.current_with_override()
    }

    pub fn is_game_window(&self) -> bool {
        self.game_window
    }

    pub fn active_streams(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    pub fn display_target(&self) -> (String, u64) {
        self.target.display_target()
    }

    pub fn prepared_display_target(&self) -> (String, u64) {
        self.target.prepared_display_target()
    }

    pub fn set_monitor_override(&self, display: Option<String>) -> bool {
        self.target.set_monitor_override(display)
    }

    pub fn clear_monitor_override(&self) -> bool {
        self.target.set_monitor_override(None)
    }

    pub fn clear_monitor_override_if(&self, expected: &str) -> bool {
        self.target.clear_monitor_override_if(expected)
    }

    pub fn bind_monitor_override(&self, shared: Arc<MonitorOverride>, clears_on_drop: bool) {
        self.clears_override_on_drop
            .store(clears_on_drop, Ordering::Release);
        self.target.bind_monitor_override(shared);
    }

    pub fn has_monitor_override(&self) -> bool {
        self.target.has_monitor_override()
    }

    pub fn target_revision(&self) -> u64 {
        self.target.revision()
    }

    pub fn show_app_window(&self, window: Option<String>) -> bool {
        self.target.show_window(window)
    }

    pub fn capture(&self) -> String {
        self.framegen.lock().unwrap().capture.clone()
    }
}

/// Expected vs observed live state of a paused virtual display on resume.
struct WarmResumeMatch {
    layout_matches: bool,
    expected_mode: (u32, u32, u32),
    actual_mode: (u32, u32, u32),
    expected_hdr: Option<bool>,
    actual_hdr: bool,
    expected_scale: Option<u32>,
    actual_scale: Option<u32>,
}

impl WarmResumeMatch {
    fn is_warm_noop(&self) -> bool {
        if !self.layout_matches {
            return false;
        }
        if !display::timing_matches(self.expected_mode, self.actual_mode) {
            return false;
        }
        if let Some(expected_hdr) = self.expected_hdr
            && self.actual_hdr != expected_hdr
        {
            return false;
        }
        self.expected_scale
            .is_none_or(|expected_scale| self.actual_scale == Some(expected_scale))
    }
}

fn resume_or_fallback(
    warm: Option<super::AppliedMode>,
    on_warm: impl FnOnce(super::AppliedMode),
    fallback: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    if let Some(applied) = warm {
        on_warm(applied);
        Ok(true)
    } else {
        fallback()?;
        Ok(false)
    }
}

impl Prepared {
    /// Checks in a single `Topology::query()` + `monitors()` pass whether a paused
    /// virtual display is already active in the exact target layout, mode, HDR, and
    /// DPI scale. If so, renews only the driver lease and skips redundant layout,
    /// mode, and DPI mutations.
    fn try_warm_resume(&mut self) -> Option<super::AppliedMode> {
        if self._retained.is_some()
            || self.machine.recovery.pending
            || self
                .machine
                .departure_unsettled(display_arrangement::departures())
        {
            return None;
        }
        let guard = self.display.as_ref()?;
        if !guard.is_virtual() {
            return None;
        }
        let topology = display::Topology::query().ok()?;
        let monitors = topology.monitors();
        let (monitor, expected_mode, expected_hdr) = guard.virtual_warm_state(&monitors)?;
        let layout_matches = if let Some(arrangement) = &self._arrangement {
            let current_nodes = topology.nodes_of_monitors(&monitors).ok()?;
            let mut retained = self.remote_monitors();
            retained.extend(self.machine.layout_watch.kept().iter().cloned());
            arrangement.matches_current(&current_nodes, &monitors, &self.output, &retained)
        } else {
            true
        };
        let devmode = display::mode(&monitor.display_name).ok()?;
        let refresh = topology.refresh(&monitor.device_id).ok()?;
        let actual_mode = (devmode.dmPelsWidth, devmode.dmPelsHeight, refresh.0);
        let actual_hdr = monitor.hdr_enabled;
        let expected_scale_cfg = self.scale_baseline.map_or(self.recovery_scale, i64::from);
        let (expected_scale, actual_scale) = if expected_scale_cfg == 0 {
            (None, None)
        } else {
            let want = display::scale_percent(
                expected_scale_cfg,
                self.recovery_dimensions.0,
                self.recovery_dimensions.1,
            )
            .ok()?;
            let actual = display::dpi_scale(monitor).ok();
            (Some(want), actual)
        };
        let check = WarmResumeMatch {
            layout_matches,
            expected_mode,
            actual_mode,
            expected_hdr,
            actual_hdr,
            expected_scale,
            actual_scale,
        };
        if !check.is_warm_noop() {
            return None;
        }
        if let Err(error) = self.display.as_mut()?.renew_virtual() {
            tracing::debug!(
                output = %self.output,
                error = %format!("{error:#}"),
                "warm resume renewal failed; falling back to full display resume"
            );
            return None;
        }
        tracing::info!(
            output = %self.output,
            width = actual_mode.0,
            height = actual_mode.1,
            refresh_millihz = actual_mode.2,
            hdr = actual_hdr,
            "resumed virtual display via warm no-op fast path"
        );
        Some((actual_mode.0, actual_mode.1, actual_mode.2, actual_hdr))
    }
}

#[cfg(test)]
mod warm_resume_tests {
    use super::*;

    fn matched() -> WarmResumeMatch {
        WarmResumeMatch {
            layout_matches: true,
            expected_mode: (2560, 1440, 120_000),
            actual_mode: (2560, 1440, 119_880),
            expected_hdr: Some(true),
            actual_hdr: true,
            expected_scale: Some(150),
            actual_scale: Some(150),
        }
    }

    #[test]
    fn warm_resume_matches_exact_state_including_rational_refresh_and_skips_fallback() {
        assert!(matched().is_warm_noop());

        let mut published = None;
        let mut fallback_called = false;
        let used_fast = resume_or_fallback(
            Some((2560, 1440, 119_880, true)),
            |applied| published = Some(applied),
            || {
                fallback_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(used_fast);
        assert_eq!(published, Some((2560, 1440, 119_880, true)));
        assert!(!fallback_called);
    }

    #[test]
    fn warm_resume_falls_back_on_any_layout_mode_hdr_or_scale_mismatch() {
        let mut layout_bad = matched();
        layout_bad.layout_matches = false;
        assert!(!layout_bad.is_warm_noop());

        let mut res_bad = matched();
        res_bad.actual_mode = (1920, 1080, 120_000);
        assert!(!res_bad.is_warm_noop());

        let mut rate_bad = matched();
        rate_bad.actual_mode = (2560, 1440, 60_000);
        assert!(!rate_bad.is_warm_noop());

        let mut hdr_bad = matched();
        hdr_bad.actual_hdr = false;
        assert!(!hdr_bad.is_warm_noop());

        let mut scale_bad = matched();
        scale_bad.actual_scale = Some(125);
        assert!(!scale_bad.is_warm_noop());

        let mut scale_missing = matched();
        scale_missing.actual_scale = None;
        assert!(!scale_missing.is_warm_noop());

        // When no HDR or DPI scale is enforced, either live value still passes.
        let mut unpinned = matched();
        unpinned.expected_hdr = None;
        unpinned.actual_hdr = false;
        unpinned.expected_scale = None;
        unpinned.actual_scale = None;
        assert!(unpinned.is_warm_noop());

        let mut published = None;
        let mut fallback_called = false;
        let used_fast = resume_or_fallback(
            None,
            |applied| published = Some(applied),
            || {
                fallback_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(!used_fast);
        assert!(published.is_none());
        assert!(fallback_called);
    }
}

/// Poll `query` up to `retries` additional times (spaced by `step`) until the
/// display's `(width, height)` matches `requested` (#229).
pub(super) fn poll_mode_for_resolution(
    requested: (u32, u32),
    retries: usize,
    step: Duration,
    mut query: impl FnMut() -> Result<super::AppliedMode>,
    mut sleep: impl FnMut(Duration),
) -> Result<super::AppliedMode> {
    let mut last = query();
    for _ in 0..retries {
        if matches!(&last, Ok((w, h, _, _)) if (*w, *h) == requested) {
            break;
        }
        sleep(step);
        last = query();
    }
    last
}

impl Ready {
    pub fn follow_shape(&self, size: (u32, u32)) {
        *self.turned.lock().unwrap() = Some(size);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub fn log_display_diagnostics(&self, stage: &str) {
        let mut prepared = self._state.lock().unwrap();
        prepared.log_display_diagnostics(stage);
    }

    pub fn display_swap_chain(&self) -> Option<bool> {
        let mut prepared = self._state.lock().unwrap();
        let monitor = prepared.display.as_mut()?.monitor_status()?;
        Some(monitor.swap_chain)
    }

    pub fn drain_display_log(&self) {
        let mut prepared = self._state.lock().unwrap();
        if let Some(display) = prepared.display.as_mut() {
            display.drain_display_log();
        }
    }
}

/// Only copies and publication hold this lock. Lease renewal, topology queries
/// and restoration must finish before publishing a new capture identity.
#[derive(Clone)]
pub(super) struct CaptureTarget {
    display: Arc<Mutex<(String, u64)>>,
    window: Arc<Mutex<Option<String>>>,
    monitor_override: Arc<Mutex<Arc<MonitorOverride>>>,
    revision: Arc<AtomicU64>,
}

impl CaptureTarget {
    pub(super) fn new(target: (String, u64)) -> Self {
        Self {
            display: Arc::new(Mutex::new(target)),
            window: Arc::new(Mutex::new(None)),
            monitor_override: Arc::new(Mutex::new(Arc::new(MonitorOverride::default()))),
            revision: Arc::new(AtomicU64::new(1)),
        }
    }
    fn override_state(&self) -> Arc<MonitorOverride> {
        self.monitor_override.lock().unwrap().clone()
    }
    pub(super) fn bind_monitor_override(&self, shared: Arc<MonitorOverride>) {
        let mut slot = self.monitor_override.lock().unwrap();
        if !Arc::ptr_eq(&slot, &shared) {
            *slot = shared;
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }
    pub(super) fn current(&self) -> (String, u64) {
        self.current_with_override().0
    }
    pub(super) fn current_with_override(&self) -> ((String, u64), bool) {
        if let Some(overridden) = self.override_state().current() {
            return (overridden, true);
        }
        let target = match &*self.window.lock().unwrap() {
            Some(window) => (window.clone(), 0),
            None => self.display.lock().unwrap().clone(),
        };
        (target, false)
    }
    pub(super) fn display_target(&self) -> (String, u64) {
        if let Some(overridden) = self.override_state().current() {
            return overridden;
        }
        self.display.lock().unwrap().clone()
    }
    pub(super) fn prepared_display_target(&self) -> (String, u64) {
        self.display.lock().unwrap().clone()
    }
    pub(super) fn publish(&self, target: (String, u64)) {
        let mut display = self.display.lock().unwrap();
        if *display != target {
            *display = target;
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }
    pub(super) fn show_window(&self, window: Option<String>) -> bool {
        let mut shown = self.window.lock().unwrap();
        let changed = *shown != window;
        if changed {
            *shown = window;
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        changed
    }
    pub(super) fn set_monitor_override(&self, display: Option<String>) -> bool {
        self.override_state().set(display)
    }
    pub(super) fn clear_monitor_override_if(&self, expected: &str) -> bool {
        self.override_state().clear_if(expected)
    }
    pub(super) fn has_monitor_override(&self) -> bool {
        self.override_state().is_set()
    }
    pub(super) fn revision(&self) -> u64 {
        self.revision
            .load(Ordering::Acquire)
            .wrapping_add(self.override_state().revision())
    }
}

impl Drop for Ready {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
        self.retained.take();
    }
}

enum Raise {
    NotOwned,
    Refused(Rate),
    Raised(u32),
}

/// Whether RTSP only sent the rounded integer `maxFPS` corresponding to an
/// exact fractional launch rate (e.g. 59.94 -> 60 or 119.88 -> 120), in which
/// case `retime` keeps the already-prepared display and RTSS limiter instead
/// of overwriting them with the rounded integer rate.
pub(super) fn keeps_fractional_launch_rate(launch_rate: u32, stream: &Negotiated) -> bool {
    let stream_rate = stream.fps_millihz();
    launch_rate != stream_rate
        && stream_rate == stream.fps.saturating_mul(1000)
        && stream.fps == launch_rate.saturating_add(500) / 1000
}

/// Whether RTSP only refined an integer `/launch?mode=WxHxFPS` rate to its exact
/// fractional NTSC/client rate via `clientRefreshRateX100` (e.g. 60 -> 59.94,
/// 120 -> 119.88, 144 -> 143.98). A physical display already prepared for that
/// integer rate must not be torn down and re-prepared twice during launch.
pub(super) fn refines_integer_launch_rate(launch_rate: u32, stream: &Negotiated) -> bool {
    let stream_rate = stream.fps_millihz();
    launch_rate != stream_rate
        && launch_rate.is_multiple_of(1000)
        && stream_rate.saturating_add(500) / 1000 == launch_rate / 1000
}

pub fn retime(
    preparation: StreamPreparation,
    h: &Shared,
    launch: &Launch,
    stream: &Negotiated,
    config: &Config,
) -> Result<std::result::Result<StreamPreparation, StreamPreparation>> {
    let display = preparation.display.clone();
    let launch_rate = display.effective_rate.load(Ordering::Acquire);
    if !display.resumes(stream, config) {
        tracing::info!(
            client = %launch.client.name,
            "the stream asks for another size, HDR or VRR than its display has; it gets a new display"
        );
        return Ok(Err(preparation));
    }
    if keeps_fractional_launch_rate(launch_rate, stream) {
        return Ok(Ok(preparation));
    }
    let (virtual_mode, joined) = {
        let prepared = display._state.lock().unwrap();
        (prepared.virtual_mode, prepared.joined)
    };
    let app = crate::stream::launch_app(h, launch);
    let (framegen, device_mode) =
        frame_policy(app.as_ref(), launch, stream, config, virtual_mode || joined)?;
    let raised = butterpollo_win_io::input::on_input_desktop(|| -> Result<Raise> {
        let mut prepared = display._state.lock().unwrap();
        if !prepared.joined
            && (!prepared.virtual_mode
                || prepared
                    .display
                    .as_ref()
                    .is_none_or(|guard| !guard.is_virtual()))
        {
            return Ok(Raise::NotOwned);
        }
        let (display_width, display_height) = prepared.recovery_dimensions;
        let request = butterpollo_media_policy::display_policy::display_request_rate(
            config,
            display_width,
            display_height,
            framegen.display_rate,
            stream.hdr,
            prepared.virtual_mode || prepared.joined,
        )?;
        let rate = if device_mode.is_some() {
            framegen.display_rate
        } else {
            Rate(request.refresh.unwrap_or(framegen.display_rate.0))
        };
        let (applied, requested) = if prepared.joined {
            let applied = applied_mode(&prepared.output).map_or(rate.0, |actual| actual.2);
            (applied, joined_report(rate, request.hdr))
        } else {
            let Some(guard) = &prepared.display else {
                return Ok(Raise::NotOwned);
            };
            let Some(applied) = guard.raise_virtual_rate(rate) else {
                return Ok(Raise::Refused(rate));
            };
            (
                applied,
                (
                    Some((display_width, display_height)),
                    Some(applied),
                    request.hdr,
                ),
            )
        };
        prepared.framegen = framegen.clone();
        prepared.mode_report.retime(requested, stream.fps_millihz());
        prepared.mode_report.publish(applied_mode(&prepared.output));
        Ok(Raise::Raised(applied))
    })?;
    let refresh = match raised {
        Raise::Raised(refresh) => {
            display
                .effective_rate
                .store(stream.fps_millihz(), Ordering::Release);
            refresh
        }
        Raise::NotOwned if refines_integer_launch_rate(launch_rate, stream) => {
            // Stock Moonlight launches with integer `mode=WxHx60` and refines to
            // `clientRefreshRateX100:5994` in ANNOUNCE; keep the prepared physical
            // display instead of tearing down and re-applying modes mid-launch.
            {
                let mut prepared = display._state.lock().unwrap();
                prepared.framegen = framegen.clone();
            }
            display
                .effective_rate
                .store(stream.fps_millihz(), Ordering::Release);
            launch_rate
        }
        Raise::NotOwned => {
            tracing::info!(
                client = %launch.client.name,
                launch_millihz = launch_rate,
                stream_millihz = stream.fps_millihz(),
                "the stream asks for another rate than its display, which is no virtual display of the stream's own; it is prepared again"
            );
            return Ok(Err(preparation));
        }
        Raise::Refused(rate) => {
            tracing::warn!(
                client = %launch.client.name,
                launch_millihz = launch_rate,
                stream_millihz = stream.fps_millihz(),
                wanted = %rate,
                "the virtual display could not be raised to the stream's rate; keeping it, so the stream runs at its refresh"
            );
            return Ok(Ok(preparation));
        }
    };
    tracing::info!(
        client = %launch.client.name,
        launch_millihz = launch_rate,
        stream_millihz = stream.fps_millihz(),
        display_millihz = refresh,
        limiter_rate = %framegen.rate,
        limiter_enabled = framegen.enabled,
        "the stream asks for another rate than its launch; the display and the frame limiter follow it"
    );
    *display.framegen.lock().unwrap() = framegen.clone();
    {
        let mut prepared = display._state.lock().unwrap();
        display.active.fetch_add(1, Ordering::AcqRel);
        prepared.machine.attach_stream();
    }
    if let Some(retained) = &display.retained {
        retained.stream_started();
    }
    drop(preparation);
    match limiter::Lease::acquire(&h.directory, config, &framegen) {
        Ok(limiter) => Ok(Ok(StreamPreparation {
            display,
            _limiter: limiter,
        })),
        Err(error) => {
            {
                let mut prepared = display._state.lock().unwrap();
                display.active.fetch_sub(1, Ordering::AcqRel);
                let _ = prepared.machine.detach_stream();
            }
            if let Some(retained) = &display.retained {
                retained.stream_stopped();
            }
            Err(error)
        }
    }
}

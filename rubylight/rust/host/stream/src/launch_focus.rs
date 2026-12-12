//! A launched game's window brought back when it is minimised or behind its store client (issue
//! #131). A game that switches an exclusive-fullscreen mode can be left minimised, or behind the
//! Steam window that started with it, until the user clicks it in the taskbar; for a minute after
//! its window is first seen, the host does that click itself, at most three times (`process.rs`).
//!
//! Off the stream's thread, from the housekeeping loop, and never holding `current_app` across
//! process enumeration, window enumeration, or foreground changes (`runtime.rs`). The raise and the
//! window reading follow the input desktop, so a host running as the service reaches the desktop of
//! the signed-in user.
use crate::process::{FocusSnapshot, store_client};
use crate::state::Shared;
use butterpollo_win_graphics::foreground::ForegroundWindow;
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// How often the game's window is looked at; every `launch_curtain::EVERY` while a curtain is up.
pub const EVERY: Duration = Duration::from_secs(2);

/// One look, from the housekeeping loop.
pub fn watch(h: &Shared) {
    look(
        h,
        Instant::now(),
        |snapshot| snapshot.candidate_pids().unwrap_or_default(),
        game_windows,
        is_store_client,
        butterpollo_win_io::lossless::focus_quietly,
    );
}

/// One look at `now`, keeping `current_app` released while enumerating processes, reading
/// windows, resolving process image paths, and bringing the chosen window back.
fn look(
    h: &Shared,
    now: Instant,
    pids_fn: impl FnOnce(&FocusSnapshot) -> BTreeSet<u32>,
    read: impl FnOnce(&BTreeSet<u32>) -> (Vec<(u32, bool)>, Option<u32>),
    store_client: impl Fn(u32) -> bool,
    mut bring_back: impl FnMut(u32) -> bool,
) {
    let snapshot = {
        let Some(current) = h.try_current_app() else {
            return;
        };
        let Some(snapshot) = current.as_ref().and_then(|app| app.focus_snapshot(now)) else {
            return;
        };
        snapshot
    };
    let pids = pids_fn(&snapshot);
    let (windows, foreground) = if pids.is_empty() {
        (Vec::new(), None)
    } else {
        read(&pids)
    };
    let fg_is_store = foreground.is_some_and(&store_client);
    let action = {
        let Some(mut current) = h.try_current_app() else {
            return;
        };
        current.as_mut().and_then(|app| {
            app.bring_back_for(&snapshot.generation, now, windows, foreground, |_| {
                fg_is_store
            })
        })
    };
    if let Some((pid, app_name)) = action {
        let brought = bring_back(pid);
        tracing::info!(
            app = %app_name,
            pid,
            brought,
            "brought the launched game's window back to the front, as a click in the taskbar does"
        );
    }
}

fn visible_game_windows(pids: &BTreeSet<u32>) -> Vec<(u32, bool)> {
    butterpollo_win_io::window_list::visible()
        .into_iter()
        .filter(|window| {
            !window.owned && !window.tool && !window.cloaked && pids.contains(&window.pid)
        })
        .map(|window| (window.pid, window.minimized))
        .collect()
}

/// The game's unowned, uncloaked top-level windows now on the desktop (`pid`, minimised), and
/// the active non-shell process in front.
pub(crate) fn game_windows(pids: &BTreeSet<u32>) -> (Vec<(u32, bool)>, Option<u32>) {
    (
        visible_game_windows(pids),
        butterpollo_win_graphics::foreground::active_process(),
    )
}

/// The game's visible top-level windows and a single consistent foreground-window snapshot, so
/// the launch curtain reads `GetForegroundWindow()` once per look rather than racing a second
/// foreground read against the process id.
pub(crate) fn curtain_windows(
    pids: &BTreeSet<u32>,
) -> (Vec<(u32, bool)>, Option<ForegroundWindow>) {
    (
        visible_game_windows(pids),
        butterpollo_win_graphics::foreground::active_window(),
    )
}

/// Whether a process's program is a store client's or launcher's (Steam, Epic, EA, Ubisoft,
/// Xbox): its window in front of the game's is what the game is brought back over.
pub(crate) fn is_store_client(pid: u32) -> bool {
    butterpollo_win_io::process::image_path(pid).is_some_and(|path| {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(&path);
        store_client(name) || butterpollo_session::launcher_prompt::launcher_of(name).is_some()
    })
}

/// Coverage verdict for the game's foreground window during a launch curtain look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForegroundSize {
    /// Foreground belongs to the expected game process and covers the monitor (or reports
    /// exclusive Direct3D fullscreen).
    Fullscreen,
    /// Foreground belongs to the expected game process and is a small splash/launcher or
    /// zero-area transient window (`< 85%` of the monitor).
    Small,
    /// Foreground disappeared or moved to a different process before its geometry matched;
    /// must never be treated as a stable fullscreen front look.
    Mismatch,
}

/// Classifies `snapshot` for `expected_pid` against `streamed_monitor_rect`, falling back to the
/// window's nearest monitor rect when DXGI could not resolve the streamed display.
pub(crate) fn classify_foreground(
    snapshot: Option<ForegroundWindow>,
    expected_pid: u32,
    streamed_monitor_rect: Option<[i32; 4]>,
) -> ForegroundSize {
    let Some(fg) = snapshot else {
        return ForegroundSize::Mismatch;
    };
    if fg.pid != expected_pid {
        return ForegroundSize::Mismatch;
    }
    if fg.exclusive_fullscreen {
        return ForegroundSize::Fullscreen;
    }
    let width = i64::from(fg.window_rect[2]).saturating_sub(i64::from(fg.window_rect[0]));
    let height = i64::from(fg.window_rect[3]).saturating_sub(i64::from(fg.window_rect[1]));
    if width <= 0 || height <= 0 {
        return ForegroundSize::Small;
    }
    let Some(monitor) = streamed_monitor_rect.or(fg.window_monitor_rect) else {
        return ForegroundSize::Fullscreen;
    };
    if butterpollo_session::launch_curtain::window_is_small(fg.window_rect, monitor) {
        ForegroundSize::Small
    } else {
        ForegroundSize::Fullscreen
    }
}

/// Classifies a single-read foreground `snapshot` for `expected_pid` on `display` (the primary
/// monitor when `display` is empty), resolving `display`'s monitor rectangle only when needed.
pub(crate) fn foreground_size(
    display: &str,
    snapshot: Option<ForegroundWindow>,
    expected_pid: u32,
) -> ForegroundSize {
    let monitor = snapshot
        .filter(|fg| {
            fg.pid == expected_pid
                && !fg.exclusive_fullscreen
                && fg.window_rect[2] > fg.window_rect[0]
                && fg.window_rect[3] > fg.window_rect[1]
        })
        .and_then(|_| butterpollo_win_graphics::foreground::display_rect(display));
    classify_foreground(snapshot, expected_pid, monitor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::RunningApp;
    use crate::state::test_support::Fixture;
    use butterpollo_session::state::App;
    use std::collections::BTreeMap;

    fn launching_steam_app() -> RunningApp {
        let mut app = RunningApp::with_environment(&App::desktop(), BTreeMap::new()).unwrap();
        app.mark_launching();
        app.track_steam(r"C:\not-a-game");
        app
    }

    #[test]
    fn launch_focus_releases_current_app_during_os_calls() {
        let f = Fixture::new();
        *f.host.current_app.lock().unwrap() = Some(launching_steam_app());
        let mut brought_pid = None;
        look(
            &f.host,
            Instant::now(),
            |_snapshot| {
                assert!(
                    f.host.try_current_app().is_some(),
                    "candidate pid scan held current_app"
                );
                BTreeSet::from([30])
            },
            |pids| {
                assert!(
                    f.host.try_current_app().is_some(),
                    "window read held current_app"
                );
                assert_eq!(pids, &BTreeSet::from([30]));
                (vec![(30, false)], Some(99))
            },
            |pid| {
                assert!(
                    f.host.try_current_app().is_some(),
                    "store_client lookup held current_app"
                );
                pid == 99
            },
            |pid| {
                assert!(
                    f.host.try_current_app().is_some(),
                    "bring_back held current_app"
                );
                brought_pid = Some(pid);
                true
            },
        );
        assert_eq!(brought_pid, Some(30));
    }

    #[test]
    fn launch_focus_for_a_replaced_app_does_not_apply_to_its_successor() {
        let f = Fixture::new();
        *f.host.current_app.lock().unwrap() = Some(launching_steam_app());
        let mut brought = false;
        look(
            &f.host,
            Instant::now(),
            |_| BTreeSet::from([30]),
            |_| {
                *f.host.current_app.lock().unwrap() = Some(launching_steam_app());
                (vec![(30, true)], Some(99))
            },
            |pid| pid == 99,
            |_| {
                brought = true;
                true
            },
        );
        assert!(!brought, "must not bring back a replaced app");
        assert!(
            f.host
                .current_app
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .bring_back_open(Instant::now()),
            "successor keeps a clean focus window"
        );
    }

    #[test]
    fn classify_foreground_never_treats_pid_mismatch_or_missing_snapshot_as_fullscreen() {
        let monitor = [0, 0, 1920, 1080];
        let secondary = [1920, 0, 3840, 1080];
        let splash_rect = [560, 315, 1360, 765];

        // Missing foreground snapshot or shifted PID never fails open as fullscreen.
        assert_eq!(
            classify_foreground(None, 30, Some(monitor)),
            ForegroundSize::Mismatch
        );
        let shifted = ForegroundWindow {
            pid: 99,
            window_rect: monitor,
            window_monitor_rect: Some(monitor),
            exclusive_fullscreen: true,
        };
        assert_eq!(
            classify_foreground(Some(shifted), 30, Some(monitor)),
            ForegroundSize::Mismatch
        );

        // Exclusive D3D fullscreen always counts as Fullscreen even without monitor rects.
        let exclusive = ForegroundWindow {
            pid: 30,
            window_rect: [0, 0, 0, 0],
            window_monitor_rect: None,
            exclusive_fullscreen: true,
        };
        assert_eq!(
            classify_foreground(Some(exclusive), 30, None),
            ForegroundSize::Fullscreen
        );

        // Zero-area transient init window counts as Small even if no monitor rect was read.
        let zero_area = ForegroundWindow {
            pid: 30,
            window_rect: [0, 0, 0, 0],
            window_monitor_rect: None,
            exclusive_fullscreen: false,
        };
        assert_eq!(
            classify_foreground(Some(zero_area), 30, None),
            ForegroundSize::Small
        );

        // Small splash on primary monitor counts as Small, including via nearest-monitor fallback.
        let splash = ForegroundWindow {
            pid: 30,
            window_rect: splash_rect,
            window_monitor_rect: Some(monitor),
            exclusive_fullscreen: false,
        };
        assert_eq!(
            classify_foreground(Some(splash), 30, Some(monitor)),
            ForegroundSize::Small
        );
        assert_eq!(
            classify_foreground(Some(splash), 30, None),
            ForegroundSize::Small
        );

        // Normal fullscreen on primary or secondary monitor lifts immediately (also via fallback
        // or when monitor geometry is unavailable for a positive-area window).
        let fullscreen_secondary = ForegroundWindow {
            pid: 30,
            window_rect: secondary,
            window_monitor_rect: Some(secondary),
            exclusive_fullscreen: false,
        };
        assert_eq!(
            classify_foreground(Some(fullscreen_secondary), 30, Some(secondary)),
            ForegroundSize::Fullscreen
        );
        assert_eq!(
            classify_foreground(Some(fullscreen_secondary), 30, None),
            ForegroundSize::Fullscreen
        );
        let fullscreen_no_monitors = ForegroundWindow {
            pid: 30,
            window_rect: monitor,
            window_monitor_rect: None,
            exclusive_fullscreen: false,
        };
        assert_eq!(
            classify_foreground(Some(fullscreen_no_monitors), 30, None),
            ForegroundSize::Fullscreen
        );
    }
}

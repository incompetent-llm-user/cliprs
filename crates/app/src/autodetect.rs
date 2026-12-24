//! Background fullscreen / borderless game auto-detection watcher.
//!
//! Polls the foreground app, emitting only game transitions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cliprs_capture::{
    detect_active_game, foreground_window_id, is_game_process_alive, CapturedWindowInfo,
};
use cliprs_common::{ClipError, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;

/// Default polling interval between foreground game checks.
pub const DEFAULT_AUTODETECT_INTERVAL: Duration = Duration::from_millis(250);

/// Default consecutive misses required before emitting [`AutoDetectEvent::GameStopped`]
/// (750 ms at the 250 ms polling cadence) so transient focus flickers do not wipe the buffer.
pub const DEFAULT_STOP_HYSTERESIS_POLLS: u32 = 3;

/// Maximum time between full foreground-window inspections even when the cheap foreground
/// identity check reports no change, bounding detection latency for in-place changes
/// (window title updates, a focused window going fullscreen, a focused game exiting).
const FULL_INSPECT_HEARTBEAT: Duration = Duration::from_secs(2);

/// Much slower heartbeat while the foreground window is a known non-game: nothing about
/// window classification can change without a foreground change, so repeated
/// process/window/DWM inspection is wasted work (and idle OS I/O). A newly focused game
/// still triggers an immediate inspection via the foreground identity check.
const IDLE_FULL_INSPECT_HEARTBEAT: Duration = Duration::from_secs(10);

/// State transition emitted by [`GameAutoDetector`] when the active game changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoDetectEvent {
    /// A fullscreen, borderless-fullscreen, or allowlisted game window became active.
    GameStarted(CapturedWindowInfo),
    /// Focus switched directly from one detected game window to another.
    GameChanged {
        previous: CapturedWindowInfo,
        current: CapturedWindowInfo,
    },
    /// Previously tracked game exited or remained unfocused past the hysteresis threshold.
    GameStopped(CapturedWindowInfo),
}

/// Pure, deterministic state machine tracking active game transitions with hysteresis.
#[derive(Debug, Clone)]
pub struct GameDetectorState {
    active: Option<CapturedWindowInfo>,
    missing_polls: u32,
    stop_hysteresis_polls: u32,
}

impl Default for GameDetectorState {
    fn default() -> Self {
        Self::new(DEFAULT_STOP_HYSTERESIS_POLLS)
    }
}

impl GameDetectorState {
    pub fn new(stop_hysteresis_polls: u32) -> Self {
        Self {
            active: None,
            missing_polls: 0,
            stop_hysteresis_polls: stop_hysteresis_polls.max(1),
        }
    }

    /// Currently tracked active game window, if any.
    pub fn active_game(&self) -> Option<&CapturedWindowInfo> {
        self.active.as_ref()
    }

    /// Feed the latest foreground detection sample and return a transition event only when
    /// the tracked game genuinely starts, changes, or stops.
    pub fn update(&mut self, detected: Option<CapturedWindowInfo>) -> Option<AutoDetectEvent> {
        self.update_with_liveness(detected, false)
    }

    /// Feed the latest foreground detection sample together with whether the currently
    /// tracked game process/window is still alive in the background.
    ///
    /// When `active_alive` is `true` and the foreground window is no longer the game
    /// (e.g., Alt-Tab to Discord/Chrome/Cliprs), the game stays active and the replay
    /// buffer is preserved so clipping continues working in the background.
    pub fn update_with_liveness(
        &mut self,
        detected: Option<CapturedWindowInfo>,
        active_alive: bool,
    ) -> Option<AutoDetectEvent> {
        match (self.active.clone(), detected) {
            (None, None) => {
                self.missing_polls = 0;
                None
            }
            (None, Some(new_game)) => {
                self.missing_polls = 0;
                self.active = Some(new_game.clone());
                Some(AutoDetectEvent::GameStarted(new_game))
            }
            (Some(prev), Some(curr)) => {
                self.missing_polls = 0;
                if is_same_game_instance(&prev, &curr) {
                    // Refresh title/bounds silently without emitting a spurious switch event.
                    self.active = Some(curr);
                    None
                } else {
                    self.active = Some(curr.clone());
                    Some(AutoDetectEvent::GameChanged {
                        previous: prev,
                        current: curr,
                    })
                }
            }
            (Some(prev), None) => {
                if active_alive {
                    self.missing_polls = 0;
                    return None;
                }
                self.missing_polls = self.missing_polls.saturating_add(1);
                if self.missing_polls >= self.stop_hysteresis_polls {
                    self.active = None;
                    self.missing_polls = 0;
                    Some(AutoDetectEvent::GameStopped(prev))
                } else {
                    None
                }
            }
        }
    }
}

fn is_same_game_instance(a: &CapturedWindowInfo, b: &CapturedWindowInfo) -> bool {
    a.hwnd == b.hwnd && a.pid == b.pid && a.process_name.eq_ignore_ascii_case(&b.process_name)
}

/// Low-overhead background thread watching for active fullscreen/borderless games.
pub struct GameAutoDetector {
    stop_flag: Arc<AtomicBool>,
    current: Arc<Mutex<Option<CapturedWindowInfo>>>,
    rx: Receiver<AutoDetectEvent>,
    worker: Option<JoinHandle<()>>,
}

impl GameAutoDetector {
    /// Start polling `detect_active_game(allowlist)` on a background thread.
    pub fn start(
        allowlist: Vec<String>,
        poll_interval: Duration,
        stop_hysteresis_polls: u32,
    ) -> Result<Self> {
        let interval = poll_interval.max(Duration::from_millis(100));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let current = Arc::new(Mutex::new(None));
        let (tx, rx) = unbounded::<AutoDetectEvent>();

        let thread_stop = Arc::clone(&stop_flag);
        let thread_current = Arc::clone(&current);

        let handle = thread::Builder::new()
            .name("cliprs-autodetect".to_string())
            .spawn(move || {
                run_autodetect_loop(
                    allowlist,
                    interval,
                    stop_hysteresis_polls,
                    thread_stop,
                    thread_current,
                    tx,
                );
            })
            .map_err(|err| {
                ClipError::Capture(format!("failed to spawn cliprs-autodetect thread: {err}"))
            })?;

        Ok(Self {
            stop_flag,
            current,
            rx,
            worker: Some(handle),
        })
    }

    /// Borrow the event channel yielding game start/change/stop transitions.
    pub fn receiver(&self) -> &Receiver<AutoDetectEvent> {
        &self.rx
    }

    /// Poll the next [`AutoDetectEvent`] without blocking.
    pub fn try_recv(&self) -> Option<AutoDetectEvent> {
        self.rx.try_recv().ok()
    }

    /// Snapshot the currently detected active game, if any.
    pub fn current_game(&self) -> Option<CapturedWindowInfo> {
        self.current.lock().clone()
    }

    /// Stop the background polling thread cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GameAutoDetector {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_autodetect_loop(
    allowlist: Vec<String>,
    poll_interval: Duration,
    stop_hysteresis_polls: u32,
    stop_flag: Arc<AtomicBool>,
    current: Arc<Mutex<Option<CapturedWindowInfo>>>,
    tx: Sender<AutoDetectEvent>,
) {
    let mut state = GameDetectorState::new(stop_hysteresis_polls);
    let sleep_slice = Duration::from_millis(50);
    let mut cache = ForegroundInspectionCache::default();
    let mut last_full_inspect: Option<Instant> = None;

    while !stop_flag.load(Ordering::Acquire) {
        // Cheap foreground identity check (single GetForegroundWindow on Windows) lets us
        // skip the expensive full inspection — process handle opens, image-path queries,
        // DWM attributes, cross-process window text — while the outcome cannot change:
        //   * steady idle: no tracked game and an unchanged foreground window, or
        //   * steady focused game: the tracked game still owns the foreground window.
        // Alt-tabbed games (foreground != tracked game) keep the full per-interval cadence
        // so liveness hysteresis still detects exited games within the original ~750 ms.
        // Platforms without a cheap foreground query (forever `None`) always inspect fully.
        let foreground = foreground_window_id();
        let tracked_game = state.active_game().map(|game| game.hwnd);
        let since_last = last_full_inspect.map(|instant| instant.elapsed());

        if cache.should_inspect(foreground, tracked_game, since_last) {
            let detected = detect_active_game(&allowlist);
            let was_game = detected.is_some();
            let active_alive = match (state.active_game(), &detected) {
                (Some(active), None) => is_game_process_alive(active.pid, active.hwnd),
                _ => false,
            };
            if let Some(event) = state.update_with_liveness(detected, active_alive) {
                *current.lock() = state.active_game().cloned();
                if tx.send(event).is_err() {
                    break;
                }
            } else {
                *current.lock() = state.active_game().cloned();
            }
            cache.record(foreground, was_game);
            last_full_inspect = Some(Instant::now());
        }

        let mut slept = Duration::ZERO;
        while slept < poll_interval && !stop_flag.load(Ordering::Acquire) {
            let step = sleep_slice.min(poll_interval.saturating_sub(slept));
            thread::sleep(step);
            slept += step;
        }
    }
}

/// Caches the last full foreground inspection result so unchanged known non-game windows
/// are only re-inspected on a slow heartbeat.
#[derive(Debug, Default, Clone, Copy)]
struct ForegroundInspectionCache {
    last_foreground: Option<isize>,
    last_inspected_was_game: bool,
    inspected_once: bool,
}

impl ForegroundInspectionCache {
    fn should_inspect(
        &self,
        foreground: Option<isize>,
        tracked_game: Option<isize>,
        since_last: Option<Duration>,
    ) -> bool {
        if !self.inspected_once {
            return true;
        }
        // Focus moved (including appearing/disappearing) -> always re-classify immediately.
        if foreground != self.last_foreground {
            return true;
        }
        // A tracked game that is no longer focused stays on the fast cadence so the liveness
        // hysteresis can notice it exiting or a different window becoming the active game.
        if tracked_game.is_some_and(|hwnd| Some(hwnd) != foreground) {
            return true;
        }
        let heartbeat = if tracked_game.is_some() || self.last_inspected_was_game {
            FULL_INSPECT_HEARTBEAT
        } else {
            IDLE_FULL_INSPECT_HEARTBEAT
        };
        since_last.is_none_or(|elapsed| elapsed >= heartbeat)
    }

    fn record(&mut self, foreground: Option<isize>, was_game: bool) {
        self.last_foreground = foreground;
        self.last_inspected_was_game = was_game;
        self.inspected_once = true;
    }
}

#[cfg(test)]
mod tests {
    use cliprs_capture::WindowRect;

    use super::*;

    fn sample_game(hwnd: isize, pid: u32, exe: &str, tag: &str) -> CapturedWindowInfo {
        CapturedWindowInfo {
            hwnd,
            pid,
            title: tag.to_string(),
            class_name: "UnrealWindow".to_string(),
            process_name: exe.to_string(),
            game_tag: tag.to_string(),
            rect: WindowRect::from_size(0, 0, 1920, 1080),
            is_fullscreen: true,
            is_borderless: true,
            is_allowlisted: false,
        }
    }

    #[test]
    fn state_machine_handles_start_steady_hysteresis_switch_and_stop() {
        let mut state = GameDetectorState::new(2);
        let valorant = sample_game(101, 4200, "VALORANT-Win64-Shipping.exe", "Valorant");
        let cs2 = sample_game(202, 5300, "cs2.exe", "Counter-Strike 2");

        // Idle -> idle emits nothing.
        assert_eq!(state.update(None), None);
        assert!(state.active_game().is_none());

        // Idle -> GameA emits GameStarted.
        assert_eq!(
            state.update(Some(valorant.clone())),
            Some(AutoDetectEvent::GameStarted(valorant.clone()))
        );
        assert_eq!(state.active_game(), Some(&valorant));

        // Steady GameA emits nothing (no spam).
        assert_eq!(state.update(Some(valorant.clone())), None);

        // Single brief miss (Alt-Tab flash) does NOT trigger GameStopped.
        assert_eq!(state.update(None), None);
        assert_eq!(state.active_game(), Some(&valorant));

        // Returning to GameA resets miss counter cleanly.
        assert_eq!(state.update(Some(valorant.clone())), None);

        // Switching directly to GameB emits GameChanged.
        assert_eq!(
            state.update(Some(cs2.clone())),
            Some(AutoDetectEvent::GameChanged {
                previous: valorant,
                current: cs2.clone(),
            })
        );
        assert_eq!(state.active_game(), Some(&cs2));

        // Two consecutive misses exceed hysteresis -> GameStopped.
        assert_eq!(state.update(None), None);
        assert_eq!(state.update(None), Some(AutoDetectEvent::GameStopped(cs2)));
        assert!(state.active_game().is_none());
    }

    #[test]
    fn background_detector_starts_and_stops_cleanly() {
        let mut detector =
            GameAutoDetector::start(Vec::new(), Duration::from_millis(120), 2).expect("start");
        thread::sleep(Duration::from_millis(60));
        detector.stop();
    }

    #[test]
    fn alt_tab_keeps_game_active_while_process_alive_and_stops_on_exit() {
        let mut state = GameDetectorState::new(2);
        let roblox = sample_game(303, 9001, "RobloxPlayerBeta.exe", "Roblox");

        assert_eq!(
            state.update_with_liveness(Some(roblox.clone()), false),
            Some(AutoDetectEvent::GameStarted(roblox.clone()))
        );

        // Many unfocused polls while the game is still running in the background must NOT stop.
        for _ in 0..10 {
            assert_eq!(state.update_with_liveness(None, true), None);
            assert_eq!(state.active_game(), Some(&roblox));
        }

        // Once the game process actually exits, hysteresis stops it cleanly.
        assert_eq!(state.update_with_liveness(None, false), None);
        assert_eq!(
            state.update_with_liveness(None, false),
            Some(AutoDetectEvent::GameStopped(roblox))
        );
        assert!(state.active_game().is_none());
    }

    #[test]
    fn foreground_cache_only_heartbeats_slowly_for_unchanged_known_non_games() {
        let mut cache = ForegroundInspectionCache::default();
        let chrome = Some(0x1111);

        // First observation always inspects.
        assert!(cache.should_inspect(chrome, None, None));
        cache.record(chrome, false);

        // Unchanged known non-game: no inspection until the idle heartbeat elapses.
        assert!(!cache.should_inspect(chrome, None, Some(Duration::from_secs(2))));
        assert!(!cache.should_inspect(chrome, None, Some(Duration::from_secs(9))));
        assert!(cache.should_inspect(chrome, None, Some(IDLE_FULL_INSPECT_HEARTBEAT)));

        // A focus change invalidates the cache immediately, even before the heartbeat.
        assert!(cache.should_inspect(Some(0x2222), None, Some(Duration::from_millis(10))));
    }

    #[test]
    fn foreground_cache_keeps_fast_cadence_for_focused_and_alt_tabbed_games() {
        let mut cache = ForegroundInspectionCache::default();
        let game_hwnd = 0x3333;
        let game = Some(game_hwnd);

        assert!(cache.should_inspect(game, None, None));
        cache.record(game, true);

        // Focused tracked game: title/fullscreen changes can happen in place, so keep the
        // original 2 s heartbeat.
        assert!(!cache.should_inspect(game, game, Some(Duration::from_millis(500))));
        assert!(cache.should_inspect(game, game, Some(FULL_INSPECT_HEARTBEAT)));

        // Alt-tabbed game: inspect every poll so liveness hysteresis still works.
        assert!(cache.should_inspect(Some(0x4444), game, Some(Duration::ZERO)));
    }

    #[test]
    fn foreground_cache_treats_absent_foreground_as_steady_idle() {
        let mut cache = ForegroundInspectionCache::default();
        assert!(cache.should_inspect(None, None, None));
        cache.record(None, false);
        assert!(!cache.should_inspect(None, None, Some(Duration::from_secs(1))));
        assert!(cache.should_inspect(None, None, Some(IDLE_FULL_INSPECT_HEARTBEAT)));
        // A game taking focus after the idle period is detected immediately.
        assert!(cache.should_inspect(Some(0x5555), None, Some(Duration::from_millis(1))));
    }
}

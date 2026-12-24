//! Global system-wide hotkey parser, debouncer, and live-rebindable manager.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cliprs_common::{ClipError, HotkeyConfig, Result};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use parking_lot::Mutex;

/// Default quick-clip shortcut (`"Ctrl+Shift+S"` on macOS where F-keys default to media keys;
/// `"F8"` on Windows and Linux).
#[cfg(target_os = "macos")]
pub const DEFAULT_SAVE_CLIP_HOTKEY: &str = "Ctrl+Shift+S";
/// Default quick-clip shortcut (`"F8"` on Windows and Linux; `"Ctrl+Shift+S"` on macOS).
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_SAVE_CLIP_HOTKEY: &str = "F8";

/// Default debounce window preventing accidental duplicate triggers on key bounce/hold.
pub const DEFAULT_HOTKEY_DEBOUNCE: Duration = Duration::from_millis(300);

/// Logical application actions bound to system-wide hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    SaveClip,
    ToggleRecording,
    ToggleMicMute,
    OpenLibrary,
}

impl HotkeyAction {
    pub const ALL: [Self; 4] = [
        Self::SaveClip,
        Self::ToggleRecording,
        Self::ToggleMicMute,
        Self::OpenLibrary,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::SaveClip => "Save Clip",
            Self::ToggleRecording => "Toggle Recording",
            Self::ToggleMicMute => "Toggle Mic Mute",
            Self::OpenLibrary => "Open Library",
        }
    }
}

/// Parse a human-readable shortcut specification (such as `"F8"`, `"Ctrl+Shift+S"`,
/// `"Alt+F9"`, `"Win+Alt+1"`) into a [`HotKey`].
pub fn parse_hotkey(spec: &str) -> Result<HotKey> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(ClipError::Hotkey("hotkey string must not be empty".into()));
    }

    let mut mods = Modifiers::empty();
    let mut key: Option<Code> = None;

    for raw_part in trimmed.split('+') {
        let token = raw_part.trim();
        if token.is_empty() {
            return Err(ClipError::Hotkey(format!(
                "invalid empty token in hotkey {spec:?}"
            )));
        }

        if let Some(modifier) = parse_modifier(token) {
            mods |= modifier;
            continue;
        }

        if let Some(code) = parse_key_code(token) {
            if key.is_some() {
                return Err(ClipError::Hotkey(format!(
                    "hotkey {spec:?} specifies more than one primary key"
                )));
            }
            key = Some(code);
            continue;
        }

        return Err(ClipError::Hotkey(format!(
            "unrecognized key or modifier {token:?} in hotkey {spec:?}"
        )));
    }

    let code = key.ok_or_else(|| {
        ClipError::Hotkey(format!(
            "hotkey {spec:?} must include a non-modifier primary key"
        ))
    })?;

    let opt_mods = if mods.is_empty() { None } else { Some(mods) };
    Ok(HotKey::new(opt_mods, code))
}

fn parse_modifier(token: &str) -> Option<Modifiers> {
    match token.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(Modifiers::CONTROL),
        "shift" => Some(Modifiers::SHIFT),
        "alt" | "option" | "opt" => Some(Modifiers::ALT),
        "super" | "win" | "windows" | "meta" | "cmd" | "command" => Some(Modifiers::META),
        _ => None,
    }
}

fn parse_key_code(token: &str) -> Option<Code> {
    let lower = token.to_ascii_lowercase();

    // Single ASCII letter A-Z.
    if lower.len() == 1 {
        let ch = lower.as_bytes()[0];
        return match ch {
            b'a' => Some(Code::KeyA),
            b'b' => Some(Code::KeyB),
            b'c' => Some(Code::KeyC),
            b'd' => Some(Code::KeyD),
            b'e' => Some(Code::KeyE),
            b'f' => Some(Code::KeyF),
            b'g' => Some(Code::KeyG),
            b'h' => Some(Code::KeyH),
            b'i' => Some(Code::KeyI),
            b'j' => Some(Code::KeyJ),
            b'k' => Some(Code::KeyK),
            b'l' => Some(Code::KeyL),
            b'm' => Some(Code::KeyM),
            b'n' => Some(Code::KeyN),
            b'o' => Some(Code::KeyO),
            b'p' => Some(Code::KeyP),
            b'q' => Some(Code::KeyQ),
            b'r' => Some(Code::KeyR),
            b's' => Some(Code::KeyS),
            b't' => Some(Code::KeyT),
            b'u' => Some(Code::KeyU),
            b'v' => Some(Code::KeyV),
            b'w' => Some(Code::KeyW),
            b'x' => Some(Code::KeyX),
            b'y' => Some(Code::KeyY),
            b'z' => Some(Code::KeyZ),
            b'0' => Some(Code::Digit0),
            b'1' => Some(Code::Digit1),
            b'2' => Some(Code::Digit2),
            b'3' => Some(Code::Digit3),
            b'4' => Some(Code::Digit4),
            b'5' => Some(Code::Digit5),
            b'6' => Some(Code::Digit6),
            b'7' => Some(Code::Digit7),
            b'8' => Some(Code::Digit8),
            b'9' => Some(Code::Digit9),
            b'-' => Some(Code::Minus),
            b'=' => Some(Code::Equal),
            b'[' => Some(Code::BracketLeft),
            b']' => Some(Code::BracketRight),
            b'\\' => Some(Code::Backslash),
            b';' => Some(Code::Semicolon),
            b'\'' => Some(Code::Quote),
            b',' => Some(Code::Comma),
            b'.' => Some(Code::Period),
            b'/' => Some(Code::Slash),
            b'`' => Some(Code::Backquote),
            _ => None,
        };
    }

    match lower.as_str() {
        "f1" => Some(Code::F1),
        "f2" => Some(Code::F2),
        "f3" => Some(Code::F3),
        "f4" => Some(Code::F4),
        "f5" => Some(Code::F5),
        "f6" => Some(Code::F6),
        "f7" => Some(Code::F7),
        "f8" => Some(Code::F8),
        "f9" => Some(Code::F9),
        "f10" => Some(Code::F10),
        "f11" => Some(Code::F11),
        "f12" => Some(Code::F12),
        "f13" => Some(Code::F13),
        "f14" => Some(Code::F14),
        "f15" => Some(Code::F15),
        "f16" => Some(Code::F16),
        "f17" => Some(Code::F17),
        "f18" => Some(Code::F18),
        "f19" => Some(Code::F19),
        "f20" => Some(Code::F20),
        "f21" => Some(Code::F21),
        "f22" => Some(Code::F22),
        "f23" => Some(Code::F23),
        "f24" => Some(Code::F24),
        "numpad0" | "num0" => Some(Code::Numpad0),
        "numpad1" | "num1" => Some(Code::Numpad1),
        "numpad2" | "num2" => Some(Code::Numpad2),
        "numpad3" | "num3" => Some(Code::Numpad3),
        "numpad4" | "num4" => Some(Code::Numpad4),
        "numpad5" | "num5" => Some(Code::Numpad5),
        "numpad6" | "num6" => Some(Code::Numpad6),
        "numpad7" | "num7" => Some(Code::Numpad7),
        "numpad8" | "num8" => Some(Code::Numpad8),
        "numpad9" | "num9" => Some(Code::Numpad9),
        "numpadadd" | "numadd" | "plus" => Some(Code::NumpadAdd),
        "numpadsubtract" | "numsub" => Some(Code::NumpadSubtract),
        "numpadmultiply" | "nummul" => Some(Code::NumpadMultiply),
        "numpaddivide" | "numdiv" => Some(Code::NumpadDivide),
        "numpaddecimal" | "numdec" => Some(Code::NumpadDecimal),
        "numpadenter" => Some(Code::NumpadEnter),
        "space" => Some(Code::Space),
        "enter" | "return" => Some(Code::Enter),
        "tab" => Some(Code::Tab),
        "esc" | "escape" => Some(Code::Escape),
        "backspace" => Some(Code::Backspace),
        "insert" | "ins" => Some(Code::Insert),
        "delete" | "del" => Some(Code::Delete),
        "home" => Some(Code::Home),
        "end" => Some(Code::End),
        "pageup" | "pgup" => Some(Code::PageUp),
        "pagedown" | "pgdn" => Some(Code::PageDown),
        "up" | "arrowup" => Some(Code::ArrowUp),
        "down" | "arrowdown" => Some(Code::ArrowDown),
        "left" | "arrowleft" => Some(Code::ArrowLeft),
        "right" | "arrowright" => Some(Code::ArrowRight),
        "printscreen" | "prtsc" => Some(Code::PrintScreen),
        "scrolllock" => Some(Code::ScrollLock),
        "pause" => Some(Code::Pause),
        "capslock" => Some(Code::CapsLock),
        "numlock" => Some(Code::NumLock),
        "minus" => Some(Code::Minus),
        "equal" | "equals" => Some(Code::Equal),
        "bracketleft" | "openbracket" => Some(Code::BracketLeft),
        "bracketright" | "closebracket" => Some(Code::BracketRight),
        "backslash" => Some(Code::Backslash),
        "intlbackslash" => Some(Code::IntlBackslash),
        "semicolon" => Some(Code::Semicolon),
        "quote" => Some(Code::Quote),
        "comma" => Some(Code::Comma),
        "period" => Some(Code::Period),
        "slash" => Some(Code::Slash),
        "backquote" | "grave" | "backtick" => Some(Code::Backquote),
        _ => None,
    }
}

/// Format a valid shortcut string into canonical syntax (e.g. `" cmd + shift + s "` -> `"Super+Shift+S"`).
pub fn canonicalize_hotkey(spec: &str) -> Result<String> {
    let hk = parse_hotkey(spec)?;
    let mut parts: Vec<&'static str> = Vec::with_capacity(5);
    if hk.mods.contains(Modifiers::CONTROL) {
        parts.push("Ctrl");
    }
    if hk.mods.contains(Modifiers::META) {
        parts.push("Super");
    }
    if hk.mods.contains(Modifiers::ALT) {
        parts.push("Alt");
    }
    if hk.mods.contains(Modifiers::SHIFT) {
        parts.push("Shift");
    }
    if let Some(name) = canonical_code_name(hk.key) {
        parts.push(name);
        return Ok(parts.join("+"));
    }
    Ok(spec.trim().to_string())
}

fn canonical_code_name(code: Code) -> Option<&'static str> {
    Some(match code {
        Code::KeyA => "A",
        Code::KeyB => "B",
        Code::KeyC => "C",
        Code::KeyD => "D",
        Code::KeyE => "E",
        Code::KeyF => "F",
        Code::KeyG => "G",
        Code::KeyH => "H",
        Code::KeyI => "I",
        Code::KeyJ => "J",
        Code::KeyK => "K",
        Code::KeyL => "L",
        Code::KeyM => "M",
        Code::KeyN => "N",
        Code::KeyO => "O",
        Code::KeyP => "P",
        Code::KeyQ => "Q",
        Code::KeyR => "R",
        Code::KeyS => "S",
        Code::KeyT => "T",
        Code::KeyU => "U",
        Code::KeyV => "V",
        Code::KeyW => "W",
        Code::KeyX => "X",
        Code::KeyY => "Y",
        Code::KeyZ => "Z",
        Code::Digit0 => "0",
        Code::Digit1 => "1",
        Code::Digit2 => "2",
        Code::Digit3 => "3",
        Code::Digit4 => "4",
        Code::Digit5 => "5",
        Code::Digit6 => "6",
        Code::Digit7 => "7",
        Code::Digit8 => "8",
        Code::Digit9 => "9",
        Code::F1 => "F1",
        Code::F2 => "F2",
        Code::F3 => "F3",
        Code::F4 => "F4",
        Code::F5 => "F5",
        Code::F6 => "F6",
        Code::F7 => "F7",
        Code::F8 => "F8",
        Code::F9 => "F9",
        Code::F10 => "F10",
        Code::F11 => "F11",
        Code::F12 => "F12",
        Code::F13 => "F13",
        Code::F14 => "F14",
        Code::F15 => "F15",
        Code::F16 => "F16",
        Code::F17 => "F17",
        Code::F18 => "F18",
        Code::F19 => "F19",
        Code::F20 => "F20",
        Code::F21 => "F21",
        Code::F22 => "F22",
        Code::F23 => "F23",
        Code::F24 => "F24",
        Code::Numpad0 => "Numpad0",
        Code::Numpad1 => "Numpad1",
        Code::Numpad2 => "Numpad2",
        Code::Numpad3 => "Numpad3",
        Code::Numpad4 => "Numpad4",
        Code::Numpad5 => "Numpad5",
        Code::Numpad6 => "Numpad6",
        Code::Numpad7 => "Numpad7",
        Code::Numpad8 => "Numpad8",
        Code::Numpad9 => "Numpad9",
        Code::NumpadAdd => "NumpadAdd",
        Code::NumpadSubtract => "NumpadSubtract",
        Code::NumpadMultiply => "NumpadMultiply",
        Code::NumpadDivide => "NumpadDivide",
        Code::NumpadDecimal => "NumpadDecimal",
        Code::NumpadEnter => "NumpadEnter",
        Code::Space => "Space",
        Code::Enter => "Enter",
        Code::Tab => "Tab",
        Code::Escape => "Escape",
        Code::Backspace => "Backspace",
        Code::Insert => "Insert",
        Code::Delete => "Delete",
        Code::Home => "Home",
        Code::End => "End",
        Code::PageUp => "PageUp",
        Code::PageDown => "PageDown",
        Code::ArrowUp => "Up",
        Code::ArrowDown => "Down",
        Code::ArrowLeft => "Left",
        Code::ArrowRight => "Right",
        Code::PrintScreen => "PrintScreen",
        Code::ScrollLock => "ScrollLock",
        Code::Pause => "Pause",
        Code::CapsLock => "CapsLock",
        Code::NumLock => "NumLock",
        Code::Minus => "-",
        Code::Equal => "=",
        Code::BracketLeft => "[",
        Code::BracketRight => "]",
        Code::Backslash => "\\",
        Code::IntlBackslash => "IntlBackslash",
        Code::Semicolon => ";",
        Code::Quote => "'",
        Code::Comma => ",",
        Code::Period => ".",
        Code::Slash => "/",
        Code::Backquote => "`",
        _ => return None,
    })
}

/// Per-action key-bounce / rapid-repeat suppressor.
#[derive(Debug, Clone)]
pub struct HotkeyDebouncer {
    window: Duration,
    last_fired: HashMap<HotkeyAction, Instant>,
}

impl HotkeyDebouncer {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            last_fired: HashMap::new(),
        }
    }

    /// Returns `true` if `action` is allowed to fire at `now`, recording the fire timestamp.
    pub fn should_fire(&mut self, action: HotkeyAction, now: Instant) -> bool {
        if let Some(&prev) = self.last_fired.get(&action) {
            if now.saturating_duration_since(prev) < self.window {
                return false;
            }
        }
        self.last_fired.insert(action, now);
        true
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    pub fn reset(&mut self) {
        self.last_fired.clear();
    }
}

impl Default for HotkeyDebouncer {
    fn default() -> Self {
        Self::new(DEFAULT_HOTKEY_DEBOUNCE)
    }
}

#[derive(Debug, Default)]
struct SharedHotkeyState {
    by_id: HashMap<u32, HotkeyAction>,
    labels: HashMap<HotkeyAction, String>,
}

/// Thread-safe, live-updated view of active global hotkey ID -> [`HotkeyAction`] bindings.
///
/// Owned by [`HotkeyManager`] on the UI/main thread and cloned into the always-alive background
/// event dispatcher so global hotkeys continue firing even while the GUI window is hidden or
/// occluded, and Settings rebindings take effect immediately.
#[derive(Debug, Clone, Default)]
pub struct SharedHotkeyMap {
    state: Arc<Mutex<SharedHotkeyState>>,
}

impl SharedHotkeyMap {
    pub(crate) fn replace_bindings(
        &self,
        by_id: HashMap<u32, HotkeyAction>,
        labels: HashMap<HotkeyAction, String>,
    ) {
        let mut guard = self.state.lock();
        guard.by_id = by_id;
        guard.labels = labels;
    }

    /// Look up the [`HotkeyAction`] bound to OS hotkey `id`.
    pub fn lookup(&self, id: u32) -> Option<HotkeyAction> {
        self.state.lock().by_id.get(&id).copied()
    }

    /// Return the active display shortcut string for `action`, if registered.
    pub fn binding_for(&self, action: HotkeyAction) -> Option<String> {
        self.state.lock().labels.get(&action).cloned()
    }

    /// Resolve a single global hotkey event against the live binding table and `debouncer`.
    pub fn resolve_event(
        &self,
        id: u32,
        state: HotKeyState,
        debouncer: &mut HotkeyDebouncer,
        now: Instant,
    ) -> Option<HotkeyAction> {
        if state != HotKeyState::Pressed {
            return None;
        }
        let action = self.lookup(id)?;
        debouncer.should_fire(action, now).then_some(action)
    }

    /// Non-blockingly poll [`GlobalHotKeyEvent::receiver()`], returning the next debounced
    /// [`HotkeyAction`] whose key was pressed.
    pub fn poll_action(&self, debouncer: &mut HotkeyDebouncer) -> Option<HotkeyAction> {
        let rx = GlobalHotKeyEvent::receiver();
        while let Ok(event) = rx.try_recv() {
            if let Some(action) =
                self.resolve_event(event.id(), event.state(), debouncer, Instant::now())
            {
                return Some(action);
            }
        }
        None
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
struct MockHotkeyBackend {
    registered: HashSet<u32>,
    rejected: HashSet<u32>,
    register_calls: usize,
    unregister_calls: usize,
}

enum HotkeyBackend {
    Os(GlobalHotKeyManager),
    #[cfg(test)]
    Mock(MockHotkeyBackend),
}

impl HotkeyBackend {
    fn register(&mut self, hotkey: HotKey) -> std::result::Result<(), String> {
        match self {
            Self::Os(mgr) => mgr.register(hotkey).map_err(|e| e.to_string()),
            #[cfg(test)]
            Self::Mock(mock) => {
                mock.register_calls += 1;
                if mock.rejected.contains(&hotkey.id()) {
                    return Err("hotkey rejected by OS (already in use)".to_string());
                }
                if !mock.registered.insert(hotkey.id()) {
                    return Err("hotkey already registered".to_string());
                }
                Ok(())
            }
        }
    }

    fn unregister(&mut self, hotkey: HotKey) -> std::result::Result<(), String> {
        match self {
            Self::Os(mgr) => mgr.unregister(hotkey).map_err(|e| e.to_string()),
            #[cfg(test)]
            Self::Mock(mock) => {
                mock.unregister_calls += 1;
                mock.registered.remove(&hotkey.id());
                Ok(())
            }
        }
    }

    fn unregister_all(&mut self, hotkeys: &[HotKey]) -> std::result::Result<(), String> {
        match self {
            Self::Os(mgr) => mgr.unregister_all(hotkeys).map_err(|e| e.to_string()),
            #[cfg(test)]
            Self::Mock(mock) => {
                for hk in hotkeys {
                    mock.unregister_calls += 1;
                    mock.registered.remove(&hk.id());
                }
                Ok(())
            }
        }
    }
}

type ParsedHotkeySlots = [(HotkeyAction, Option<(String, HotKey)>); 4];

/// System-wide hotkey manager supporting live rebinding, temporary suspension while recording a
/// new shortcut, and per-action debouncing.
pub struct HotkeyManager {
    inner: HotkeyBackend,
    by_action: HashMap<HotkeyAction, (String, HotKey)>,
    by_id: HashMap<u32, HotkeyAction>,
    shared: SharedHotkeyMap,
    debouncer: HotkeyDebouncer,
    suspended: bool,
}

impl HotkeyManager {
    /// Initialize a new OS global hotkey manager with [`DEFAULT_HOTKEY_DEBOUNCE`].
    pub fn new() -> Result<Self> {
        Self::with_debounce(DEFAULT_HOTKEY_DEBOUNCE)
    }

    /// Initialize a new OS global hotkey manager with an explicit debounce window.
    pub fn with_debounce(debounce: Duration) -> Result<Self> {
        let inner = GlobalHotKeyManager::new().map_err(|err| {
            ClipError::Hotkey(format!("failed to initialize global hotkey manager: {err}"))
        })?;
        Ok(Self {
            inner: HotkeyBackend::Os(inner),
            by_action: HashMap::new(),
            by_id: HashMap::new(),
            shared: SharedHotkeyMap::default(),
            debouncer: HotkeyDebouncer::new(debounce),
            suspended: false,
        })
    }

    #[cfg(test)]
    fn new_mock(debounce: Duration) -> Self {
        Self {
            inner: HotkeyBackend::Mock(MockHotkeyBackend::default()),
            by_action: HashMap::new(),
            by_id: HashMap::new(),
            shared: SharedHotkeyMap::default(),
            debouncer: HotkeyDebouncer::new(debounce),
            suspended: false,
        }
    }

    /// Return a cloned thread-safe handle to the live hotkey ID -> action table.
    pub fn shared_map(&self) -> SharedHotkeyMap {
        self.shared.clone()
    }

    /// Returns `true` while OS global hotkeys are temporarily suspended (e.g. while the user is
    /// recording a new shortcut in Settings).
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// Temporarily unregister all OS global hotkeys while keeping configured `by_action` specs
    /// intact and clearing the shared map so the background dispatcher ignores keypresses during
    /// shortcut recording.
    pub fn suspend_all(&mut self) {
        if self.suspended {
            return;
        }
        self.suspended = true;
        self.shared.replace_bindings(HashMap::new(), HashMap::new());
        let hotkeys: Vec<HotKey> = self.by_action.values().map(|(_, hk)| *hk).collect();
        if !hotkeys.is_empty() {
            if let Err(err) = self.inner.unregister_all(&hotkeys) {
                tracing::warn!(error = %err, "failed to unregister one or more hotkeys while suspending");
            }
        }
        Self::drain_os_queue();
        tracing::debug!(count = hotkeys.len(), "suspended global hotkeys");
    }

    /// Re-register all active bindings previously suspended by [`Self::suspend_all`] and restore
    /// the shared dispatcher table.
    pub fn resume_all(&mut self) -> Result<()> {
        if !self.suspended {
            return Ok(());
        }
        Self::drain_os_queue();

        let mut new_by_id = HashMap::with_capacity(self.by_action.len());
        let mut errors = Vec::new();
        let mut failed_actions = Vec::new();

        for action in HotkeyAction::ALL {
            if let Some((spec, hk)) = self.by_action.get(&action).cloned() {
                match self.inner.register(hk) {
                    Ok(()) => {
                        new_by_id.insert(hk.id(), action);
                    }
                    Err(err) => {
                        tracing::warn!(
                            action = action.label(),
                            shortcut = %spec,
                            error = %err,
                            "failed to re-register global hotkey on resume"
                        );
                        errors.push(format!("{} ({spec}): {err}", action.label()));
                        failed_actions.push(action);
                    }
                }
            }
        }

        for action in failed_actions {
            self.by_action.remove(&action);
        }
        self.by_id = new_by_id;
        self.suspended = false;
        self.sync_shared();
        tracing::debug!(count = self.by_action.len(), "resumed global hotkeys");

        if errors.is_empty() {
            Ok(())
        } else {
            Err(ClipError::Hotkey(format!(
                "failed to resume global hotkeys: {}",
                errors.join("; ")
            )))
        }
    }

    fn drain_os_queue() {
        let rx = GlobalHotKeyEvent::receiver();
        while rx.try_recv().is_ok() {}
    }

    fn sync_shared(&self) {
        if self.suspended {
            self.shared.replace_bindings(HashMap::new(), HashMap::new());
            return;
        }
        let labels = self
            .by_action
            .iter()
            .map(|(&action, (spec, _))| (action, spec.clone()))
            .collect();
        self.shared.replace_bindings(self.by_id.clone(), labels);
    }

    /// Register (or live-rebind) `action` to shortcut `spec` (e.g. `"F8"`, `"Ctrl+Shift+S"`).
    ///
    /// If `action` already had a previous binding and registering the new binding fails,
    /// the previous binding is restored automatically.
    pub fn register(&mut self, action: HotkeyAction, spec: &str) -> Result<()> {
        let hotkey = parse_hotkey(spec)?;

        if let Some(&other_action) = self.by_id.get(&hotkey.id()) {
            if other_action != action {
                return Err(ClipError::Hotkey(format!(
                    "shortcut {spec:?} is already bound to {}",
                    other_action.label()
                )));
            }
            // Identical binding already active for this action; update stored display text.
            self.by_action
                .insert(action, (spec.trim().to_string(), hotkey));
            self.sync_shared();
            return Ok(());
        }

        let previous = self.by_action.remove(&action);
        if let Some((_, prev_hk)) = previous {
            self.by_id.remove(&prev_hk.id());
            if !self.suspended {
                let _ = self.inner.unregister(prev_hk);
            }
        }

        if self.suspended {
            self.by_id.insert(hotkey.id(), action);
            self.by_action
                .insert(action, (spec.trim().to_string(), hotkey));
            return Ok(());
        }

        match self.inner.register(hotkey) {
            Ok(()) => {
                self.by_id.insert(hotkey.id(), action);
                self.by_action
                    .insert(action, (spec.trim().to_string(), hotkey));
                self.sync_shared();
                tracing::info!(
                    action = action.label(),
                    shortcut = spec.trim(),
                    hotkey_id = hotkey.id(),
                    "registered global hotkey"
                );
                Ok(())
            }
            Err(err) => {
                // Roll back to previous binding if one existed.
                if let Some((prev_spec, prev_hk)) = previous {
                    if self.inner.register(prev_hk).is_ok() {
                        self.by_id.insert(prev_hk.id(), action);
                        self.by_action.insert(action, (prev_spec, prev_hk));
                    }
                }
                self.sync_shared();
                Err(ClipError::Hotkey(format!(
                    "failed to register hotkey {spec:?} for {}: {err}",
                    action.label()
                )))
            }
        }
    }

    /// Live-rebind `action` to a new shortcut string.
    pub fn rebind(&mut self, action: HotkeyAction, new_spec: &str) -> Result<()> {
        self.register(action, new_spec)
    }

    /// Unregister a single action if currently bound.
    pub fn unregister(&mut self, action: HotkeyAction) -> Result<()> {
        if let Some((_, hk)) = self.by_action.remove(&action) {
            self.by_id.remove(&hk.id());
            self.sync_shared();
            if !self.suspended {
                self.inner.unregister(hk).map_err(|err| {
                    ClipError::Hotkey(format!(
                        "failed to unregister hotkey for {}: {err}",
                        action.label()
                    ))
                })?;
            }
        }
        Ok(())
    }

    /// Unregister every currently registered hotkey.
    pub fn unregister_all(&mut self) {
        let was_suspended = self.suspended;
        let hotkeys: Vec<HotKey> = self.by_action.drain().map(|(_, (_, hk))| hk).collect();
        self.by_id.clear();
        self.suspended = false;
        self.sync_shared();
        if !was_suspended && !hotkeys.is_empty() {
            let _ = self.inner.unregister_all(&hotkeys);
        }
    }

    fn parse_config_slots(config: &HotkeyConfig) -> Result<ParsedHotkeySlots> {
        let save_spec = if config.save_clip.trim().is_empty() {
            DEFAULT_SAVE_CLIP_HOTKEY
        } else {
            config.save_clip.trim()
        };
        let raw_slots = [
            (HotkeyAction::SaveClip, save_spec),
            (
                HotkeyAction::ToggleRecording,
                config.toggle_recording.trim(),
            ),
            (HotkeyAction::ToggleMicMute, config.toggle_mic_mute.trim()),
            (HotkeyAction::OpenLibrary, config.open_library.trim()),
        ];

        let mut seen_ids = HashSet::new();
        let mut parsed_vec = Vec::with_capacity(4);
        for (action, spec) in raw_slots {
            if spec.is_empty() {
                parsed_vec.push((action, None));
                continue;
            }
            let hk = parse_hotkey(spec)?;
            if !seen_ids.insert(hk.id()) {
                return Err(ClipError::Hotkey(format!(
                    "duplicate shortcut {spec:?} assigned to {}",
                    action.label()
                )));
            }
            parsed_vec.push((action, Some((spec.to_string(), hk))));
        }

        Ok([
            parsed_vec[0].clone(),
            parsed_vec[1].clone(),
            parsed_vec[2].clone(),
            parsed_vec[3].clone(),
        ])
    }

    /// Apply all configured shortcuts from [`HotkeyConfig`].
    ///
    /// Handles swapping bindings across actions cleanly (unregistering changing or colliding old
    /// bindings before registering new ones). Empty optional action strings are skipped cleanly;
    /// `save_clip` falls back to [`DEFAULT_SAVE_CLIP_HOTKEY`] if empty.
    pub fn apply_config(&mut self, config: &HotkeyConfig) -> Result<()> {
        let desired = Self::parse_config_slots(config)?;
        let prev_snapshot = self.by_action.clone();

        // Unregister any action whose binding is changing or being cleared before registering new
        // bindings so swaps across actions (e.g. "Use default") never self-conflict.
        for (action, target) in &desired {
            let is_unchanged = match (self.by_action.get(action), target) {
                (Some((_, cur_hk)), Some((_, new_hk))) => cur_hk.id() == new_hk.id(),
                (None, None) => true,
                _ => false,
            };
            if !is_unchanged && self.by_action.contains_key(action) {
                let _ = self.unregister(*action);
            }
        }

        // Register required SaveClip first; roll back all prior bindings if it fails.
        let (_, save_entry) = &desired[0];
        if let Some((spec, _)) = save_entry {
            if let Err(err) = self.register(HotkeyAction::SaveClip, spec) {
                self.restore_snapshot(&prev_snapshot);
                return Err(err);
            }
        }

        // Register optional bindings best-effort so startup still succeeds if one optional shortcut
        // is already reserved by another app.
        for (action, entry) in &desired[1..] {
            if let Some((spec, _)) = entry {
                if let Err(err) = self.register(*action, spec) {
                    tracing::warn!(
                        action = action.label(),
                        shortcut = spec.as_str(),
                        error = %err,
                        "skipping optional global hotkey that failed to register"
                    );
                }
            }
        }

        Ok(())
    }

    /// Live-apply a Settings hotkey update with strict validation and full rollback if the OS
    /// rejects any newly changed binding (including optional actions).
    pub fn apply_live_hotkeys(
        &mut self,
        previous: &HotkeyConfig,
        next: &HotkeyConfig,
    ) -> Result<()> {
        let desired = Self::parse_config_slots(next)?;
        let prev_snapshot = self.by_action.clone();

        let prev_specs = [
            previous.save_clip.trim(),
            previous.toggle_recording.trim(),
            previous.toggle_mic_mute.trim(),
            previous.open_library.trim(),
        ];

        let mut changed_actions = [false; 4];
        for (idx, (action, target)) in desired.iter().enumerate() {
            let next_spec = target.as_ref().map_or("", |(s, _)| s.as_str());
            let spec_changed = !prev_specs[idx].eq_ignore_ascii_case(next_spec);
            let id_changed = match (self.by_action.get(action), target) {
                (Some((_, cur)), Some((_, new_hk))) => cur.id() != new_hk.id(),
                (Some(_), None) => true,
                (None, Some(_)) => spec_changed || *action == HotkeyAction::SaveClip,
                (None, None) => false,
            };
            changed_actions[idx] = spec_changed || id_changed;
        }

        // Unregister every changed action first so swapping shortcuts between rows works cleanly.
        for (idx, (action, _)) in desired.iter().enumerate() {
            if changed_actions[idx] {
                let _ = self.unregister(*action);
            }
        }

        // Register every changed non-empty action strictly; roll back all changes on OS failure.
        for (idx, (action, target)) in desired.iter().enumerate() {
            if !changed_actions[idx] {
                continue;
            }
            if let Some((spec, _)) = target {
                if let Err(err) = self.register(*action, spec) {
                    self.restore_snapshot(&prev_snapshot);
                    return Err(err);
                }
            }
        }

        self.sync_shared();
        Ok(())
    }

    fn restore_snapshot(&mut self, snapshot: &HashMap<HotkeyAction, (String, HotKey)>) {
        let was_suspended = self.suspended;
        self.unregister_all();
        self.suspended = was_suspended;
        for action in HotkeyAction::ALL {
            if let Some((spec, hk)) = snapshot.get(&action) {
                if self.suspended || self.inner.register(*hk).is_ok() {
                    self.by_id.insert(hk.id(), action);
                    self.by_action.insert(action, (spec.clone(), *hk));
                }
            }
        }
        self.sync_shared();
    }

    /// Return the currently registered shortcut string for `action`, if any.
    pub fn binding_for(&self, action: HotkeyAction) -> Option<&str> {
        self.by_action.get(&action).map(|(spec, _)| spec.as_str())
    }

    /// Non-blockingly poll the global hotkey event queue, returning the next debounced
    /// [`HotkeyAction`] whose key was pressed.
    pub fn poll_action(&mut self) -> Option<HotkeyAction> {
        let rx = GlobalHotKeyEvent::receiver();
        if self.suspended {
            while rx.try_recv().is_ok() {}
            return None;
        }
        while let Ok(event) = rx.try_recv() {
            if event.state() != HotKeyState::Pressed {
                continue;
            }
            if let Some(&action) = self.by_id.get(&event.id()) {
                if self.debouncer.should_fire(action, Instant::now()) {
                    return Some(action);
                }
            }
        }
        None
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_function_keys_and_modifier_combos() {
        let f8 = parse_hotkey("F8").expect("parse F8");
        assert!(f8.matches(Modifiers::empty(), Code::F8));

        let combo = parse_hotkey("Ctrl+Shift+S").expect("parse Ctrl+Shift+S");
        assert!(combo.matches(Modifiers::CONTROL | Modifiers::SHIFT, Code::KeyS));

        let alt_f9 = parse_hotkey("  alt + f9 ").expect("parse Alt+F9");
        assert!(alt_f9.matches(Modifiers::ALT, Code::F9));

        let win_num = parse_hotkey("Win+Alt+5").expect("parse Win+Alt+5");
        assert!(win_num.matches(Modifiers::META | Modifiers::ALT, Code::Digit5));

        for n in 1..=12 {
            let spec = format!("F{n}");
            parse_hotkey(&spec).unwrap_or_else(|e| panic!("failed to parse {spec}: {e}"));
        }
    }

    #[test]
    fn rejects_invalid_hotkey_strings() {
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("   ").is_err());
        assert!(parse_hotkey("Ctrl+Shift").is_err());
        assert!(parse_hotkey("Ctrl+A+B").is_err());
        assert!(parse_hotkey("Ctrl+").is_err());
        assert!(parse_hotkey("Ctrl+InvalidKeyName").is_err());
    }

    #[test]
    fn debouncer_suppresses_rapid_repeats_per_action() {
        let mut debouncer = HotkeyDebouncer::new(Duration::from_millis(300));
        let t0 = Instant::now();

        assert!(debouncer.should_fire(HotkeyAction::SaveClip, t0));
        assert!(!debouncer.should_fire(HotkeyAction::SaveClip, t0 + Duration::from_millis(50)));
        assert!(!debouncer.should_fire(HotkeyAction::SaveClip, t0 + Duration::from_millis(299)));

        // Different action is debounced independently.
        assert!(debouncer.should_fire(HotkeyAction::ToggleMicMute, t0 + Duration::from_millis(50)));
        assert!(
            !debouncer.should_fire(HotkeyAction::ToggleMicMute, t0 + Duration::from_millis(100))
        );

        // SaveClip fires again once debounce window elapses.
        assert!(debouncer.should_fire(HotkeyAction::SaveClip, t0 + Duration::from_millis(300)));
    }

    #[test]
    fn default_save_clip_hotkey_matches_platform_and_parses() {
        #[cfg(target_os = "macos")]
        assert_eq!(DEFAULT_SAVE_CLIP_HOTKEY, "Ctrl+Shift+S");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(DEFAULT_SAVE_CLIP_HOTKEY, "F8");

        parse_hotkey(DEFAULT_SAVE_CLIP_HOTKEY)
            .expect("platform default save_clip hotkey must parse cleanly");
    }

    #[test]
    fn shared_hotkey_map_tracks_live_rebinds_and_debounces() {
        let shared = SharedHotkeyMap::default();
        let reader = shared.clone();
        let mut debouncer = HotkeyDebouncer::new(Duration::from_millis(250));
        let t0 = Instant::now();

        let hk1 = parse_hotkey("Ctrl+Shift+S").expect("parse Ctrl+Shift+S");
        shared.replace_bindings(
            HashMap::from([(hk1.id(), HotkeyAction::SaveClip)]),
            HashMap::from([(HotkeyAction::SaveClip, "Ctrl+Shift+S".to_string())]),
        );

        assert_eq!(reader.lookup(hk1.id()), Some(HotkeyAction::SaveClip));
        assert_eq!(
            reader.binding_for(HotkeyAction::SaveClip).as_deref(),
            Some("Ctrl+Shift+S")
        );
        // Released events are ignored.
        assert_eq!(
            reader.resolve_event(hk1.id(), HotKeyState::Released, &mut debouncer, t0),
            None
        );
        // Pressed fires once and debounces immediate repeats.
        assert_eq!(
            reader.resolve_event(hk1.id(), HotKeyState::Pressed, &mut debouncer, t0),
            Some(HotkeyAction::SaveClip)
        );
        assert_eq!(
            reader.resolve_event(
                hk1.id(),
                HotKeyState::Pressed,
                &mut debouncer,
                t0 + Duration::from_millis(50)
            ),
            None
        );

        // Live rebind to F8 updates the reader immediately.
        let hk2 = parse_hotkey("F8").expect("parse F8");
        shared.replace_bindings(
            HashMap::from([(hk2.id(), HotkeyAction::SaveClip)]),
            HashMap::from([(HotkeyAction::SaveClip, "F8".to_string())]),
        );
        assert_eq!(reader.lookup(hk1.id()), None);
        assert_eq!(reader.lookup(hk2.id()), Some(HotkeyAction::SaveClip));
        assert_eq!(
            reader.binding_for(HotkeyAction::SaveClip).as_deref(),
            Some("F8")
        );
        assert_eq!(
            reader.resolve_event(
                hk2.id(),
                HotKeyState::Pressed,
                &mut debouncer,
                t0 + Duration::from_millis(300)
            ),
            Some(HotkeyAction::SaveClip)
        );
    }

    #[test]
    fn parses_all_modifier_aliases_keys_and_canonicalizes() {
        let cases = [
            ("Cmd+S", Modifiers::META, Code::KeyS, "Super+S"),
            (
                "Command+Shift+S",
                Modifiers::META | Modifiers::SHIFT,
                Code::KeyS,
                "Super+Shift+S",
            ),
            ("Super+1", Modifiers::META, Code::Digit1, "Super+1"),
            (
                "Win+Alt+5",
                Modifiers::META | Modifiers::ALT,
                Code::Digit5,
                "Super+Alt+5",
            ),
            ("Meta+K", Modifiers::META, Code::KeyK, "Super+K"),
            (
                "Ctrl+Shift+S",
                Modifiers::CONTROL | Modifiers::SHIFT,
                Code::KeyS,
                "Ctrl+Shift+S",
            ),
            ("Control+A", Modifiers::CONTROL, Code::KeyA, "Ctrl+A"),
            ("Alt+F10", Modifiers::ALT, Code::F10, "Alt+F10"),
            ("Option+K", Modifiers::ALT, Code::KeyK, "Alt+K"),
            ("Shift+Space", Modifiers::SHIFT, Code::Space, "Shift+Space"),
            (
                "Ctrl+Numpad0",
                Modifiers::CONTROL,
                Code::Numpad0,
                "Ctrl+Numpad0",
            ),
            (
                "Ctrl+NumpadAdd",
                Modifiers::CONTROL,
                Code::NumpadAdd,
                "Ctrl+NumpadAdd",
            ),
            ("Alt+PageUp", Modifiers::ALT, Code::PageUp, "Alt+PageUp"),
            ("Alt+Left", Modifiers::ALT, Code::ArrowLeft, "Alt+Left"),
            ("Ctrl+;", Modifiers::CONTROL, Code::Semicolon, "Ctrl+;"),
            ("Alt+`", Modifiers::ALT, Code::Backquote, "Alt+`"),
            (
                "PrintScreen",
                Modifiers::empty(),
                Code::PrintScreen,
                "PrintScreen",
            ),
        ];

        for (spec, expected_mods, expected_code, expected_canon) in cases {
            let parsed = parse_hotkey(spec).unwrap_or_else(|e| panic!("parse {spec:?}: {e}"));
            assert!(
                parsed.matches(expected_mods, expected_code),
                "spec {spec:?} did not match ({expected_mods:?}, {expected_code:?})"
            );
            let canon = canonicalize_hotkey(spec).expect("canonicalize");
            assert_eq!(canon, expected_canon);
            let reparsed = parse_hotkey(&canon).expect("reparse canonical");
            assert_eq!(reparsed.id(), parsed.id());
        }

        // Every F1..=F24, A..=Z, 0..=9, Numpad0..=9, punctuation, and navigation key parses cleanly.
        for n in 1..=24 {
            parse_hotkey(&format!("F{n}")).expect("function key");
        }
        for ch in 'A'..='Z' {
            parse_hotkey(&format!("Alt+{ch}")).expect("letter key");
        }
        for d in '0'..='9' {
            parse_hotkey(&format!("Ctrl+{d}")).expect("digit key");
            parse_hotkey(&format!("Ctrl+Numpad{d}")).expect("numpad key");
        }
        for sym in ["-", "=", "[", "]", "\\", ";", "'", ",", ".", "/", "`"] {
            parse_hotkey(&format!("Ctrl+{sym}")).expect("punctuation key");
        }
    }

    #[test]
    fn roundtrips_every_egui_key_to_hotkey_string_through_parse_hotkey() {
        use crate::ui::components::egui_key_to_hotkey_string;

        let mod_sets = [
            egui::Modifiers::NONE,
            egui::Modifiers {
                ctrl: true,
                shift: true,
                ..egui::Modifiers::NONE
            },
            egui::Modifiers {
                alt: true,
                ..egui::Modifiers::NONE
            },
            egui::Modifiers {
                mac_cmd: true,
                command: true,
                shift: true,
                ..egui::Modifiers::NONE
            },
        ];

        let mut verified_count = 0usize;
        for &key in egui::Key::ALL {
            for mods in mod_sets {
                if let Some(spec) = egui_key_to_hotkey_string(key, mods) {
                    parse_hotkey(&spec).unwrap_or_else(|err| {
                        panic!("parse_hotkey({spec:?}) failed for ({key:?}, {mods:?}): {err}")
                    });
                    verified_count += 1;
                }
            }
        }
        assert!(
            verified_count >= 250,
            "expected comprehensive coverage across egui::Key::ALL, got {verified_count}"
        );
    }

    #[test]
    fn suspend_and_resume_unregisters_os_clears_shared_and_restores_bindings() {
        let mut mgr = HotkeyManager::new_mock(Duration::from_millis(250));
        let shared = mgr.shared_map();

        let cfg = HotkeyConfig {
            save_clip: "Ctrl+Shift+S".to_string(),
            toggle_recording: "Alt+F9".to_string(),
            toggle_mic_mute: "Alt+M".to_string(),
            open_library: "Alt+F11".to_string(),
        };
        mgr.apply_config(&cfg).expect("apply initial hotkeys");

        let save_hk = parse_hotkey("Ctrl+Shift+S").unwrap();
        let rec_hk = parse_hotkey("Alt+F9").unwrap();

        assert!(!mgr.is_suspended());
        assert_eq!(shared.lookup(save_hk.id()), Some(HotkeyAction::SaveClip));
        assert_eq!(
            shared.lookup(rec_hk.id()),
            Some(HotkeyAction::ToggleRecording)
        );
        if let HotkeyBackend::Mock(ref mock) = mgr.inner {
            assert_eq!(mock.registered.len(), 4);
        }

        // Suspending unregisters all OS hotkeys and clears shared map while keeping by_action specs.
        mgr.suspend_all();
        assert!(mgr.is_suspended());
        assert_eq!(
            mgr.binding_for(HotkeyAction::SaveClip),
            Some("Ctrl+Shift+S")
        );
        assert_eq!(
            mgr.binding_for(HotkeyAction::ToggleRecording),
            Some("Alt+F9")
        );
        assert_eq!(shared.lookup(save_hk.id()), None);
        assert_eq!(shared.lookup(rec_hk.id()), None);
        assert_eq!(shared.binding_for(HotkeyAction::SaveClip), None);
        if let HotkeyBackend::Mock(ref mock) = mgr.inner {
            assert!(
                mock.registered.is_empty(),
                "all OS hotkeys must be unregistered while suspended"
            );
        }

        // Second suspend_all is an idempotent no-op.
        let unreg_before = match mgr.inner {
            HotkeyBackend::Mock(ref mock) => mock.unregister_calls,
            _ => 0,
        };
        mgr.suspend_all();
        if let HotkeyBackend::Mock(ref mock) = mgr.inner {
            assert_eq!(mock.unregister_calls, unreg_before);
        }

        // Resuming re-registers all 4 bindings and restores shared map lookups.
        mgr.resume_all().expect("resume all hotkeys");
        assert!(!mgr.is_suspended());
        assert_eq!(shared.lookup(save_hk.id()), Some(HotkeyAction::SaveClip));
        assert_eq!(
            shared.lookup(rec_hk.id()),
            Some(HotkeyAction::ToggleRecording)
        );
        assert_eq!(
            shared.binding_for(HotkeyAction::SaveClip).as_deref(),
            Some("Ctrl+Shift+S")
        );
        if let HotkeyBackend::Mock(ref mock) = mgr.inner {
            assert_eq!(mock.registered.len(), 4);
        }

        // Second resume_all is an idempotent no-op.
        mgr.resume_all().expect("idempotent resume");
    }

    #[test]
    fn apply_live_hotkeys_handles_swaps_and_rolls_back_on_os_rejection() {
        let mut mgr = HotkeyManager::new_mock(Duration::from_millis(250));
        let shared = mgr.shared_map();

        let initial = HotkeyConfig {
            save_clip: "Alt+F10".to_string(),
            toggle_recording: "Ctrl+Shift+S".to_string(),
            toggle_mic_mute: "Alt+M".to_string(),
            open_library: "Alt+F11".to_string(),
        };
        mgr.apply_config(&initial).expect("apply initial");

        // Swap SaveClip and ToggleRecording (simulating clicking the "Reset" defaults button).
        let swapped = HotkeyConfig {
            save_clip: "Ctrl+Shift+S".to_string(),
            toggle_recording: "Alt+F10".to_string(),
            toggle_mic_mute: "Alt+M".to_string(),
            open_library: String::new(), // cleared optional binding
        };
        mgr.apply_live_hotkeys(&initial, &swapped)
            .expect("swapping bindings across actions must succeed");

        assert_eq!(
            mgr.binding_for(HotkeyAction::SaveClip),
            Some("Ctrl+Shift+S")
        );
        assert_eq!(
            mgr.binding_for(HotkeyAction::ToggleRecording),
            Some("Alt+F10")
        );
        assert_eq!(mgr.binding_for(HotkeyAction::OpenLibrary), None);
        assert_eq!(
            shared.binding_for(HotkeyAction::SaveClip).as_deref(),
            Some("Ctrl+Shift+S")
        );

        // Simulate OS rejecting `Super+Space` (e.g. macOS Spotlight).
        let blocked = parse_hotkey("Super+Space").unwrap();
        if let HotkeyBackend::Mock(ref mut mock) = mgr.inner {
            mock.rejected.insert(blocked.id());
        }
        let attempt = HotkeyConfig {
            save_clip: "Super+Space".to_string(),
            ..swapped.clone()
        };
        assert!(mgr.apply_live_hotkeys(&swapped, &attempt).is_err());

        // Previous bindings must remain fully registered and intact after rollback!
        assert_eq!(
            mgr.binding_for(HotkeyAction::SaveClip),
            Some("Ctrl+Shift+S")
        );
        assert_eq!(
            shared.binding_for(HotkeyAction::SaveClip).as_deref(),
            Some("Ctrl+Shift+S")
        );
        if let HotkeyBackend::Mock(ref mock) = mgr.inner {
            let save_hk = parse_hotkey("Ctrl+Shift+S").unwrap();
            let rec_hk = parse_hotkey("Alt+F10").unwrap();
            let mic_hk = parse_hotkey("Alt+M").unwrap();
            assert!(mock.registered.contains(&save_hk.id()));
            assert!(mock.registered.contains(&rec_hk.id()));
            assert!(mock.registered.contains(&mic_hk.id()));
            assert!(!mock.registered.contains(&blocked.id()));
        }
    }
}

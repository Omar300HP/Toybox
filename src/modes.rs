//! The app's mode state machine (pure logic, no Windows or GPU types).
//!
//! ```text
//!  Home --start--> Playing --Ctrl+Alt+Shift+Q--> UnlockPrompt
//!   ^                 |  ^                          |   |
//!   |   invisible     |  +--- Esc / 12 s idle / ----+   |
//!   +---- password ---+       3 wrong attempts          |
//!   +------------------- correct password --------------+
//! ```
//!
//! Home is unlocked; Playing and UnlockPrompt are locked. A password is
//! always required to get back to Home.

use crate::keymap::{KeyPress, VK_BACK, VK_ESCAPE, VK_Q, VK_RETURN};
use crate::unlock::UnlockRing;

/// Seconds without a key press before the unlock prompt closes itself.
pub const PROMPT_TIMEOUT_S: f32 = 12.0;
/// Wrong answers allowed in the unlock prompt.
pub const PROMPT_MAX_ATTEMPTS: u32 = 3;
/// Duration of the "wrong password" shake animation.
pub const SHAKE_S: f32 = 0.45;

/// The three app modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Settings screen, nothing locked.
    Home,
    /// Toddler play, everything locked.
    Playing,
    /// Password box over the play screen, still locked.
    UnlockPrompt,
}

impl Mode {
    /// Name used in the test log (`STATE <name>`).
    pub fn name(self) -> &'static str {
        match self {
            Mode::Home => "Home",
            Mode::Playing => "Playing",
            Mode::UnlockPrompt => "UnlockPrompt",
        }
    }

    /// True when keyboard/focus locks must be active.
    pub fn is_locked(self) -> bool {
        self != Mode::Home
    }
}

/// State of the unlock prompt overlay.
#[derive(Debug, Clone, Default)]
pub struct PromptState {
    /// Characters typed so far (shown masked).
    pub typed: String,
    /// Wrong attempts so far.
    pub wrong_attempts: u32,
    /// Seconds since the last key press.
    pub idle: f32,
    /// Remaining shake animation time (seconds).
    pub shake: f32,
}

/// What a key press did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyOutcome {
    /// The key should make toys/sounds (normal toddler smash).
    pub smash: bool,
    /// The mode changed to this.
    pub changed_to: Option<Mode>,
}

/// The mode state machine.
#[derive(Debug, Clone)]
pub struct ModeMachine {
    mode: Mode,
    /// Unlock prompt state (meaningful in [`Mode::UnlockPrompt`]).
    pub prompt: PromptState,
    ring: UnlockRing,
}

impl ModeMachine {
    /// Creates the machine in `start` mode.
    pub fn new(start: Mode) -> Self {
        Self {
            mode: start,
            prompt: PromptState::default(),
            ring: UnlockRing::default(),
        }
    }

    /// Current mode.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    fn go(&mut self, to: Mode) -> Option<Mode> {
        if to == self.mode {
            return None;
        }
        self.mode = to;
        self.prompt = PromptState::default();
        self.ring.clear();
        Some(to)
    }

    /// Home -> Playing (the "Start Playing" button).
    pub fn start_playing(&mut self) -> Option<Mode> {
        if self.mode == Mode::Home {
            self.go(Mode::Playing)
        } else {
            None
        }
    }

    /// Handles a locked key press. `verify` checks a password candidate.
    pub fn on_key(&mut self, key: KeyPress, verify: &dyn Fn(&str) -> bool) -> KeyOutcome {
        match self.mode {
            Mode::Home => KeyOutcome::default(),
            Mode::Playing => {
                if key.ctrl && key.alt && key.shift && key.vk == VK_Q {
                    return KeyOutcome {
                        smash: false,
                        changed_to: self.go(Mode::UnlockPrompt),
                    };
                }
                if let Some(ch) = key.ch {
                    if self.ring.push(ch, verify) {
                        return KeyOutcome {
                            smash: false,
                            changed_to: self.go(Mode::Home),
                        };
                    }
                }
                KeyOutcome {
                    smash: true,
                    changed_to: None,
                }
            }
            Mode::UnlockPrompt => {
                self.prompt.idle = 0.0;
                let changed_to = match key.vk {
                    VK_ESCAPE => self.go(Mode::Playing),
                    VK_BACK => {
                        self.prompt.typed.pop();
                        None
                    }
                    VK_RETURN => {
                        if verify(&self.prompt.typed) {
                            self.go(Mode::Home)
                        } else {
                            self.prompt.wrong_attempts += 1;
                            self.prompt.typed.clear();
                            self.prompt.shake = SHAKE_S;
                            if self.prompt.wrong_attempts >= PROMPT_MAX_ATTEMPTS {
                                self.go(Mode::Playing)
                            } else {
                                None
                            }
                        }
                    }
                    _ => {
                        if let Some(ch) = key.ch {
                            if self.prompt.typed.len() < crate::config::MAX_PASSWORD_LEN {
                                self.prompt.typed.push(ch);
                            }
                        }
                        None
                    }
                };
                KeyOutcome {
                    smash: false,
                    changed_to,
                }
            }
        }
    }

    /// Advances timers; may close the prompt after [`PROMPT_TIMEOUT_S`].
    pub fn tick(&mut self, dt: f32) -> Option<Mode> {
        if self.mode != Mode::UnlockPrompt {
            return None;
        }
        self.prompt.shake = (self.prompt.shake - dt).max(0.0);
        self.prompt.idle += dt;
        if self.prompt.idle >= PROMPT_TIMEOUT_S {
            return self.go(Mode::Playing);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::vk_to_char;

    fn pw(s: &str) -> bool {
        s.eq_ignore_ascii_case("parent")
    }

    fn key(vk: u32) -> KeyPress {
        KeyPress::plain(vk)
    }

    fn type_text(m: &mut ModeMachine, text: &str) -> Vec<KeyOutcome> {
        text.chars()
            .map(|c| {
                let vk = c.to_ascii_uppercase() as u32;
                assert!(vk_to_char(vk).is_some());
                m.on_key(key(vk), &pw)
            })
            .collect()
    }

    fn open_prompt(m: &mut ModeMachine) -> KeyOutcome {
        let combo = KeyPress {
            vk: VK_Q,
            ch: Some('q'),
            ctrl: true,
            alt: true,
            shift: true,
            win: false,
        };
        m.on_key(combo, &pw)
    }

    #[test]
    fn home_to_playing() {
        let mut m = ModeMachine::new(Mode::Home);
        assert!(!m.mode().is_locked());
        assert_eq!(m.start_playing(), Some(Mode::Playing));
        assert!(m.mode().is_locked());
        assert_eq!(m.start_playing(), None);
    }

    #[test]
    fn keys_smash_while_playing() {
        let mut m = ModeMachine::new(Mode::Playing);
        let out = m.on_key(key(0x41), &pw);
        assert!(out.smash);
        assert_eq!(out.changed_to, None);
    }

    #[test]
    fn invisible_password_goes_home() {
        let mut m = ModeMachine::new(Mode::Playing);
        let outs = type_text(&mut m, "asdfPARENT");
        assert_eq!(outs.last().unwrap().changed_to, Some(Mode::Home));
        assert_eq!(m.mode(), Mode::Home);
    }

    #[test]
    fn shortcut_opens_prompt_but_never_unlocks() {
        let mut m = ModeMachine::new(Mode::Playing);
        let out = open_prompt(&mut m);
        assert_eq!(out.changed_to, Some(Mode::UnlockPrompt));
        assert!(!out.smash);
        assert!(m.mode().is_locked());
        // Pressing it again inside the prompt does not unlock either.
        let out = open_prompt(&mut m);
        assert_eq!(out.changed_to, None);
        assert_eq!(m.mode(), Mode::UnlockPrompt);
        assert_eq!(m.prompt.typed, "q");
    }

    #[test]
    fn prompt_three_wrong_back_to_playing() {
        let mut m = ModeMachine::new(Mode::Playing);
        open_prompt(&mut m);
        for attempt in 1..=3 {
            type_text(&mut m, "wrong");
            let out = m.on_key(key(VK_RETURN), &pw);
            if attempt < 3 {
                assert_eq!(out.changed_to, None);
                assert_eq!(m.prompt.wrong_attempts, attempt);
                assert!(m.prompt.typed.is_empty());
                assert!(m.prompt.shake > 0.0);
            } else {
                assert_eq!(out.changed_to, Some(Mode::Playing));
            }
        }
        assert_eq!(m.mode(), Mode::Playing);
    }

    #[test]
    fn prompt_correct_goes_home() {
        let mut m = ModeMachine::new(Mode::Playing);
        open_prompt(&mut m);
        type_text(&mut m, "parenx");
        m.on_key(key(VK_BACK), &pw);
        type_text(&mut m, "t");
        assert_eq!(m.prompt.typed, "parent");
        let out = m.on_key(key(VK_RETURN), &pw);
        assert_eq!(out.changed_to, Some(Mode::Home));
    }

    #[test]
    fn prompt_esc_back_to_playing() {
        let mut m = ModeMachine::new(Mode::Playing);
        open_prompt(&mut m);
        type_text(&mut m, "par");
        let out = m.on_key(key(VK_ESCAPE), &pw);
        assert_eq!(out.changed_to, Some(Mode::Playing));
    }

    #[test]
    fn prompt_times_out() {
        let mut m = ModeMachine::new(Mode::Playing);
        open_prompt(&mut m);
        for _ in 0..100 {
            assert_eq!(m.tick(0.1), None); // 10 s
        }
        type_text(&mut m, "a"); // resets the idle timer
        for _ in 0..110 {
            assert_eq!(m.tick(0.1), None); // 11 s
        }
        let mut result = None;
        for _ in 0..20 {
            result = result.or(m.tick(0.1));
        }
        assert_eq!(result, Some(Mode::Playing));
    }

    #[test]
    fn home_ignores_keys() {
        let mut m = ModeMachine::new(Mode::Home);
        let outs = type_text(&mut m, "parent");
        assert!(outs.iter().all(|o| !o.smash && o.changed_to.is_none()));
    }
}

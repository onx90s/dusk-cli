//! Professional activity labels shared by the main chat and agent panel.

use std::time::Instant;

use pi_ai::{AssistantMessage, ContentBlock};
use pi_tui::components::LoaderIndicatorOptions;

use super::components::StatusKind;
use super::mode::InteractiveMode;
use super::placeholders::{next_hint, prompt_hint};
use crate::theme::{ThemeColor, theme};

/// Fixed-width terminal frames drawn by the existing UI timer.
pub(super) enum ActivityMotion {
    Search,
    Read,
    Compact,
}

impl ActivityMotion {
    fn frames(self) -> (&'static [&'static str], u64) {
        self.frames_for(pi_tui::terminal::supports_unicode_spinner())
    }

    fn frames_for(self, unicode: bool) -> (&'static [&'static str], u64) {
        if !unicode {
            return match self {
                Self::Search => (&["= ", "==", " =", " -"], 135),
                Self::Read => (&[". ", "o ", "O ", "o ", ". ", "  "], 150),
                Self::Compact => (&["-", "+", "*", "+"], 170),
            };
        }
        match self {
            Self::Search => (&["▖▏", "▌▏", "▌▖", "▖▌", "▏▌", "▏▖"], 135),
            Self::Read => (&["▁▃", "▂▅", "▄▇", "▇▄", "▅▂", "▃▁"], 150),
            Self::Compact => (&["◇", "◈", "◆", "◈"], 170),
        }
    }

    pub(super) fn indicator(self, color: ThemeColor) -> LoaderIndicatorOptions {
        let (frames, interval_ms) = self.frames();
        let theme = theme();
        LoaderIndicatorOptions {
            frames: Some(frames.iter().map(|frame| theme.fg(color, frame)).collect()),
            interval_ms: Some(interval_ms),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RunActivity {
    #[default]
    Idle,
    Working,
    Thinking,
    Responding,
}

impl RunActivity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Working => "Working",
            Self::Thinking => "Thinking",
            Self::Responding => "Responding",
        }
    }

    pub fn for_assistant(message: &AssistantMessage) -> Self {
        match message.content.last() {
            Some(ContentBlock::Thinking { .. }) => Self::Thinking,
            Some(ContentBlock::Text { .. }) => Self::Responding,
            _ => Self::Working,
        }
    }

    pub(super) fn indicator(self) -> Option<LoaderIndicatorOptions> {
        // Keep Dusk's standard spinner animation across Working, Thinking, and Responding.
        match self {
            Self::Idle | Self::Working | Self::Thinking | Self::Responding => None,
        }
    }
}

impl InteractiveMode {
    pub(super) fn advance_placeholder(&self) {
        let next = {
            let mut state = self.state.borrow_mut();
            state.placeholder_index = next_hint(state.placeholder_index);
            state.placeholder_index
        };
        if !self.session().is_streaming() {
            self.editor.set_placeholder(prompt_hint(next));
        }
    }

    pub(super) fn begin_main_run(&self) {
        self.state.borrow_mut().run_started_at = Some(Instant::now());
        self.set_main_activity(RunActivity::Working);
    }

    pub(super) fn finish_main_run(&self) {
        self.state.borrow_mut().run_started_at = None;
        self.set_main_activity(RunActivity::Idle);
    }

    pub(super) fn set_main_activity(&self, activity: RunActivity) {
        let (active, custom_message, custom_indicator) = {
            let mut state = self.state.borrow_mut();
            if state.main_activity == activity {
                return;
            }
            state.main_activity = activity;
            if activity == RunActivity::Idle {
                return;
            }
            (
                state.active_status.clone(),
                state.extensions.working_message.is_some(),
                state.extensions.working_indicator.is_some(),
            )
        };
        if let Some(active) = active
            && let Ok(mut active) = active.try_borrow_mut()
            && active.kind() == StatusKind::Working
        {
            if !custom_message {
                active.set_message(activity.label());
            }
            if !custom_indicator {
                active.set_indicator(activity.indicator());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_activity_tracks_the_current_phase() {
        let mut message = AssistantMessage::default();
        assert_eq!(RunActivity::for_assistant(&message).label(), "Working");
        message.content.push(ContentBlock::Thinking {
            thinking: "hmm".into(),
            thinking_signature: None,
            redacted: false,
        });
        assert_eq!(RunActivity::for_assistant(&message).label(), "Thinking");
        message.content.push(ContentBlock::text("answer"));
        assert_eq!(RunActivity::for_assistant(&message).label(), "Responding");
    }

    #[test]
    fn activity_motion_falls_back_to_ascii_frames_on_legacy_windows_consoles() {
        for motion in [ActivityMotion::Search, ActivityMotion::Read, ActivityMotion::Compact] {
            let (frames, interval) = motion.frames_for(false);
            assert!(frames.len() >= 4 && interval > 0);
            assert!(frames.iter().all(|frame| frame.is_ascii()), "{frames:?}");
        }
        let (unicode_frames, _) = ActivityMotion::Search.frames_for(true);
        assert_eq!(unicode_frames[0], "▖▏");
    }
}

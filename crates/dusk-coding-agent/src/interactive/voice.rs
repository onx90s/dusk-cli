//! Process-local microphone control and draft insertion.

mod audio;
mod speech;

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pi_tui::{TruncatedText, component};

use super::mode::InteractiveMode;
use crate::theme::{ThemeColor, theme};

#[derive(Default)]
pub(super) struct Voice {
    generation: u64,
    capture: Option<Capture>,
    revert: Option<Rc<dyn Fn()>>,
}

struct Capture(Arc<AtomicBool>);

impl Drop for Capture {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) enum Event {
    Status(String),
    Text(String),
    Error(String),
}

impl InteractiveMode {
    pub(super) fn voice_enabled(&self) -> bool {
        self.voice.borrow().capture.is_some()
    }

    pub(super) fn set_voice(&self, enabled: bool, revert: Rc<dyn Fn()>) {
        if self.voice_enabled() == enabled {
            return;
        }
        if !enabled {
            self.stop_voice();
            return;
        }
        let assets = self.agent_dir.join("voice");
        let models = match speech::Models::from_directory(&assets) {
            Ok(models) => models,
            Err(error) => {
                revert();
                self.show_error(&format!("Voice: {error:#}"));
                return;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let generation = self.voice.borrow().generation;
        let bridge = self.bridge.clone();
        let stopped = stop.clone();
        // The audio thread never touches TUI or session state.
        let worker = std::thread::Builder::new().name("dusk-voice".into()).spawn(move || {
            let send = |event| bridge.call(move |mode| mode.voice_event(generation, event));
            if let Err(error) = speech::listen(models, &stopped, &send)
                && !stopped.load(Ordering::Acquire)
            {
                send(Event::Error(format!("{error:#}")));
            }
        });
        match worker {
            Ok(_) => {
                let mut voice = self.voice.borrow_mut();
                voice.capture = Some(Capture(stop));
                voice.revert = Some(revert);
                drop(voice);
                self.voice_status("Mic: starting…");
            }
            Err(error) => {
                revert();
                self.show_error(&format!("Voice: {error}"));
            }
        }
    }

    pub(super) fn stop_voice(&self) {
        let mut voice = self.voice.borrow_mut();
        voice.generation = voice.generation.wrapping_add(1);
        let capture = voice.capture.take();
        let revert = voice.revert.take();
        drop(voice);
        if capture.is_some() {
            drop(capture);
            if let Some(revert) = revert {
                revert();
            }
            self.voice_status("");
        }
    }

    fn voice_event(&self, generation: u64, event: Event) {
        if self.voice.borrow().generation != generation || !self.voice_enabled() {
            return;
        }
        match event {
            Event::Status(status) => self.voice_status(&status),
            Event::Text(text) => {
                if self.selector.is_active() || self.dialog_open() || self.tui().has_overlay() {
                    self.show_status("Voice draft skipped because another input was focused");
                    return;
                }
                self.editor.insert_text_at_cursor(&text);
                self.request_render();
            }
            Event::Error(error) => {
                self.stop_voice();
                self.show_error(&format!("Voice: {error}"));
            }
        }
    }

    fn voice_status(&self, status: &str) {
        let mut row = self.ui.voice.borrow_mut();
        row.clear();
        if !status.is_empty() {
            let clean: String = status.chars().filter(|ch| !ch.is_control()).take(160).collect();
            row.add_child(component(TruncatedText::new(&theme().fg(ThemeColor::Dim, &clean), 0, 0)));
        }
        drop(row);
        self.request_render();
    }
}

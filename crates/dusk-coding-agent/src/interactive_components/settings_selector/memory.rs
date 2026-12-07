use std::cell::RefCell;
use std::rc::Rc;

use pi_tui::components::SettingsList;
use pi_tui::components::settings_list::{SettingItem, SettingsListOptions, SubmenuFactory};

use super::SharedCallbacks;
use super::config::SettingsConfig;
use super::items::item;
use crate::theme::get_settings_list_theme;

pub(super) fn summary(enabled: bool) -> String {
    if enabled { "enabled".into() } else { "disabled".into() }
}

fn confirm_reset_factory(callbacks: SharedCallbacks) -> SubmenuFactory {
    Rc::new(move |_, done| {
        let items = vec![
            item("memory-reset-cancel", "Cancel", "Keep all existing AI memory", "back".into(), &["back"]),
            item(
                "memory-reset-confirm",
                "Confirm reset",
                "Permanently delete all AI memory from all workspaces and agents",
                "wipe all".into(),
                &["wipe all"],
            ),
        ];
        let select_done = done.clone();
        let cancel_done = done;
        let callbacks = callbacks.clone();
        Rc::new(RefCell::new(SettingsList::new(
            items,
            10,
            get_settings_list_theme(),
            move |id, _| match id {
                "memory-reset-confirm" => {
                    (callbacks.borrow_mut().on_native_memory_reset)();
                    select_done.done(Some("cleared"));
                }
                _ => select_done.done(None),
            },
            move || cancel_done.done(None),
            SettingsListOptions { enable_search: false },
        )))
    })
}

pub(super) fn factory(config: &SettingsConfig, callbacks: SharedCallbacks) -> SubmenuFactory {
    let enabled = Rc::new(RefCell::new(config.native_memory));
    Rc::new(move |_, done| {
        let items = vec![
            item(
                "memory-enabled",
                "Enable",
                "Recall recent workspace and global memory and record activity locally",
                summary(*enabled.borrow()),
                &["enabled", "disabled"],
            ),
            SettingItem {
                id: "memory-reset".into(),
                label: "Reset".into(),
                description: Some(
                    "Remove all AI memory across all workspaces and agents (native memory and subagent memory)".into(),
                ),
                current_value: "all agents".into(),
                values: None,
                submenu: Some(confirm_reset_factory(callbacks.clone())),
            },
        ];
        let (changed, cancelled) = (enabled.clone(), enabled.clone());
        let callbacks = callbacks.clone();
        Rc::new(RefCell::new(SettingsList::new(
            items,
            10,
            get_settings_list_theme(),
            move |id, value| {
                if id == "memory-enabled" {
                    let active = value == "enabled";
                    *changed.borrow_mut() = active;
                    (callbacks.borrow_mut().on_native_memory_change)(active);
                }
            },
            move || done.done(Some(&summary(*cancelled.borrow()))),
            SettingsListOptions { enable_search: false },
        )))
    })
}

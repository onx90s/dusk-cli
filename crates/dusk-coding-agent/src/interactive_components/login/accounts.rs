use pi_ai::auth::AuthType;
use pi_tui::list_overflow::{ListOverflowState, ListRow};
use pi_tui::utils::truncate_to_width;
use pi_tui::{
    Component, MouseResponse, TuiMouseButton, TuiMouseEvent, TuiMouseEventResult, TuiMouseEventType, get_keybindings,
    get_select_page_index,
};

use crate::agent_session::login_accounts::LoginAccount;
use crate::interactive_components::common::{bold, fg};
use crate::theme::ThemeColor;

const MAX_VISIBLE: usize = 8;
const LIST_START: usize = 2;

pub(crate) struct LoginAccountSelector {
    title: String,
    add_label: &'static str,
    accounts: Vec<LoginAccount>,
    can_switch: bool,
    selected: usize,
    moving: bool,
    confirming_delete: Option<usize>,
    overflow: ListOverflowState,
    rendered_rows: Vec<usize>,
    on_action: Box<dyn FnMut(LoginAccountAction)>,
}

pub(crate) enum LoginAccountAction {
    Move(String, isize),
    Delete(String),
    UseMethod,
    Add,
    Back,
}

impl LoginAccountSelector {
    pub fn new(
        provider: &str,
        method: AuthType,
        accounts: Vec<LoginAccount>,
        can_switch: bool,
        on_action: impl FnMut(LoginAccountAction) + 'static,
    ) -> Self {
        let (method, add_label) = match method {
            AuthType::ApiKey => ("API keys", "+ Add API key"),
            AuthType::OAuth => ("Accounts", "+ Add account"),
        };
        Self {
            title: format!("{provider} · {method}"),
            add_label,
            accounts,
            can_switch,
            selected: 0,
            moving: false,
            confirming_delete: None,
            overflow: ListOverflowState::default(),
            rendered_rows: Vec::new(),
            on_action: Box::new(on_action),
        }
    }

    fn move_account(&mut self, delta: isize) {
        let Some(index) = self.selected.checked_add_signed(delta) else { return };
        if self.selected >= self.accounts.len() || index >= self.accounts.len() {
            return;
        }
        let id = self.accounts[self.selected].id.clone();
        self.accounts.swap(self.selected, index);
        self.selected = index;
        (self.on_action)(LoginAccountAction::Move(id, delta));
    }

    fn add_index(&self) -> usize {
        self.accounts.len() + usize::from(self.can_switch)
    }

    fn confirm_delete(&mut self, index: usize) {
        self.confirming_delete = None;
        if index >= self.accounts.len() {
            return;
        }
        let removed = self.accounts.remove(index);
        if self.accounts.is_empty() {
            self.can_switch = false;
        }
        self.moving = false;
        self.selected = self.selected.min(self.add_index());
        (self.on_action)(LoginAccountAction::Delete(removed.id));
    }

    fn activate(&mut self) {
        if self.selected == self.add_index() {
            (self.on_action)(LoginAccountAction::Add);
        } else if self.selected == self.accounts.len() {
            (self.on_action)(LoginAccountAction::UseMethod);
        } else if self.accounts.len() > 1 {
            self.moving = !self.moving;
        }
    }
}

impl Component for LoginAccountSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        let title = fg(ThemeColor::Accent, &bold(&self.title));
        let mut lines = vec![truncate_to_width(&title, width), String::new()];
        let mut rows = Vec::with_capacity(self.add_index() + 1);
        for (index, account) in self.accounts.iter().enumerate() {
            let selected = index == self.selected;
            let cursor = if selected && self.moving {
                "↕"
            } else if selected {
                "›"
            } else {
                " "
            };
            let up = if index > 0 { "↑" } else { " " };
            let down = if index + 1 < self.accounts.len() { "↓" } else { " " };
            let prefix =
                format!("{} {} ", fg(ThemeColor::Accent, cursor), fg(ThemeColor::Muted, &format!("{up} {down}")));
            let color = if self.confirming_delete == Some(index) {
                ThemeColor::Error
            } else if selected {
                ThemeColor::Accent
            } else {
                ThemeColor::Text
            };
            let mut label = fg(color, &account.label);
            if index == 0 && !self.can_switch {
                label.push_str(&fg(ThemeColor::Muted, " · First"));
            }
            if account.cooling_down {
                label.push_str(&fg(ThemeColor::Warning, " · Quota reached"));
            }
            rows.push(ListRow::new(prefix, label));
        }
        if self.can_switch {
            rows.push(ListRow::new(
                if self.selected == self.accounts.len() { "›     " } else { "      " },
                fg(ThemeColor::Text, "Use this sign-in method"),
            ));
        }
        rows.push(ListRow::new(
            if self.selected == self.add_index() { "›     " } else { "      " },
            fg(ThemeColor::Accent, self.add_label),
        ));
        let rendered = self.overflow.render(&rows, self.selected, MAX_VISIBLE, width);
        self.rendered_rows = rendered.row_indices;
        lines.extend(rendered.lines);
        lines.push(String::new());
        if let Some(account) = self.confirming_delete.and_then(|index| self.accounts.get(index)) {
            let prompt = format!("Remove {}? Enter confirm · Esc cancel", account.label);
            lines.push(truncate_to_width(&fg(ThemeColor::Error, &prompt), width));
            return lines;
        }
        let hint = if self.moving {
            "↑↓ move · Enter done"
        } else if self.selected < self.accounts.len() {
            if self.accounts.len() < 2 {
                "↑↓ select · Del remove · Esc back"
            } else {
                "↑↓ select · Enter pick up · Del remove · Esc back"
            }
        } else {
            "Enter select · Esc back"
        };
        lines.push(truncate_to_width(&fg(ThemeColor::Muted, hint), width));
        lines
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if let Some(index) = self.confirming_delete {
            if kb.matches(data, "tui.select.confirm") || matches!(data, "y" | "Y") {
                self.confirm_delete(index);
            } else if kb.matches(data, "tui.select.cancel") || matches!(data, "n" | "N") {
                self.confirming_delete = None;
            }
            return;
        }
        if kb.matches(data, "tui.editor.deleteCharForward") && self.selected < self.accounts.len() {
            self.moving = false;
            self.confirming_delete = Some(self.selected);
            return;
        }
        if kb.matches(data, "tui.select.confirm") {
            self.activate();
        } else if kb.matches(data, "tui.select.cancel") {
            if self.moving {
                self.moving = false;
            } else {
                (self.on_action)(LoginAccountAction::Back);
            }
        } else if kb.matches(data, "tui.select.up") || kb.matches(data, "tui.select.down") {
            let delta = if kb.matches(data, "tui.select.up") { -1 } else { 1 };
            if self.moving {
                self.move_account(delta);
            } else {
                self.selected = self.selected.saturating_add_signed(delta).min(self.add_index());
            }
        } else if !self.moving
            && let Some(index) = get_select_page_index(&kb, data, self.selected, self.add_index() + 1, MAX_VISIBLE)
        {
            self.selected = index;
        }
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<MouseResponse> {
        if self.confirming_delete.is_some() {
            return Some(MouseResponse::Handled(TuiMouseEventResult::handled()));
        }
        if event.kind == TuiMouseEventType::Wheel
            && let Some(delta) = event.wheel_delta
        {
            self.moving = false;
            self.selected = self.selected.saturating_add_signed(delta.signum() as isize).min(self.add_index());
            return Some(MouseResponse::Handled(TuiMouseEventResult::handled()));
        }
        if event.button != TuiMouseButton::Left
            || !matches!(event.kind, TuiMouseEventType::Press | TuiMouseEventType::Click)
        {
            return None;
        }
        let row = usize::try_from(event.y).ok()?.checked_sub(LIST_START)?;
        let index = *self.rendered_rows.get(row)?;
        if event.kind == TuiMouseEventType::Press {
            return Some(MouseResponse::Handled(TuiMouseEventResult { focus: true, ..TuiMouseEventResult::handled() }));
        }
        self.selected = index;
        if index < self.accounts.len() && matches!(event.x, 2 | 4) {
            self.move_account(if event.x == 2 { -1 } else { 1 });
        } else {
            self.activate();
        }
        Some(MouseResponse::Handled(TuiMouseEventResult::handled()))
    }

    fn handles_input(&self) -> bool {
        true
    }

    fn captures_viewport_input(&self) -> bool {
        true
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn invalidate(&mut self) {}
}

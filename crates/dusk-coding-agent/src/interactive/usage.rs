//! Transient subscription usage panel for the interactive command.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{cell::RefCell, rc::Rc};

use futures::{StreamExt, stream};
use pi_agent::AgentEvent;
use pi_ai::auth::AuthType;
use pi_ai::providers::antigravity_acp;
use pi_ai::usage::{ProviderUsage, USAGE_PROVIDERS, UsageErrorKind};
use pi_tui::utils::truncate_to_width;
use pi_tui::{
    Component, MouseResponse, TuiMouseButton, TuiMouseEvent, TuiMouseEventResult, TuiMouseEventType, component,
    get_keybindings,
};
use tokio_util::sync::CancellationToken;

use super::mode::InteractiveMode;
use super::selector::{SelectorDone, SelectorSpec};
use crate::agent_session::login_accounts::number_duplicate_labels;
use crate::agent_session::{AgentSession, AgentSessionEvent};
use crate::onx_defaults::{self, CHATGPT_PROVIDER};
use crate::theme::{ThemeColor, theme};
use crate::usage_cli::{Tone, format_credit_balance, provider_name, report_text_with_accounts};

const VISIBLE_ACCOUNTS: usize = 5;
/// How often the open panel redraws, so reset countdowns and ages move.
const TICK: Duration = Duration::from_secs(1);
/// How often the open panel asks again; the service cache (60s, 300s for Antigravity) decides
/// whether that reaches the network.
const POLL: Duration = Duration::from_secs(30);
/// The shortest time between refreshes forced by the model's own responses.
const AFTER_RESPONSE: Duration = Duration::from_secs(20);
/// Each Antigravity fetch starts a server process, so responses never force one.
const ANTIGRAVITY: &str = "google-antigravity";

#[derive(Clone)]
struct Account {
    id: String,
    label: String,
    method: AuthType,
}

struct Entry {
    provider: String,
    account: Option<Account>,
    /// The latest report: cached at first, replaced as fetches finish. `None` until one exists.
    usage: Option<ProviderUsage>,
    /// A fetch for this account is running.
    updating: bool,
}

impl Entry {
    fn login(&self) -> &str {
        self.account.as_ref().map_or(self.provider.as_str(), |account| account.id.as_str())
    }

    fn reconnectable_account(&self) -> Option<&Account> {
        match self.usage.as_ref()?.error_kind {
            Some(UsageErrorKind::Login | UsageErrorKind::Rejected) => self.account.as_ref(),
            _ => None,
        }
    }
}

/// Seconds since a report was fetched, for the panel's freshness line.
fn age_text(usage: &ProviderUsage) -> String {
    let seconds = ((pi_ai::now_ms() - usage.fetched_at) / 1000).max(0);
    match seconds {
        0..=4 => "just now".into(),
        5..=59 => format!("{seconds}s ago"),
        _ => format!("{}m ago", seconds / 60),
    }
}

type Reconnect = Box<dyn Fn(String, Account)>;
type CreditsEnabled = Box<dyn Fn() -> bool>;
type ToggleCredits = Box<dyn Fn()>;

struct UsageView {
    entries: Rc<RefCell<Option<Vec<Entry>>>>,
    cancel: CancellationToken,
    done: SelectorDone,
    reconnect: Reconnect,
    credits_enabled: CreditsEnabled,
    toggle_credits: ToggleCredits,
    selected: usize,
    range: std::ops::Range<usize>,
    reconnect_row: Option<usize>,
    credits_row: Option<usize>,
}

impl Drop for UsageView {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl UsageView {
    fn finish(mut lines: Vec<String>, listed: usize, enter_hint: Option<&str>, width: usize) -> Vec<String> {
        let t = theme();
        lines.push(String::new());
        let mut hints = Vec::new();
        if listed > 1 {
            hints.push("↑↓ Select");
        }
        if let Some(action) = enter_hint {
            hints.push(action);
        }
        hints.push("Esc Close");
        lines.push(t.fg(ThemeColor::Dim, &hints.join(" · ")));
        lines.into_iter().map(|line| truncate_to_width(&line, width)).collect()
    }

    fn reconnect_selected(&self) -> bool {
        let loaded = self.entries.borrow();
        let Some(entry) = loaded.as_ref().and_then(|entries| entries.get(self.selected)) else { return false };
        if let Some(account) = entry.reconnectable_account() {
            (self.reconnect)(entry.provider.clone(), account.clone());
            return true;
        }
        false
    }

    fn selected_is_antigravity(&self) -> bool {
        self.entries
            .borrow()
            .as_ref()
            .and_then(|entries| entries.get(self.selected))
            .is_some_and(|entry| entry.provider == ANTIGRAVITY)
    }

    fn activate_selected(&self) {
        if self.reconnect_selected() {
            return;
        }
        if self.selected_is_antigravity() {
            (self.toggle_credits)();
        }
    }

    fn move_selection(&mut self, step: isize) {
        let count = self.entries.borrow().as_ref().map_or(0, Vec::len);
        self.selected = self.selected.saturating_add_signed(step).min(count.saturating_sub(1));
    }

    fn push_antigravity_credits(
        enabled: bool,
        report_has_credits: bool,
        lines: &mut Vec<String>,
        credits_row: &mut Option<usize>,
    ) {
        let t = theme();
        let balance = if report_has_credits {
            String::new()
        } else {
            antigravity_acp::ai_credits_balance()
                .map(|amount| format!(" · {} available", format_credit_balance(&amount.to_string())))
                .unwrap_or_default()
        };
        let status = if enabled {
            t.fg(ThemeColor::Success, &format!("Enabled (GOOGLE_ONE_AI){balance}"))
        } else {
            t.fg(ThemeColor::Muted, &format!("Disabled{balance}"))
        };
        lines.push(format!("  {} {}", t.fg(ThemeColor::Dim, "AI credits:"), status));
        *credits_row = Some(lines.len());
        let action = if enabled {
            "  ▸ Disable AI credits · Enter / click"
        } else {
            "  ▸ Enable AI credits · Enter / click"
        };
        lines.push(t.fg(ThemeColor::Accent, action));
    }
}

impl Component for UsageView {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        self.reconnect_row = None;
        self.credits_row = None;
        let mut enter_hint = None;
        let mut lines = vec![t.bold("Subscription usage"), String::new()];
        let entries = self.entries.borrow();
        match entries.as_ref() {
            None => lines.push(t.fg(ThemeColor::Dim, "Loading…")),
            Some(entries) if entries.is_empty() => {
                lines.push("No subscription usage available. Use /login to connect.".into())
            }
            Some(entries) => {
                let entry = &entries[self.selected];
                if entries.len() > 1 {
                    let start = self.selected.saturating_sub(VISIBLE_ACCOUNTS - 1);
                    self.range = start..(start + VISIBLE_ACCOUNTS).min(entries.len());
                    for index in self.range.clone() {
                        let item = &entries[index];
                        let label = item.account.as_ref().map(|a| format!(" · {}", a.label)).unwrap_or_default();
                        let state = match &item.usage {
                            None => " · Loading…",
                            Some(usage) if usage.error.is_some() => " · Error",
                            Some(_) => "",
                        };
                        let line = format!(
                            "{} {}{label}{state}",
                            if index == self.selected { "›" } else { " " },
                            provider_name(&item.provider),
                        );
                        lines.push(
                            t.fg(if index == self.selected { ThemeColor::Accent } else { ThemeColor::Text }, &line),
                        );
                    }
                    if self.range.len() != entries.len() {
                        lines.push(t.fg(ThemeColor::Dim, &format!("{}/{}", self.selected + 1, entries.len())));
                    }
                }
                let Some(usage) = entry.usage.as_ref() else {
                    lines.push(t.bold(&format!("  {}", provider_name(&entry.provider))));
                    lines.push(t.fg(ThemeColor::Dim, "  Loading…"));
                    if entry.provider == ANTIGRAVITY {
                        Self::push_antigravity_credits(
                            (self.credits_enabled)(),
                            false,
                            &mut lines,
                            &mut self.credits_row,
                        );
                        enter_hint = Some("Enter Toggle credits");
                    }
                    return Self::finish(lines, self.range.len(), enter_hint, width);
                };
                let report = report_text_with_accounts(
                    [(usage, entry.account.as_ref().map(|a| a.label.as_str()))],
                    pi_ai::now_ms() / 1000,
                    &|tone, text| match tone {
                        Tone::Title => t.bold(text),
                        Tone::Label => t.fg(ThemeColor::Dim, text),
                        Tone::Ok => t.fg(ThemeColor::Success, text),
                        Tone::Warn => t.fg(ThemeColor::Warning, text),
                        Tone::High | Tone::Error => t.fg(ThemeColor::Error, text),
                    },
                );
                lines.extend(report.lines().skip(2).map(str::to_owned));
                let freshness =
                    if entry.updating { "Updating…".to_string() } else { format!("Updated {}", age_text(usage)) };
                lines.push(t.fg(ThemeColor::Dim, &format!("  {freshness}")));
                if entry.provider == ANTIGRAVITY {
                    let report_has_credits = usage
                        .credits
                        .as_ref()
                        .is_some_and(|c| c.unlimited || c.balance.as_deref().is_some_and(|b| !b.trim().is_empty()));
                    Self::push_antigravity_credits(
                        (self.credits_enabled)(),
                        report_has_credits,
                        &mut lines,
                        &mut self.credits_row,
                    );
                    enter_hint = Some("Enter Toggle credits");
                }
                if entry.reconnectable_account().is_some() {
                    self.reconnect_row = Some(lines.len());
                    lines.push(t.fg(ThemeColor::Accent, "  Reconnect account · Enter / click"));
                    enter_hint = Some("Enter Reconnect");
                }
            }
        }
        drop(entries);
        Self::finish(lines, self.range.len(), enter_hint, width)
    }

    fn handle_input(&mut self, input: &str) {
        let keys = get_keybindings();
        if keys.matches(input, "tui.select.cancel") {
            (self.done)();
        } else if keys.matches(input, "tui.select.up") {
            self.move_selection(-1);
        } else if keys.matches(input, "tui.select.down") {
            self.move_selection(1);
        } else if keys.matches(input, "tui.select.confirm") {
            self.activate_selected();
        }
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<MouseResponse> {
        if event.kind == TuiMouseEventType::Wheel
            && let Some(delta) = event.wheel_delta
        {
            self.move_selection(delta.signum() as isize);
        } else if event.kind == TuiMouseEventType::Click && event.button == TuiMouseButton::Left {
            let row = usize::try_from(event.y).ok()?;
            if let Some(index) = row.checked_sub(2).and_then(|row| self.range.clone().nth(row)) {
                self.selected = index;
                self.reconnect_selected();
            } else if self.reconnect_row == Some(row) {
                self.reconnect_selected();
            } else if self.credits_row == Some(row) {
                (self.toggle_credits)();
            } else {
                return None;
            }
        } else {
            return None;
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

impl InteractiveMode {
    pub(super) fn handle_usage_command(&self, provider: Option<String>) {
        let entries = Rc::new(RefCell::new(None));
        let cancel = CancellationToken::new();
        let (view_entries, view_cancel) = (entries.clone(), cancel.clone());
        let (weak, filter) = (self.weak.clone(), provider.clone());
        let credits_session = self.session();
        let toggle_weak = self.weak.clone();
        self.selector.show(Box::new(move |done| {
            let close = done.clone();
            let reconnect = Box::new(move |provider, account: Account| {
                let Some(mode) = weak.upgrade() else { return };
                close();
                let (weak, filter) = (weak.clone(), filter.clone());
                let reopen = Rc::new(move || {
                    if let Some(mode) = weak.upgrade() {
                        mode.handle_usage_command(filter.clone());
                    }
                });
                mode.reconnect_usage_account(provider, account.id, account.method, reopen);
            });
            let read_session = credits_session.clone();
            let credits_enabled: CreditsEnabled = Box::new(move || read_session.settings().antigravity_credits());
            let write_session = credits_session.clone();
            let toggle_credits: ToggleCredits = Box::new(move || {
                let next = !write_session.settings().antigravity_credits();
                write_session.settings().set_antigravity_credits(next);
                if let Some(mode) = toggle_weak.upgrade() {
                    mode.request_render();
                }
            });
            SelectorSpec::new(component(UsageView {
                entries: view_entries,
                cancel: view_cancel,
                done,
                reconnect,
                credits_enabled,
                toggle_credits,
                selected: 0,
                range: 0..0,
                reconnect_row: None,
                credits_row: None,
            }))
        }));
        let session = self.session();
        self.spawn(move |mode| async move {
            let runtime = session.model_runtime().clone();
            let accounts = async {
                let service = runtime.usage();
                let providers = match provider.as_deref() {
                    Some("openai") if onx_defaults::ENABLED => vec![CHATGPT_PROVIDER.to_string()],
                    Some(provider) => vec![provider.to_string()],
                    None => {
                        let mut providers = service.logged_in().await;
                        for &provider in USAGE_PROVIDERS {
                            if !runtime.usage_logins(provider).is_empty()
                                && !providers.iter().any(|known| known == provider)
                            {
                                providers.push(provider.to_string());
                            }
                        }
                        providers
                    }
                };
                let mut rows = Vec::new();
                for provider in providers {
                    let logins = runtime.usage_logins(&provider);
                    if logins.is_empty() {
                        rows.push((provider, None));
                        continue;
                    }
                    let mut found = Vec::new();
                    for login in logins {
                        let id = login.provider_id;
                        let label = runtime
                            .login_account_label(&id, login.auth_type)
                            .await
                            .unwrap_or_else(|_| "Saved account".into());
                        found.push(Account { id, label, method: login.auth_type });
                    }
                    let labels = number_duplicate_labels(
                        found.iter_mut().map(|account| (account.id.as_str(), std::mem::take(&mut account.label))),
                    );
                    rows.extend(found.into_iter().zip(labels).map(|(mut account, label)| {
                        account.label = label;
                        (provider.clone(), Some(account))
                    }));
                }
                rows
            };
            let Some(accounts) = cancel.run_until_cancelled(accounts).await else { return };
            // Show every account at once with its last known report, then fill in fresh ones.
            let rows: Vec<Entry> = accounts
                .into_iter()
                .map(|(provider, account)| {
                    let mut entry = Entry { provider, account, usage: None, updating: true };
                    entry.usage = runtime.usage().peek(entry.login());
                    entry
                })
                .collect();
            *entries.borrow_mut() = Some(rows);
            mode.request_render();
            let responded = Arc::new(AtomicBool::new(false));
            let flag = responded.clone();
            let listener = session.subscribe(move |event| {
                if matches!(
                    event,
                    AgentSessionEvent::AgentEnd { .. } | AgentSessionEvent::Agent(AgentEvent::TurnEnd { .. })
                ) {
                    flag.store(true, Ordering::Relaxed);
                }
            });
            cancel.run_until_cancelled(refresh_usage(&mode, &session, &entries, &responded)).await;
            session.unsubscribe(listener);
        });
    }
}

/// Fill in the panel while it is open: every account now, again whenever its cache expires, and the
/// accounts of the model in use soon after each of its responses, so the meters move with use.
async fn refresh_usage(
    mode: &InteractiveMode,
    session: &Arc<AgentSession>,
    entries: &Rc<RefCell<Option<Vec<Entry>>>>,
    responded: &AtomicBool,
) {
    let service = session.model_runtime().usage();
    let logins: Vec<(String, String)> =
        entries.borrow().iter().flatten().map(|entry| (entry.provider.clone(), entry.login().to_string())).collect();
    let fetch = |targets: Vec<usize>, refresh: bool| {
        for &index in &targets {
            if let Some(entry) = entries.borrow_mut().as_mut().and_then(|rows| rows.get_mut(index)) {
                entry.updating = true;
            }
        }
        mode.request_render();
        let logins = &logins;
        stream::iter(targets)
            .map(move |index| async move {
                let (provider, login) = &logins[index];
                (index, service.get_for_login(provider, login, refresh).await)
            })
            .buffer_unordered(6)
            .for_each(move |(index, usage)| async move {
                if let Some(entry) = entries.borrow_mut().as_mut().and_then(|rows| rows.get_mut(index)) {
                    entry.usage = Some(usage);
                    entry.updating = false;
                }
                mode.request_render();
            })
    };
    let all: Vec<usize> = (0..logins.len()).collect();
    fetch(all.clone(), !onx_defaults::ENABLED).await;
    let mut polled = Instant::now();
    let mut forced = Instant::now();
    loop {
        tokio::time::sleep(TICK).await;
        mode.request_render();
        if responded.swap(false, Ordering::Relaxed) && forced.elapsed() >= AFTER_RESPONSE {
            let provider = session.model().map(|model| model.provider);
            let current: Vec<usize> = all
                .iter()
                .copied()
                .filter(|&index| Some(&logins[index].0) == provider.as_ref() && logins[index].0 != ANTIGRAVITY)
                .collect();
            if !current.is_empty() {
                forced = Instant::now();
                fetch(current, true).await;
            }
        }
        if polled.elapsed() >= POLL {
            polled = Instant::now();
            fetch(all.clone(), false).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use pi_ai::usage::UsageWindow;

    use super::*;
    use crate::agent_session::bash::strip_ansi;

    fn antigravity_entry() -> Entry {
        Entry {
            provider: ANTIGRAVITY.into(),
            account: None,
            usage: Some(ProviderUsage {
                provider: ANTIGRAVITY.into(),
                plan: None,
                windows: vec![UsageWindow::new("Gemini 3", 10.0, None, Some(300))],
                error: None,
                fetched_at: pi_ai::now_ms(),
                credits: None,
                error_kind: None,
                retry_after_ms: None,
            }),
            updating: false,
        }
    }

    #[test]
    fn antigravity_usage_toggles_ai_credits_on_enter_and_click() {
        let enabled = Rc::new(Cell::new(false));
        let (read_flag, write_flag) = (enabled.clone(), enabled.clone());
        let mut view = UsageView {
            entries: Rc::new(RefCell::new(Some(vec![antigravity_entry()]))),
            cancel: CancellationToken::new(),
            done: Rc::new(|| {}),
            reconnect: Box::new(|_, _| {}),
            credits_enabled: Box::new(move || read_flag.get()),
            toggle_credits: Box::new(move || write_flag.set(!write_flag.get())),
            selected: 0,
            range: 0..0,
            reconnect_row: None,
            credits_row: None,
        };

        let before = strip_ansi(&view.render(90).join("\n"));
        assert!(before.contains("AI credits: Disabled"), "{before}");
        assert!(before.contains("Enable AI credits"), "{before}");
        assert!(before.contains("Enter Toggle credits"), "{before}");
        let credits_row = view.credits_row.expect("credits row recorded");

        // Pressing Enter enables credits.
        view.handle_input("\r");
        assert!(enabled.get());
        let after_enter = strip_ansi(&view.render(90).join("\n"));
        assert!(after_enter.contains("Enabled (GOOGLE_ONE_AI)"), "{after_enter}");
        assert!(after_enter.contains("Disable AI credits"), "{after_enter}");

        // Clicking the credits row disables them again.
        let click = TuiMouseEvent {
            kind: TuiMouseEventType::Click,
            button: TuiMouseButton::Left,
            x: 4,
            y: credits_row as i32,
            screen_x: 4,
            screen_y: credits_row as i32,
            width: 90,
            height: 20,
            shift: false,
            alt: false,
            ctrl: false,
            wheel_delta: None,
            click_count: Some(1),
        };
        assert!(view.handle_mouse(&click).is_some());
        assert!(!enabled.get());
    }
}

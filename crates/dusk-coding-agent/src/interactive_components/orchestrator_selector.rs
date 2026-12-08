//! [`OrchestratorSelector`]: interactive configuration dialog opened when selecting
//! `dusk/orchestrator` in `/model`. Lets the user choose a physical model (from any configured
//! subscription provider) and its own thinking level for each of the 3 named roles:
//! 1. Planejador / Revisor
//! 2. Executor Principal
//! 3. Executor Rápido

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use pi_ai::models::clamp_thinking_level;
use pi_ai::{Model, ThinkingLevel};
use pi_tui::components::Input;
use pi_tui::keys::matches_key;
use pi_tui::list_overflow::ListRow;
use pi_tui::{Component, ComponentRef, get_keybindings};

use super::common::{bold, clamp_lines, fg, frame, fuzzy_filter_by, list_rows, locale_compare, spacer, text};
use super::key_display_text;
use crate::agent_session::orchestrator::{
    OrchestratorRole, effective_settings, eligible_physical_models, selectable_thinking_levels,
};
use crate::settings::schema::{OrchestratorSettings, OrchestratorSlotSettings};
use crate::theme::ThemeColor;

const MAX_MODEL_ROWS: usize = 10;

/// Called when the user activates the orchestrator (`persist_default` is true when saved as default).
pub type OrchestratorConfirmCallback = Box<dyn FnMut(OrchestratorSettings, bool)>;

#[derive(Clone, Debug)]
enum Stage {
    Overview { selected: usize },
    PickModel { role: OrchestratorRole, selected: usize, filtered: Vec<Model> },
    PickThinking { role: OrchestratorRole, model: Box<Model>, levels: Vec<ThinkingLevel>, selected: usize },
}

fn thinking_description(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "Sem pensamento (off)",
        ThinkingLevel::Minimal => "Raciocínio mínimo (~1k tokens)",
        ThinkingLevel::Low => "Raciocínio leve (~2k tokens)",
        ThinkingLevel::Medium => "Raciocínio moderado (~8k tokens)",
        ThinkingLevel::High => "Raciocínio profundo (~16k tokens)",
        ThinkingLevel::Xhigh => "Raciocínio extra-alto (~32k tokens)",
        ThinkingLevel::Max => "Raciocínio máximo",
    }
}

/// Interactive configurator for `dusk/orchestrator`.
pub struct OrchestratorSelector {
    models: Vec<Model>,
    settings: OrchestratorSettings,
    stage: Stage,
    search_input: Rc<RefCell<Input>>,
    submitted: Rc<Cell<bool>>,
    persist_on_confirm: bool,
    on_confirm: OrchestratorConfirmCallback,
    on_cancel: Box<dyn FnMut()>,
    focused: bool,
}

impl OrchestratorSelector {
    pub fn new(
        available_models: Vec<Model>,
        saved_settings: &OrchestratorSettings,
        fallback_model: Option<&Model>,
        persist_on_confirm: bool,
        on_confirm: impl FnMut(OrchestratorSettings, bool) + 'static,
        on_cancel: impl FnMut() + 'static,
    ) -> Self {
        let mut models = eligible_physical_models(&available_models);
        models.sort_by(|a, b| locale_compare(&a.provider, &b.provider).then_with(|| locale_compare(&a.id, &b.id)));
        let settings = effective_settings(saved_settings, &models, fallback_model);

        let submitted = Rc::new(Cell::new(false));
        let mut input = Input::default();
        let flag = submitted.clone();
        input.set_on_submit(move |_| flag.set(true));
        let search_input = Rc::new(RefCell::new(input));

        Self {
            models,
            settings,
            stage: Stage::Overview { selected: 0 },
            search_input,
            submitted,
            persist_on_confirm,
            on_confirm: Box::new(on_confirm),
            on_cancel: Box::new(on_cancel),
            focused: true,
        }
    }

    fn slot(&self, role: OrchestratorRole) -> Option<&OrchestratorSlotSettings> {
        match role {
            OrchestratorRole::Planner => self.settings.planner.as_ref(),
            OrchestratorRole::Builder => self.settings.builder.as_ref(),
            OrchestratorRole::FastWorker => self.settings.fast_worker.as_ref(),
        }
    }

    fn slot_mut(&mut self, role: OrchestratorRole) -> &mut Option<OrchestratorSlotSettings> {
        match role {
            OrchestratorRole::Planner => &mut self.settings.planner,
            OrchestratorRole::Builder => &mut self.settings.builder,
            OrchestratorRole::FastWorker => &mut self.settings.fast_worker,
        }
    }

    fn model_for_role(&self, role: OrchestratorRole) -> Option<&Model> {
        let slot = self.slot(role)?;
        let (provider, id) = (slot.provider.as_deref()?, slot.model.as_deref()?);
        self.models.iter().find(|m| m.provider == provider && m.id == id)
    }

    fn thinking_for_role(&self, role: OrchestratorRole) -> ThinkingLevel {
        let desired = self.slot(role).and_then(|s| s.thinking).unwrap_or_else(|| role.default_thinking());
        self.model_for_role(role).map_or(desired, |model| clamp_thinking_level(model, desired))
    }

    fn cycle_role_thinking(&mut self, role: OrchestratorRole, delta: isize) {
        let Some(model) = self.model_for_role(role).cloned() else { return };
        let levels = selectable_thinking_levels(&model);
        if levels.len() <= 1 {
            return;
        }
        let current = self.thinking_for_role(role);
        let idx = levels.iter().position(|level| *level == current).unwrap_or(0) as isize;
        let next = (idx + delta).rem_euclid(levels.len() as isize) as usize;
        if let Some(slot) = self.slot_mut(role).as_mut() {
            slot.thinking = Some(levels[next]);
        }
    }

    fn enter_pick_model(&mut self, role: OrchestratorRole) {
        self.search_input.borrow_mut().set_value("");
        self.search_input.borrow_mut().focused = self.focused;
        let current = self.model_for_role(role).map(|m| (m.provider.clone(), m.id.clone()));
        let selected = current
            .and_then(|(prov, id)| self.models.iter().position(|m| m.provider == prov && m.id == id))
            .unwrap_or(0);
        self.stage = Stage::PickModel { role, selected, filtered: self.models.clone() };
    }

    fn enter_pick_thinking(&mut self, role: OrchestratorRole, model: Model) {
        let levels = selectable_thinking_levels(&model);
        let desired = self.slot(role).and_then(|s| s.thinking).unwrap_or_else(|| role.default_thinking());
        let clamped = clamp_thinking_level(&model, desired);
        let selected = levels.iter().position(|level| *level == clamped).unwrap_or(0);
        self.stage = Stage::PickThinking { role, model: Box::new(model), levels, selected };
    }

    fn apply_role_selection(&mut self, role: OrchestratorRole, model: Model, thinking: ThinkingLevel) {
        *self.slot_mut(role) = Some(OrchestratorSlotSettings {
            provider: Some(model.provider),
            model: Some(model.id),
            thinking: Some(thinking),
        });
        let row = OrchestratorRole::ALL.iter().position(|r| *r == role).unwrap_or(0);
        self.stage = Stage::Overview { selected: row };
    }

    fn apply_model_filter(&mut self) {
        let query = self.search_input.borrow().get_value().to_string();
        let Stage::PickModel { selected, filtered, .. } = &mut self.stage else { return };
        let previous = filtered.get(*selected).map(|m| (m.provider.clone(), m.id.clone()));
        let next = if query.trim().is_empty() {
            self.models.clone()
        } else {
            fuzzy_filter_by(&self.models, query.trim(), |m| format!("{}/{} {}", m.provider, m.id, m.name))
        };
        *selected = previous
            .and_then(|(prov, id)| next.iter().position(|m| m.provider == prov && m.id == id))
            .unwrap_or(0)
            .min(next.len().saturating_sub(1));
        *filtered = next;
    }

    fn render_overview(&self, selected: usize, width: usize) -> Vec<String> {
        let mut body: Vec<ComponentRef> = Vec::new();
        body.push(text(
            &fg(ThemeColor::Dim, "Escolha modelo e modo pensar de cada papel. Handoffs salvos em .dusk/orchestrator/."),
            1,
            0,
        ));
        body.push(spacer(1));

        let mut rows = Vec::new();
        for (idx, role) in OrchestratorRole::ALL.iter().enumerate() {
            let is_sel = idx == selected;
            let cursor = if is_sel { fg(ThemeColor::Accent, "→ ") } else { "  ".to_string() };
            let title = if is_sel {
                fg(ThemeColor::Accent, &bold(&format!("{}. {}", idx + 1, role.label())))
            } else {
                bold(&format!("{}. {}", idx + 1, role.label()))
            };
            let assignment = match self.slot(*role) {
                Some(slot) if slot.provider.is_some() && slot.model.is_some() => {
                    let prov = slot.provider.as_deref().unwrap_or("?");
                    let id = slot.model.as_deref().unwrap_or("?");
                    let think = self.thinking_for_role(*role).as_str();
                    format!(
                        "{} {}",
                        fg(ThemeColor::Success, &format!("{prov}/{id}")),
                        fg(ThemeColor::Muted, &format!("· think: {think}"))
                    )
                }
                _ => fg(ThemeColor::Warning, "(não configurado)"),
            };
            let desc = fg(ThemeColor::Dim, role.description());
            rows.push(ListRow::new(cursor, format!("{title}  {assignment}\n     {desc}")));
        }

        let activate_sel = selected == OrchestratorRole::ALL.len();
        let activate_cursor = if activate_sel { fg(ThemeColor::Accent, "→ ") } else { "  ".to_string() };
        let activate_label = if activate_sel {
            fg(ThemeColor::Success, &bold("✓ Ativar Orquestrador"))
        } else {
            fg(ThemeColor::Success, "✓ Ativar Orquestrador")
        };
        let activate_hint = fg(ThemeColor::Dim, "Salva esta configuração e ativa dusk/orchestrator");
        rows.push(ListRow::new(activate_cursor, format!("{activate_label}  {activate_hint}")));

        body.push(list_rows(rows, selected, 14));

        let footer = format!(
            "{} editar/ativar · ←/→ trocar think · {} salvar como padrão · {} cancelar",
            key_display_text("tui.select.confirm"),
            key_display_text("app.models.save"),
            key_display_text("tui.select.cancel"),
        );
        let mut container = frame("Orquestrador Multi-Modelo", body, Some(&footer));
        clamp_lines(container.render(width), width)
    }

    fn render_pick_model(
        &mut self,
        role: OrchestratorRole,
        selected: usize,
        filtered: &[Model],
        width: usize,
    ) -> Vec<String> {
        let mut body: Vec<ComponentRef> =
            vec![text(&fg(ThemeColor::Dim, role.description()), 1, 0), spacer(1), self.search_input.clone(), spacer(1)];

        if filtered.is_empty() {
            body.push(text(&fg(ThemeColor::Muted, "Nenhum modelo físico encontrado para esta busca."), 1, 0));
        } else {
            let current = self.model_for_role(role).map(|m| (m.provider.as_str(), m.id.as_str()));
            let rows: Vec<ListRow> = filtered
                .iter()
                .enumerate()
                .map(|(idx, model)| {
                    let is_sel = idx == selected;
                    let is_cur = current == Some((model.provider.as_str(), model.id.as_str()));
                    let cursor = if is_sel { fg(ThemeColor::Accent, "→ ") } else { "  ".to_string() };
                    let marker = if is_cur { fg(ThemeColor::Success, " ✓") } else { String::new() };
                    let badge = fg(ThemeColor::Muted, &format!("[{}]", model.provider));
                    let name = if is_sel { fg(ThemeColor::Accent, &bold(&model.id)) } else { model.id.clone() };
                    let levels = selectable_thinking_levels(model);
                    let think_tag = if levels.len() > 1 { fg(ThemeColor::Dim, " · reasoning") } else { String::new() };
                    ListRow::new(cursor, format!("{name} {badge}{think_tag}{marker}"))
                })
                .collect();
            body.push(list_rows(rows, selected, MAX_MODEL_ROWS));
        }

        let footer = format!(
            "Digite para filtrar · {} escolher modo pensar · {} voltar",
            key_display_text("tui.select.confirm"),
            key_display_text("tui.select.cancel"),
        );
        let title = format!("Modelo — {}", role.label());
        let mut container = frame(&title, body, Some(&footer));
        clamp_lines(container.render(width), width)
    }

    fn render_pick_thinking(
        &self,
        role: OrchestratorRole,
        model: &Model,
        levels: &[ThinkingLevel],
        selected: usize,
        width: usize,
    ) -> Vec<String> {
        let mut body: Vec<ComponentRef> = Vec::new();
        body.push(text(&fg(ThemeColor::Dim, &format!("Modelo selecionado: {}/{}", model.provider, model.id)), 1, 0));
        body.push(spacer(1));

        let rows: Vec<ListRow> = levels
            .iter()
            .enumerate()
            .map(|(idx, level)| {
                let is_sel = idx == selected;
                let cursor = if is_sel { fg(ThemeColor::Accent, "→ ") } else { "  ".to_string() };
                let label =
                    if is_sel { fg(ThemeColor::Accent, &bold(level.as_str())) } else { level.as_str().to_string() };
                let desc = fg(ThemeColor::Dim, thinking_description(*level));
                ListRow::new(cursor, format!("{label}  {desc}"))
            })
            .collect();
        body.push(list_rows(rows, selected, 10));

        let footer = format!(
            "{} confirmar papel · {} voltar aos modelos",
            key_display_text("tui.select.confirm"),
            key_display_text("tui.select.cancel"),
        );
        let title = format!("Modo Pensar — {}", role.label());
        let mut container = frame(&title, body, Some(&footer));
        clamp_lines(container.render(width), width)
    }
}

impl Component for OrchestratorSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        match self.stage.clone() {
            Stage::Overview { selected } => self.render_overview(selected, width),
            Stage::PickModel { role, selected, filtered } => self.render_pick_model(role, selected, &filtered, width),
            Stage::PickThinking { role, model, levels, selected } => {
                self.render_pick_thinking(role, &model, &levels, selected, width)
            }
        }
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if matches_key(data, "ctrl+c") {
            (self.on_cancel)();
            return;
        }
        match self.stage.clone() {
            Stage::Overview { mut selected } => {
                let total = OrchestratorRole::ALL.len() + 1;
                if kb.matches(data, "tui.select.cancel") || matches_key(data, "escape") {
                    (self.on_cancel)();
                    return;
                }
                if kb.matches(data, "tui.select.up") {
                    selected = if selected == 0 { total - 1 } else { selected - 1 };
                    self.stage = Stage::Overview { selected };
                    return;
                }
                if kb.matches(data, "tui.select.down") {
                    selected = (selected + 1) % total;
                    self.stage = Stage::Overview { selected };
                    return;
                }
                if kb.matches(data, "app.models.save") {
                    (self.on_confirm)(self.settings.clone(), true);
                    return;
                }
                if selected < OrchestratorRole::ALL.len() {
                    let role = OrchestratorRole::ALL[selected];
                    if matches_key(data, "left") {
                        self.cycle_role_thinking(role, -1);
                        return;
                    }
                    if matches_key(data, "right") || matches_key(data, "tab") || data == "t" {
                        self.cycle_role_thinking(role, 1);
                        return;
                    }
                    if kb.matches(data, "tui.select.confirm") {
                        self.enter_pick_model(role);
                    }
                } else if kb.matches(data, "tui.select.confirm") {
                    (self.on_confirm)(self.settings.clone(), self.persist_on_confirm);
                }
            }
            Stage::PickModel { role, mut selected, filtered } => {
                if kb.matches(data, "tui.select.cancel") || matches_key(data, "escape") {
                    let row = OrchestratorRole::ALL.iter().position(|r| *r == role).unwrap_or(0);
                    self.stage = Stage::Overview { selected: row };
                    return;
                }
                if kb.matches(data, "tui.select.up") {
                    if !filtered.is_empty() {
                        selected = if selected == 0 { filtered.len() - 1 } else { selected - 1 };
                        self.stage = Stage::PickModel { role, selected, filtered };
                    }
                    return;
                }
                if kb.matches(data, "tui.select.down") {
                    if !filtered.is_empty() {
                        selected = (selected + 1) % filtered.len();
                        self.stage = Stage::PickModel { role, selected, filtered };
                    }
                    return;
                }
                if kb.matches(data, "tui.select.confirm") {
                    if let Some(model) = filtered.get(selected).cloned() {
                        self.enter_pick_thinking(role, model);
                    }
                    return;
                }
                self.search_input.borrow_mut().handle_input(data);
                if self.submitted.replace(false) {
                    if let Some(model) = filtered.get(selected).cloned() {
                        self.enter_pick_thinking(role, model);
                    }
                    return;
                }
                self.apply_model_filter();
            }
            Stage::PickThinking { role, model, levels, mut selected } => {
                if kb.matches(data, "tui.select.cancel") || matches_key(data, "escape") {
                    self.enter_pick_model(role);
                    return;
                }
                if kb.matches(data, "tui.select.up") {
                    if !levels.is_empty() {
                        selected = if selected == 0 { levels.len() - 1 } else { selected - 1 };
                        self.stage = Stage::PickThinking { role, model, levels, selected };
                    }
                    return;
                }
                if kb.matches(data, "tui.select.down") {
                    if !levels.is_empty() {
                        selected = (selected + 1) % levels.len();
                        self.stage = Stage::PickThinking { role, model, levels, selected };
                    }
                    return;
                }
                if kb.matches(data, "tui.select.confirm") {
                    if let Some(&level) = levels.get(selected) {
                        self.apply_role_selection(role, *model, level);
                    }
                }
            }
        }
    }

    fn handles_input(&self) -> bool {
        true
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.search_input.borrow_mut().focused = focused;
    }

    fn invalidate(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_model(provider: &str, id: &str, reasoning: bool) -> Model {
        Model {
            id: id.into(),
            name: id.into(),
            api: "openai-completions".into(),
            provider: provider.into(),
            base_url: "https://example.invalid".into(),
            reasoning,
            input: vec!["text".into()],
            context_window: 128_000,
            max_tokens: 16_000,
            ..Model::default()
        }
    }

    #[test]
    fn configures_role_model_and_thinking_and_activates() {
        let models = vec![
            test_model("google-antigravity", "claude-opus-5-5", true),
            test_model("google-antigravity", "claude-sonnet-5-5", true),
            test_model("opencode-go", "deepseek-v4.1-flash", false),
        ];
        let confirmed: Rc<RefCell<Option<(OrchestratorSettings, bool)>>> = Rc::default();
        let out = confirmed.clone();
        let mut selector = OrchestratorSelector::new(
            models,
            &OrchestratorSettings::default(),
            None,
            false,
            move |settings, persist| *out.borrow_mut() = Some((settings, persist)),
            || {},
        );

        let overview = selector.render(100).join("\n");
        assert!(overview.contains("Planejador / Revisor"));
        assert!(overview.contains("Executor Principal"));
        assert!(overview.contains("Executor Rápido"));
        assert!(overview.contains("Ativar Orquestrador"));

        // Enter role 0 (Planejador / Revisor) -> PickModel
        selector.handle_input("\r");
        let pick_model = selector.render(100).join("\n");
        assert!(pick_model.contains("Modelo — Planejador / Revisor"));
        // Filter for sonnet and pick it
        for ch in "sonnet".chars() {
            selector.handle_input(&ch.to_string());
        }
        selector.handle_input("\r");
        // Now in PickThinking
        let pick_think = selector.render(100).join("\n");
        assert!(pick_think.contains("Modo Pensar — Planejador / Revisor"));
        // Move down once and confirm
        selector.handle_input("\x1b[B");
        selector.handle_input("\r");

        // Back in Overview at row 0; move down 3 times to "Ativar Orquestrador" and press Enter
        selector.handle_input("\x1b[B");
        selector.handle_input("\x1b[B");
        selector.handle_input("\x1b[B");
        selector.handle_input("\r");

        let (saved, persist) = confirmed.borrow().clone().expect("orchestrator activated");
        assert!(!persist);
        let planner = saved.planner.expect("planner configured");
        assert_eq!(planner.provider.as_deref(), Some("google-antigravity"));
        assert_eq!(planner.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(planner.thinking.is_some());
    }
}

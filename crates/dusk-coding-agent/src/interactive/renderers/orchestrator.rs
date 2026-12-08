//! Renderer for `dusk/orchestrator` delegated phases (`orchestrator_plan`, `orchestrator_task`,
//! `orchestrator_review`, `orchestrator_fix`): shows the active model/role and live progress
//! underneath the lead AI's conversational messages.

use pi_tui::ComponentRef;

use super::timer::format_tool_duration;
use super::{ToolRenderContext, ToolRenderer, ToolResultView, get_text_output, str_arg, text};
use crate::theme::{ThemeColor, theme};

pub struct OrchestratorRenderer {
    kind: &'static str,
}

impl OrchestratorRenderer {
    pub fn plan() -> Self {
        Self { kind: "plan" }
    }

    pub fn task() -> Self {
        Self { kind: "task" }
    }

    pub fn review() -> Self {
        Self { kind: "review" }
    }

    pub fn fix() -> Self {
        Self { kind: "fix" }
    }
}

impl ToolRenderer for OrchestratorRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let theme = theme();
        let role = str_arg(context.args, "role").unwrap_or_default();
        let model = str_arg(context.args, "model").unwrap_or_default();
        let title_arg = str_arg(context.args, "title").unwrap_or_default();
        let task_id = str_arg(context.args, "task_id").unwrap_or_default();
        let round = context.args.get("round").and_then(|v| v.as_u64());
        let max_rounds = context.args.get("max_rounds").and_then(|v| v.as_u64());

        let head = match self.kind {
            "plan" => {
                let label = if role.is_empty() { "Planejador / Revisor" } else { role.as_str() };
                format!(
                    "{} {}",
                    theme.fg(ThemeColor::ToolTitle, &theme.bold(label)),
                    theme.fg(ThemeColor::Accent, &model)
                )
            }
            "task" => {
                let label = if role.is_empty() { "Executor" } else { role.as_str() };
                let task_part = if task_id.is_empty() {
                    title_arg
                } else if title_arg.is_empty() {
                    task_id
                } else {
                    format!("{task_id} · {title_arg}")
                };
                format!(
                    "{} {} {}",
                    theme.fg(ThemeColor::ToolTitle, &theme.bold(label)),
                    theme.fg(ThemeColor::Accent, &model),
                    theme.fg(ThemeColor::Muted, &format!("— {task_part}"))
                )
            }
            "review" => {
                let round_tag = match (round, max_rounds) {
                    (Some(r), Some(m)) => format!("Revisão {r}/{m}"),
                    _ => "Revisão".to_string(),
                };
                format!(
                    "{} {}",
                    theme.fg(ThemeColor::ToolTitle, &theme.bold(&round_tag)),
                    theme.fg(ThemeColor::Accent, &model)
                )
            }
            "fix" => {
                let label = if role.is_empty() { "Correção" } else { role.as_str() };
                let fix_part = if task_id.is_empty() {
                    title_arg
                } else if title_arg.is_empty() {
                    task_id
                } else {
                    format!("{task_id} · {title_arg}")
                };
                format!(
                    "{} {} {}",
                    theme.fg(ThemeColor::ToolTitle, &theme.bold(&format!("Correção · {label}"))),
                    theme.fg(ThemeColor::Accent, &model),
                    theme.fg(ThemeColor::Muted, &format!("— {fix_part}"))
                )
            }
            _ => theme.fg(ThemeColor::ToolTitle, &theme.bold("Orquestrador")),
        };

        text(&head)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        let theme = theme();
        let output = get_text_output(result, context.show_images);
        let body = output.trim();
        if body.is_empty() && !context.is_partial {
            return None;
        }
        let duration = (!context.is_partial)
            .then_some(context.duration_ms)
            .flatten()
            .map(|ms| format!("  {}", theme.fg(ThemeColor::Dim, &format_tool_duration(ms))))
            .unwrap_or_default();

        let lines: Vec<&str> = body.lines().collect();
        let rendered = if context.is_partial {
            let line = lines.last().copied().unwrap_or("trabalhando...");
            theme.fg(ThemeColor::Muted, &format!("↳ {line}"))
        } else if context.is_error {
            theme.fg(ThemeColor::Error, &format!("× {body}{duration}"))
        } else if context.expanded {
            format!("{}{duration}", theme.fg(ThemeColor::ToolOutput, body))
        } else {
            let preview = lines.first().copied().unwrap_or("concluído");
            format!("{}{duration}", theme.fg(ThemeColor::Success, &format!("✓ {preview}")))
        };
        Some(text(&rendered))
    }
}

//! Port of upstream `custom-editor-keybindings.test.ts`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use pi_tui::autocomplete::{
    AutocompleteItem, AutocompleteSuggestions, CompletionResult, SuggestionOptions, SuggestionsFuture,
};
use pi_tui::components::editor::SelectListTheme;
use pi_tui::components::{EditorOptions, EditorTheme, StyleFn};
use pi_tui::testing::VirtualTerminal;
use pi_tui::{AutocompleteProvider, Tui, TuiOptions, ui_loop};

use super::{CustomEditor, EditorHandle, StatusIndicator};
use crate::agent_session::CompactionReason;
use crate::interactive_components::test_support::{setup, setup_with};

fn plain_theme() -> EditorTheme {
    let plain: StyleFn = Rc::new(str::to_string);
    let select_list = SelectListTheme {
        selected_prefix: plain.clone(),
        selected_text: plain.clone(),
        description: plain.clone(),
        scroll_info: plain.clone(),
        no_match: plain.clone(),
    };
    EditorTheme { border_color: plain, select_list }
}

fn editor(tui: &Tui) -> EditorHandle {
    CustomEditor::new(tui, plain_theme(), EditorOptions::default(), false).handle()
}

fn tui() -> Tui {
    Tui::new_main_screen(VirtualTerminal::shared(80, 24), TuiOptions::default())
}

#[test]
fn gives_an_explicit_history_binding_precedence_over_model_cycling() {
    let _keys = setup_with(&[("tui.editor.historyPrevious", "ctrl+p"), ("tui.editor.historyNext", "ctrl+n")]);
    let tui = tui();
    let editor = editor(&tui);
    let model_cycles = Rc::new(Cell::new(0));
    let cycles = model_cycles.clone();
    editor.on_action("app.model.cycleForward", move || cycles.set(cycles.get() + 1));
    editor.add_to_history("previous prompt");
    editor.set_text("draft");

    editor.handle_input("\x10");
    assert_eq!(editor.get_text(), "previous prompt");
    assert_eq!(model_cycles.get(), 0);

    editor.handle_input("\x0e");
    assert_eq!(editor.get_text(), "draft");
}

/// Ctrl+Enter in its Kitty and modifyOtherKeys forms.
const CTRL_ENTER: [&str; 2] = ["\x1b[13;5u", "\x1b[27;5;13~"];

/// The message actions an editor ran and the texts it submitted.
#[derive(Default)]
struct Recorded {
    actions: RefCell<Vec<&'static str>>,
    submitted: RefCell<Vec<String>>,
}

fn recording_editor(tui: &Tui) -> (EditorHandle, Rc<Recorded>) {
    let editor = editor(tui);
    let recorded = Rc::new(Recorded::default());
    for id in ["app.message.followUp", "app.message.dequeue", "app.message.sendNow", "app.message.interrupt"] {
        let recorded = recorded.clone();
        editor.on_action(id, move || recorded.actions.borrow_mut().push(id));
    }
    let sink = recorded.clone();
    editor.on_submit(move |text| sink.submitted.borrow_mut().push(text.to_string()));
    (editor, recorded)
}

#[test]
fn ctrl_enter_runs_only_the_interrupt_action() {
    let _keys = setup();
    let tui = tui();
    let (editor, recorded) = recording_editor(&tui);
    editor.set_text("draft");

    for sequence in CTRL_ENTER {
        editor.handle_input(sequence);
    }
    assert_eq!(*recorded.actions.borrow(), ["app.message.interrupt"; 2]);
    assert!(recorded.submitted.borrow().is_empty());
    assert_eq!(editor.get_text(), "draft", "no new line");

    editor.handle_input("\r");
    assert_eq!(*recorded.submitted.borrow(), ["draft"]);
    assert_eq!(recorded.actions.borrow().len(), 2);
}

#[test]
fn ctrl_enter_keeps_a_new_line_binding_from_keybindings_json() {
    let _keys = setup_with(&[("tui.input.newLine", "ctrl+enter")]);
    let tui = tui();
    let (editor, recorded) = recording_editor(&tui);
    editor.set_text("draft");

    editor.handle_input(CTRL_ENTER[0]);
    assert!(recorded.actions.borrow().is_empty());
    assert!(recorded.submitted.borrow().is_empty());
    assert_eq!(editor.get_text(), "draft\n");
}

/// Offers `/command-0` to `/command-11` and replaces the cursor line with the chosen value.
struct Commands;

impl AutocompleteProvider for Commands {
    fn get_suggestions(&self, _: &[String], _: usize, _: usize, _: SuggestionOptions) -> SuggestionsFuture {
        let items = (0..12).map(|i| AutocompleteItem::new(format!("/command-{i}"), format!("command-{i}"))).collect();
        Box::pin(std::future::ready(Some(AutocompleteSuggestions { items, prefix: "/".into() })))
    }

    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        _cursor_col: usize,
        item: &AutocompleteItem,
        _prefix: &str,
    ) -> CompletionResult {
        let mut lines = lines.to_vec();
        lines[cursor_line] = item.value.clone();
        CompletionResult { lines, cursor_line, cursor_col: item.value.len() }
    }
}

#[test]
fn pages_an_open_autocomplete_menu_before_pasting_an_image_with_the_same_key() {
    // Bind both explicitly: the paste default is Alt+V on Windows and WSL.
    let _keys = setup_with(&[
        ("tui.select.pageDown", "ctrl+v"),
        ("tui.select.pageUp", "alt+v"),
        ("app.clipboard.pasteImage", "ctrl+v"),
    ]);
    let tui = tui();
    let editor = editor(&tui);
    let pastes = Rc::new(Cell::new(0));
    let pasted = pastes.clone();
    editor.set_on_paste_image(Some(Rc::new(move || pasted.set(pasted.get() + 1))));
    let submitted = Rc::new(RefCell::new(String::new()));
    let sink = submitted.clone();
    editor.on_submit(move |text| *sink.borrow_mut() = text.to_string());
    editor.set_autocomplete_provider(Rc::new(Commands));

    editor.handle_input("/");
    for _ in 0..4 {
        ui_loop::run_pending().expect("ui loop");
    }
    assert!(editor.editor().is_showing_autocomplete());
    editor.handle_input("\x16");
    editor.handle_input("\x16");
    editor.handle_input("\x1bv");
    editor.handle_input("\r");

    assert_eq!(pastes.get(), 0);
    assert_eq!(*submitted.borrow(), "/command-5");

    editor.handle_input("\x16");
    assert_eq!(pastes.get(), 1);
}

/// The embedded status takes the border color, like the interactive mode's spinner. A status
/// too wide for the `↑ N more` label leaves only the spinner, styled during the editor render.
#[test]
fn renders_an_embedded_status_that_reads_the_border_color_while_scrolled() {
    let tui = tui();
    let handle = CustomEditor::new(&tui, plain_theme(), EditorOptions::default(), true).handle();
    let editor = handle.editor().clone();
    let color: StyleFn = Rc::new(move |text: &str| (editor.border_color())(text));
    handle.set_working_status_indicator(Some(StatusIndicator::compaction(
        &tui,
        CompactionReason::Threshold,
        Some(color),
    )));
    handle.set_text(&["line"; 30].join("\n"));

    let top = handle.editor().render(80).remove(0);
    assert!(top.contains("↑ 23 more"), "{top}");
}

#[cfg(feature = "onx-native")]
mod plain_editor {
    use pi_tui::components::LoaderIndicatorOptions;
    use pi_tui::components::editor::{EditorLayout, PromptBox};
    use pi_tui::tui::resolve_fake_cursors;
    use pi_tui::utils::{strip_terminal_sequences, visible_width};
    use pi_tui::{CURSOR_MARKER, FAKE_CURSOR_START};

    use super::*;
    use crate::theme::{ThemeColor, theme};

    fn is_selected(editor: &EditorHandle) -> bool {
        let lines = editor.editor().render(40);
        lines.iter().any(|line| line.contains(FAKE_CURSOR_START))
            && !lines.iter().any(|line| line.contains(CURSOR_MARKER))
    }

    #[test]
    fn uses_dim_rules_and_keeps_padding_and_wrapping_without_the_prompt_box() {
        let tui = tui();
        let editor = editor(&tui);
        editor.editor().set_rounded(true);
        let style: StyleFn = Rc::new(str::to_string);
        editor.editor().set_layout(EditorLayout::Harbor(PromptBox {
            marker: style.clone(),
            muted: style,
            placeholder: "placeholder".into(),
        }));
        editor.editor().set_padding_x(2);
        editor.set_plain_editor(true);
        editor.set_text("long prompt text that wraps into the next visual row");
        let lines = editor.editor().render(25);
        let rule = format!(" {} ", theme().fg(ThemeColor::Dim, &"─".repeat(23)));
        assert_eq!(lines.first(), Some(&rule));
        assert_eq!(lines.last(), Some(&rule));
        assert!(lines.len() > 3);
        assert!(lines[1..lines.len() - 1].iter().all(|line| line.starts_with("  ")));
        assert!(lines.iter().all(|line| visible_width(line) == 25 && !line.contains(['›', '│'])));
        editor.set_text("🌈");
        for width in 0..=10 {
            assert!(editor.editor().render(width).iter().all(|line| visible_width(line) <= width), "{width}");
        }
        editor.set_plain_editor(false);
        assert!(editor.editor().render(25)[2].contains('›'));
    }

    #[test]
    fn embeds_working_status_near_the_left_and_falls_back_to_the_spinner() {
        let tui = tui();
        let editor = editor(&tui);
        editor.set_plain_editor(true);
        let options = LoaderIndicatorOptions { frames: Some(vec!["⠋".into()]), interval_ms: None };
        let indicator = StatusIndicator::working(&tui, "Working (esc to interrupt)", Some(options), None);
        editor.set_working_status_indicator(Some(indicator.clone()));
        let lines = editor.editor().render(60);
        assert!(strip_terminal_sequences(&lines[0]).starts_with(" ─── ⠋ Working (esc to interrupt) ─"));
        assert!(!lines[2].contains("Working"));
        assert!(lines.iter().all(|line| visible_width(line) == 60));
        let narrow = editor.editor().render(10);
        assert_eq!(strip_terminal_sequences(&narrow[0]), " ─── ⠋ ── ");
        editor.set_working_status_indicator(None);
        indicator.borrow_mut().dispose();
        assert_eq!(strip_terminal_sequences(&editor.editor().render(10)[0]), " ──────── ");
    }

    #[test]
    fn colors_suggestions_and_select_all_closes_the_menu_without_invoking_escape() {
        let _keys = setup();
        let tui = tui();
        let mut colors = plain_theme();
        colors.select_list.selected_text = Rc::new(|text| format!("\x1b[31m{text}\x1b[0m"));
        let editor =
            CustomEditor::new(&tui, colors, EditorOptions { padding_x: 2, ..Default::default() }, true).handle();
        editor.set_plain_editor(true);
        editor.editor().set_focused(true);
        editor.set_autocomplete_provider(Rc::new(Commands));
        let escapes = Rc::new(Cell::new(0));
        let calls = escapes.clone();
        editor.set_on_escape(Some(Rc::new(move || calls.set(calls.get() + 1))));
        editor.handle_input("/");
        for _ in 0..4 {
            ui_loop::run_pending().expect("ui loop");
        }
        assert!(editor.editor().is_showing_autocomplete());
        let lines = editor.editor().render(60);
        let selected = format!("  {}", theme().fg(ThemeColor::Muted, "→ command-0"));
        let unselected = format!("  {}", theme().fg(ThemeColor::Dim, "  command-1"));
        assert!(lines[3].starts_with(&selected), "{}", lines[3]);
        assert!(lines[4].starts_with(&unselected), "{}", lines[4]);
        editor.handle_input("\x01");
        assert!(is_selected(&editor));
        assert!(!editor.editor().is_showing_autocomplete());
        assert_eq!(escapes.get(), 0);
        editor.handle_input("\x1b");
        assert_eq!(escapes.get(), 1);
        assert!(!is_selected(&editor));
        assert_eq!(editor.get_text(), "/");
    }

    #[test]
    fn selection_only_intercepts_the_configured_shortcut_in_plain_mode() {
        let _keys = setup_with(&[("app.editor.selectAll", "ctrl+s")]);
        let tui = tui();
        let editor = editor(&tui);
        editor.editor().set_focused(true);
        editor.set_text("界\n👩‍💻 a");
        editor.handle_input("\x13");
        assert!(!is_selected(&editor));
        editor.set_plain_editor(true);
        editor.handle_input("\x01");
        assert_eq!(editor.get_cursor().col, 0);
        editor.handle_input("\x13");
        let lines = editor.editor().render(40);
        assert!(is_selected(&editor));
        assert!(lines[1].starts_with(&format!("{FAKE_CURSOR_START}界")));
        assert!(lines[2].starts_with(&format!("{FAKE_CURSOR_START}👩‍💻 a")));
        assert!(resolve_fake_cursors(lines, true)[1].starts_with("\x1b[7m界\x1b[27m"));

        editor.handle_input("\x13");
        assert!(!is_selected(&editor));
        editor.handle_input("\x13");
        editor.set_text("replacement");
        assert!(!is_selected(&editor));
        editor.handle_input("\x13");
        editor.handle_input("\x1b[D");
        assert!(!is_selected(&editor));
        assert_eq!(editor.get_cursor().col, "replacement".len() - 1);
        editor.handle_input("\x13");
        editor.set_plain_editor(false);
        assert!(!is_selected(&editor));
        editor.handle_input("\x01");
        assert_eq!(editor.get_cursor().col, 0);
    }

    #[test]
    fn typing_and_bracketed_paste_replace_selection_as_one_undoable_edit() {
        let _keys = setup_with(&[("tui.editor.undo", "ctrl+z")]);
        let tui = tui();
        let editor = editor(&tui);
        editor.set_plain_editor(true);
        let draft = "old 👩‍💻\ntext";
        editor.set_text(draft);
        let changes = Rc::new(RefCell::new(Vec::new()));
        let sink = changes.clone();
        editor.on_change(move |text| sink.borrow_mut().push(text.to_string()));

        editor.handle_input("\x1b[97;5u");
        editor.handle_input("\x1b[30028u"); // Kitty encoding of 界
        assert_eq!(editor.get_text(), "界");
        assert_eq!(*changes.borrow(), ["界"]);
        editor.handle_input("\x1a");
        assert_eq!(editor.get_text(), draft);

        let payload = "a\r\n🌈";
        editor.handle_input("\x01");
        editor.handle_input("\x1b[200~a\r\n");
        editor.handle_input("🌈\x1b[201~");
        assert_eq!(editor.get_text(), payload.replace("\r\n", "\n"));
        editor.handle_input("\x1a");
        assert_eq!(editor.get_text(), draft);
    }

    #[test]
    fn configured_character_and_word_deletion_replaces_the_selection() {
        let _keys = setup_with(&[
            ("tui.editor.deleteCharForward", "ctrl+f"),
            ("tui.editor.deleteWordBackward", "ctrl+backspace"),
            ("tui.editor.deleteWordForward", "ctrl+delete"),
        ]);
        let tui = tui();
        let editor = editor(&tui);
        editor.set_plain_editor(true);
        for key in ["\x7f", "\x06", "\x1b[127;5u", "\x1b[3;5~"] {
            editor.set_text("first word\nlast word");
            editor.handle_input("\x01");
            editor.handle_input(key);
            assert_eq!(editor.get_text(), "", "{key:?}");
        }
        editor.handle_input("\x01");
        editor.handle_input("text");
        assert_eq!(editor.get_text(), "text");

        editor.set_text("first last");
        editor.handle_input("\x1b[127;5u");
        assert_eq!(editor.get_text(), "first ");
        editor.handle_input("\x1b[H");
        editor.handle_input("\x1b[3;5~");
        assert_eq!(editor.get_text(), " ");
    }
}

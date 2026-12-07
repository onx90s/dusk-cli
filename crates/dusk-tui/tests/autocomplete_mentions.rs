//! `@` completion mixing skill mentions with file paths.

use crate::autocomplete_common;

use autocomplete_common::{apply, suggest};
use pi_tui::AutocompleteProvider;
use pi_tui::autocomplete::{AutocompleteItem, CombinedAutocompleteProvider};

fn mentions() -> Vec<AutocompleteItem> {
    [
        ("skill:live-cuts", "Vertical cuts from a live stream"),
        ("skill:reverse-engineer-anything", "Reverse engineer native and web targets"),
        ("skill:shorts-3d-hyperframes", "Explainer shorts in 3D"),
    ]
    .into_iter()
    .map(|(name, description)| AutocompleteItem::new(format!("@{name}"), name).with_description(description))
    .collect()
}

fn provider(base: &std::path::Path) -> CombinedAutocompleteProvider {
    CombinedAutocompleteProvider::new(Vec::new(), base.to_string_lossy().into_owned(), None).with_mentions(mentions())
}

#[test]
fn lists_mentions_before_files_for_a_bare_at() {
    let root = tempfile::tempdir().unwrap();
    autocomplete_common::setup_folder(root.path(), &[], &[("notes.md", "x")]);
    let result = suggest(&provider(root.path()), "analyze this @", 14, false).expect("suggestions for @");
    assert_eq!(result.prefix, "@");
    let values: Vec<String> = result.items.iter().map(|item| item.value.clone()).collect();
    assert_eq!(values.first().map(String::as_str), Some("@skill:live-cuts"), "{values:?}");
    assert!(values.iter().any(|value| value == "@notes.md"), "{values:?}");
}

#[test]
fn matches_a_mention_on_the_bare_skill_name() {
    let root = tempfile::tempdir().unwrap();
    let result = suggest(&provider(root.path()), "analyze this @live", 17, false).expect("suggestions");
    let values: Vec<String> = result.items.iter().map(|item| item.value.clone()).collect();
    assert_eq!(values, ["@skill:live-cuts"]);
    assert_eq!(result.items[0].description.as_deref(), Some("Vertical cuts from a live stream"));
}

#[test]
fn completes_the_explicit_mention_form() {
    let root = tempfile::tempdir().unwrap();
    let provider = provider(root.path());
    let line = "analyze this @live";
    let result = suggest(&provider, line, line.len(), false).expect("suggestions");
    let completed = apply(&provider, line, line.len(), &result.items[0], &result.prefix);
    assert_eq!(completed.lines[0], "analyze this @skill:live-cuts ");
    assert_eq!(completed.cursor_col, "analyze this @skill:live-cuts ".len());
}

#[test]
fn mentions_only_omits_paths_and_keeps_skill_completion() {
    let root = tempfile::tempdir().unwrap();
    autocomplete_common::setup_folder(root.path(), &[], &[("notes.md", "x")]);
    let provider = CombinedAutocompleteProvider::new(Vec::new(), root.path().to_string_lossy().into_owned(), None)
        .with_mentions(mentions())
        .without_at_files();
    let result = suggest(&provider, "analyze this @", 14, false).expect("suggestions for @");
    let values: Vec<String> = result.items.iter().map(|item| item.value.clone()).collect();
    assert_eq!(values, ["@skill:live-cuts", "@skill:reverse-engineer-anything", "@skill:shorts-3d-hyperframes"]);
    assert!(!provider.should_trigger_file_completion(&["@".into()], 0, 1));
}

#[test]
fn keeps_file_search_when_no_mention_matches() {
    let root = tempfile::tempdir().unwrap();
    autocomplete_common::setup_folder(root.path(), &[], &[("main.rs", "x")]);
    let result = suggest(&provider(root.path()), "@mai", 4, false).expect("suggestions");
    let values: Vec<String> = result.items.iter().map(|item| item.value.clone()).collect();
    assert_eq!(values, ["@main.rs"]);
}

#[test]
fn completes_the_explicit_prefix_typed_by_hand() {
    let root = tempfile::tempdir().unwrap();
    let provider = provider(root.path());
    let line = "@skill:";
    let result = suggest(&provider, line, line.len(), false).expect("suggestions");
    assert_eq!(result.prefix, "@skill:");
    assert_eq!(result.items.len(), 3);
    let completed = apply(&provider, line, line.len(), &result.items[0], &result.prefix);
    assert_eq!(completed.lines[0], "@skill:live-cuts ");
}

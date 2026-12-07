//! Rotating English prompt hints for the native plain editor.

pub(super) const PROMPT_HINTS: &[&str] = &[
    "How can I help you today?",
    "Describe a task, ask a question, or paste code…",
    "What should we build, debug, or improve?",
    "Ask Dusk to inspect the codebase or review changes…",
    "Share an error, stack trace, or design idea…",
];

pub(super) fn prompt_hint(index: usize) -> &'static str {
    PROMPT_HINTS[index % PROMPT_HINTS.len()]
}

pub(super) fn next_hint(index: usize) -> usize {
    index.wrapping_add(1) % PROMPT_HINTS.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_rotate_after_each_submission() {
        assert_eq!(prompt_hint(0), PROMPT_HINTS[0]);
        assert_eq!(prompt_hint(1), PROMPT_HINTS[1]);
        assert_eq!(prompt_hint(PROMPT_HINTS.len()), PROMPT_HINTS[0]);
        assert_eq!(next_hint(PROMPT_HINTS.len() - 1), 0);
    }
}

//! Bounded, numbered excerpts for recovering from a failed exact replacement.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use super::truncate::truncate_line;

pub(super) const MAX_CANDIDATES: usize = 3;
const CONTEXT_LINES: usize = 2;
const MAX_LINE_CHARS: usize = 180;
const MAX_ANCHORS: usize = 16;

/// Look for intact lines first, then use shared identifiers to locate a changed line.
pub(super) fn nearby_lines(original: &str, old: &str) -> Vec<usize> {
    let anchors: HashSet<_> = old.lines().map(str::trim).filter(|line| line.len() >= 4).take(MAX_ANCHORS).collect();
    let identifiers: HashMap<_, _> =
        words(old).take(MAX_ANCHORS).enumerate().map(|(index, word)| (word, 1u32 << index)).collect();
    let mut candidates = Vec::<(usize, usize)>::new();
    for (index, line) in original.lines().enumerate() {
        let score = if anchors.contains(line.trim()) {
            MAX_ANCHORS + line.trim().len().min(MAX_LINE_CHARS)
        } else {
            // Count distinct shared identifiers so repeating a word cannot dominate the ranking.
            let bits = words(line).fold(0, |bits, word| bits | identifiers.get(word).copied().unwrap_or(0));
            bits.count_ones() as usize
        };
        if score == 0 {
            continue;
        }
        let close = candidates.iter().position(|(known, _)| index.abs_diff(*known) <= CONTEXT_LINES);
        if let Some(known) = close {
            if candidates[known].1 >= score {
                continue;
            }
            candidates.remove(known);
        }
        let rank = candidates.partition_point(|(_, previous)| *previous >= score);
        if rank < MAX_CANDIDATES {
            candidates.insert(rank, (index, score));
            candidates.truncate(MAX_CANDIDATES);
        }
    }
    candidates.into_iter().map(|(line, _)| line).collect()
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !ch.is_alphanumeric() && ch != '_').filter(|word| word.len() >= 4)
}

pub(super) fn recovery_context(original: &str, candidates: &[usize]) -> String {
    if candidates.is_empty() {
        return "\nRead the file to get the current text before retrying.".into();
    }
    let mut text = "\nRead or copy the exact text around these candidate lines before retrying:".to_owned();
    let lines: Vec<_> = original.lines().collect();
    for &line in candidates {
        let _ = write!(text, "\n\nLine {}:", line + 1);
        let start = line.saturating_sub(CONTEXT_LINES);
        let end = (line + CONTEXT_LINES + 1).min(lines.len());
        for (i, value) in lines[start..end].iter().enumerate() {
            let (value, _) = truncate_line(value, MAX_LINE_CHARS);
            let _ = write!(text, "\n{} | {value}", start + i + 1);
        }
    }
    text
}

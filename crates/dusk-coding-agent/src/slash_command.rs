//! Local suggestions for mistyped terminal commands.

const MAX_NAME_LEN: usize = 64;

pub(crate) fn unknown_command<'a>(name: &str, commands: impl IntoIterator<Item = &'a str>) -> String {
    let message = format!("Unknown command /{name}.");
    match closest(name, commands) {
        Some(command) => format!("{message} Did you mean /{command}?"),
        None => format!("{message} Type / to browse available commands."),
    }
}

fn closest<'a>(name: &str, commands: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    if name.len() < 2 || name.len() > MAX_NAME_LEN || !name.is_ascii() {
        return None;
    }
    let max_distance = if name.len() < 5 { 1 } else { 2 };
    let mut best = None;
    let mut best_score = usize::MAX;
    let mut tied = false;
    for command in commands {
        if command.len() > MAX_NAME_LEN || !command.is_ascii() {
            continue;
        }
        let difference = command.len().abs_diff(name.len());
        let prefix = name.len() >= 3 && command.get(..name.len()).is_some_and(|p| p.eq_ignore_ascii_case(name));
        let score = if prefix && difference <= 3 {
            difference
        } else if difference <= max_distance {
            let distance = edit_distance(name.as_bytes(), command.as_bytes());
            if distance > max_distance {
                continue;
            }
            distance
        } else {
            continue;
        };
        if score < best_score {
            best = Some(command);
            best_score = score;
            tied = false;
        } else if score == best_score && best != Some(command) {
            tied = true;
        }
    }
    if tied { None } else { best }
}

/// Levenshtein distance with adjacent transpositions, using three bounded rows.
fn edit_distance(a: &[u8], b: &[u8]) -> usize {
    let mut previous_previous = [0; MAX_NAME_LEN + 1];
    let mut previous: [usize; MAX_NAME_LEN + 1] = std::array::from_fn(|i| i);
    let mut current = [0; MAX_NAME_LEN + 1];
    for (i, left) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, right) in b.iter().enumerate() {
            let substitution = usize::from(!left.eq_ignore_ascii_case(right));
            let mut distance = (previous[j] + substitution).min(previous[j + 1] + 1).min(current[j] + 1);
            if i > 0 && j > 0 && left.eq_ignore_ascii_case(&b[j - 1]) && a[i - 1].eq_ignore_ascii_case(right) {
                distance = distance.min(previous_previous[j - 1] + 1);
            }
            current[j + 1] = distance;
        }
        std::mem::swap(&mut previous_previous, &mut previous);
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_clear_typos_and_ignores_distant_or_ambiguous_names() {
        let commands = ["resume", "retry", "quit", "reload"];
        for name in ["resuem", "resme", "resu", "RESUME"] {
            assert_eq!(unknown_command(name, commands), format!("Unknown command /{name}. Did you mean /resume?"));
        }
        assert!(unknown_command("zzzz", commands).ends_with("Type / to browse available commands."));
        assert!(unknown_command("ret", ["retry", "retro"]).ends_with("Type / to browse available commands."));
    }
}

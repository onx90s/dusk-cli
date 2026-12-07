//! Lightweight architecture documentation and workspace invariant check (`cargo xtask docs-check`).
//!
//! Verifies that `docs/ARQUITETURA.md` stays in sync with:
//! - workspace members declared in root `Cargo.toml`
//! - `DEFAULT_TOOLS` declared in `crates/dusk-coding-agent/src/tools/mod.rs`
//! - Cargo features declared in `crates/dusk-coding-agent/Cargo.toml`
//! - absence of stale references to removed modules (such as `whatsapp.rs`)

use std::path::Path;

pub fn run(root: &Path) -> Result<(), String> {
    let cargo_toml =
        std::fs::read_to_string(root.join("Cargo.toml")).map_err(|error| format!("read Cargo.toml: {error}"))?;
    let agent_toml = std::fs::read_to_string(root.join("crates/dusk-coding-agent/Cargo.toml"))
        .map_err(|error| format!("read crates/dusk-coding-agent/Cargo.toml: {error}"))?;
    let tools_mod = std::fs::read_to_string(root.join("crates/dusk-coding-agent/src/tools/mod.rs"))
        .map_err(|error| format!("read tools/mod.rs: {error}"))?;
    let arch_doc = std::fs::read_to_string(root.join("docs/ARQUITETURA.md"))
        .map_err(|error| format!("read docs/ARQUITETURA.md: {error}"))?;

    let mut errors = Vec::new();

    // 1. Workspace members exist and appear in docs/ARQUITETURA.md.
    let members = parse_workspace_members(&cargo_toml);
    if members.is_empty() {
        errors.push("could not parse [workspace] members from Cargo.toml".to_string());
    }
    for member in &members {
        if !root.join(member).is_dir() {
            errors.push(format!("workspace member `{member}` does not exist on disk"));
        }
        let crate_name = Path::new(member).file_name().and_then(|name| name.to_str()).unwrap_or(member.as_str());
        if !arch_doc.contains(&format!("`{crate_name}`")) {
            errors.push(format!("docs/ARQUITETURA.md does not mention workspace member `{crate_name}`"));
        }
    }

    // 2. DEFAULT_TOOLS entries appear in docs/ARQUITETURA.md.
    let default_tools = parse_default_tools(&tools_mod);
    if default_tools.is_empty() {
        errors.push("could not parse DEFAULT_TOOLS from crates/dusk-coding-agent/src/tools/mod.rs".to_string());
    }
    for tool in &default_tools {
        if !arch_doc.contains(&format!("`{tool}`")) {
            errors.push(format!("docs/ARQUITETURA.md does not mention DEFAULT_TOOLS entry `{tool}`"));
        }
    }

    // 3. Cargo features of dusk-coding-agent appear in docs/ARQUITETURA.md.
    let features = parse_features(&agent_toml);
    if features.is_empty() {
        errors.push("could not parse [features] from crates/dusk-coding-agent/Cargo.toml".to_string());
    }
    for feature in &features {
        if !arch_doc.contains(&format!("`{feature}`")) {
            errors.push(format!("docs/ARQUITETURA.md does not mention Cargo feature `{feature}`"));
        }
    }

    // 4. Removed modules should not linger as active components in docs/ARQUITETURA.md.
    for stale in ["`whatsapp.rs`", "`dusk whatsapp"] {
        if arch_doc.contains(stale) {
            errors.push(format!("docs/ARQUITETURA.md still references removed surface {stale}"));
        }
    }

    if !errors.is_empty() {
        return Err(format!("docs-check failed:\n- {}", errors.join("\n- ")));
    }

    println!(
        "docs-check ok: {} workspace members, {} default tools, {} Cargo features verified against docs/ARQUITETURA.md",
        members.len(),
        default_tools.len(),
        features.len()
    );
    Ok(())
}

fn parse_workspace_members(cargo_toml: &str) -> Vec<String> {
    let mut in_workspace = false;
    let mut in_members = false;
    let mut members = Vec::new();
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_workspace = trimmed == "[workspace]";
            in_members = false;
            continue;
        }
        if !in_workspace {
            continue;
        }
        if trimmed.starts_with("members") && trimmed.contains('[') {
            in_members = true;
            extract_quoted(trimmed, &mut members);
            if trimmed.contains(']') {
                in_members = false;
            }
            continue;
        }
        if in_members {
            extract_quoted(trimmed, &mut members);
            if trimmed.contains(']') {
                in_members = false;
            }
        }
    }
    members
}

fn parse_default_tools(tools_mod: &str) -> Vec<String> {
    let Some(start) = tools_mod.find("pub const DEFAULT_TOOLS:") else {
        return Vec::new();
    };
    let rest = &tools_mod[start..];
    let Some(eq) = rest.find('=') else {
        return Vec::new();
    };
    let after_eq = &rest[eq + 1..];
    let Some(open) = after_eq.find("&[") else {
        return Vec::new();
    };
    let slice = &after_eq[open + 2..];
    let Some(close) = slice.find(']') else {
        return Vec::new();
    };
    let mut tools = Vec::new();
    extract_quoted(&slice[..close], &mut tools);
    tools
}

fn parse_features(agent_toml: &str) -> Vec<String> {
    let mut in_features = false;
    let mut features = Vec::new();
    for line in agent_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_features = trimmed == "[features]";
            continue;
        }
        if !in_features || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((name, _)) = trimmed.split_once('=') {
            let name = name.trim();
            if !name.is_empty() && name != "default" {
                features.push(name.to_string());
            }
        }
    }
    features
}

fn extract_quoted(text: &str, out: &mut Vec<String>) {
    let mut rest = text;
    while let Some(start) = rest.find('"') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('"') else {
            break;
        };
        out.push(rest[..end].to_string());
        rest = &rest[end + 1..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_members_tools_and_features() {
        let toml = "[workspace]\nmembers = [\n  \"crates/dusk-diff\",\n  \"xtask\",\n]\n";
        assert_eq!(parse_workspace_members(toml), vec!["crates/dusk-diff", "xtask"]);

        let tools = "pub const DEFAULT_TOOLS: &[&str] = &[\"read\", \"bash\", \"ls\"];";
        assert_eq!(parse_default_tools(tools), vec!["read", "bash", "ls"]);

        let features = "[features]\ndefault = [\"experimental\"]\nexperimental = []\nonx-native = []\n";
        assert_eq!(parse_features(features), vec!["experimental", "onx-native"]);
    }
}

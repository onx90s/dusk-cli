use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use serde::Deserialize;
use serde_json::Value;

use crate::resources::frontmatter::parse_frontmatter;

use super::{AgentSession, valid_name};

pub(super) const BUILTINS: &[&str] = &["general-purpose", "Explore", "Plan"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    pub name: String,
    pub description: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    pub model: Option<String>,
    pub thinking: Option<pi_ai::ThinkingLevel>,
    pub tools: Option<ToolNames>,
    pub disallowed_tools: Option<ToolNames>,
    pub max_turns: Option<usize>,
    pub inherit_context: Option<bool>,
    pub run_in_background: Option<bool>,
    pub persist_session: Option<bool>,
    pub isolated: Option<bool>,
    pub isolation: Option<String>,
    pub allowed_subagents: Option<String>,
    pub prompt_mode: Option<String>,
    pub structured_output: Option<Value>,
    pub memory: Option<Memory>,
    pub skills: Option<Skills>,
    #[serde(skip)]
    pub body: String,
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Memory {
    Project,
    Local,
    User,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Skills {
    enabled: bool,
    #[serde(default)]
    names: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum ToolNames {
    List(Vec<String>),
    CommaSeparated(String),
}

impl ToolNames {
    fn names(&self) -> Vec<&str> {
        match self {
            Self::List(names) => names.iter().map(String::as_str).collect(),
            Self::CommaSeparated(list) if list == "none" || list.is_empty() => Vec::new(),
            Self::CommaSeparated(list) => list.split(',').map(str::trim).collect(),
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names().contains(&name)
    }
}

impl Definition {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let content = fs::read_to_string(path)?;
        let parsed = parse_frontmatter(&content)?;
        let mut definition: Self = serde_json::from_value(Value::Object(parsed.frontmatter))?;
        definition.body = parsed.body;
        ensure!(valid_name(&definition.name), "Invalid agent name");
        ensure!(!definition.description.trim().is_empty(), "Description must not be empty");
        ensure!(
            definition.model.as_deref().is_none_or(|model| !model.trim().is_empty()),
            "Agent model must not be empty"
        );
        for name in definition.tools.iter().chain(definition.disallowed_tools.iter()).flat_map(ToolNames::names) {
            ensure!(matches!(name, "read" | "grep" | "find" | "ls"), "Unknown or prohibited worker tool {name}");
        }
        ensure!(definition.isolated != Some(false), "Native workers require isolation from extension and MCP tools");
        ensure!(
            definition.isolation.as_deref().is_none_or(|mode| mode == "off" || mode == "worktree"),
            "Unknown isolation mode"
        );
        ensure!(
            definition.allowed_subagents.as_deref().is_none_or(|allow| allow == "none"),
            "Nested delegation is unavailable"
        );
        ensure!(
            definition.prompt_mode.as_deref().is_none_or(|mode| mode == "append" || mode == "replace"),
            "Unknown prompt_mode"
        );
        Ok(definition)
    }
}

pub(super) fn context(session: &AgentSession, definition: &Definition) -> anyhow::Result<String> {
    let mut context = String::new();
    if let Some(memory) = definition.memory {
        let trusted = session.services().resources().project_trusted();
        let (root, folder) = match memory {
            Memory::Project if trusted => (session.cwd(), ".pi/agent-memory"),
            Memory::Local if trusted => (session.cwd(), ".pi/agent-memory-local"),
            Memory::User => (session.services().agent_dir.as_path(), "agent-memory"),
            _ => anyhow::bail!("Project subagent memory requires a trusted project"),
        };
        let relative = Path::new(folder).join(&definition.name).join("MEMORY.md");
        let mut path = root.to_path_buf();
        for component in relative.components() {
            path.push(component.as_os_str());
            match fs::symlink_metadata(&path) {
                Ok(metadata) => ensure!(!metadata.is_symlink(), "Subagent memory cannot contain symlinks"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
        if path.is_file() {
            let text = read_context(&path)?;
            context.push_str(&format!("<memory>{}</memory>\n", super::escape_xml(&text)));
        }
    }
    if let Some(skills) = &definition.skills
        && skills.enabled
    {
        let loader = session.services().resources();
        let loaded = &loader.resources().skills;
        for name in &skills.names {
            let skill = loaded
                .iter()
                .find(|skill| skill.name == *name && !skill.disable_model_invocation)
                .with_context(|| format!("Subagent skill {name} is unavailable"))?;
            let text = read_context(&skill.file_path)?;
            context.push_str(&format!(
                "<skill name=\"{}\">{}</skill>\n",
                super::escape_xml(name),
                super::escape_xml(&text)
            ));
        }
    }
    Ok(context)
}

fn read_context(path: &Path) -> anyhow::Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_file() && !metadata.is_symlink(), "Subagent context must be a regular file");
    let data = fs::read(path)?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

pub(super) fn resolve(session: &AgentSession, name: &str) -> anyhow::Result<Option<Definition>> {
    ensure!(valid_name(name), "Invalid subagent type");
    let mut locations = Vec::new();
    if session.services().resources().project_trusted() {
        locations.extend([session.cwd().join(".pi/agents"), session.cwd().join(".agents/agents")]);
    }
    locations.push(session.services().agent_dir.join("agents"));
    for location in locations {
        if let Some(found) = read_named(session, &location, name)? {
            ensure!(found.enabled, "Subagent type {name} is disabled");
            return Ok(Some(found));
        }
    }
    ensure!(BUILTINS.contains(&name), "Unknown subagent type {name}");
    Ok(None)
}

fn read_named(session: &AgentSession, location: &Path, name: &str) -> anyhow::Result<Option<Definition>> {
    let root = match fs::symlink_metadata(location) {
        Ok(metadata) if metadata.is_dir() && !metadata.is_symlink() => location.canonicalize()?,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut files: Vec<PathBuf> = fs::read_dir(root)?
        .filter_map(Result::ok)
        .filter(|file| file.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
        .collect();
    files.sort();
    let mut found = None;
    for path in files {
        match Definition::read(&path).with_context(|| format!("Invalid subagent definition {}", path.display())) {
            Ok(definition) if definition.name == name => {
                ensure!(found.is_none(), "Ambiguous subagent type {name} in {}", location.display());
                found = Some(definition);
            }
            Ok(_) => {}
            Err(error) if path.file_stem().is_some_and(|stem| stem == name) => return Err(error),
            Err(error) => session.notify(&format!("{error:#}"), crate::agent_session::builtins::NotifyLevel::Warning),
        }
    }
    Ok(found)
}

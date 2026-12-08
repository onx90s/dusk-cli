//! Waiting for servers: prompts can wait briefly for servers with `direct` tools; tools that reach
//! other tools (codemode scripts, `tool_search`) and the resource tools wait for the servers they need
//! when they run, and connect the `lazy` servers among them whose tools are not known yet.

use std::time::Duration;

use pi_agent::ToolReach;
use tokio_util::sync::CancellationToken;

use super::{Inner, McpManager, NotifyLevel, Ready, Server};
use crate::config::mcp_namespace;
use crate::naming::{LIST_MCP_RESOURCE_TEMPLATES_TOOL, LIST_MCP_RESOURCES_TOOL, READ_MCP_RESOURCE_TOOL};
use crate::runtime::McpServerConnection;
use crate::section::{McpServerListing, has_direct_tools, render_servers_section};

pub const STILL_CONNECTING_MESSAGE: &str =
    "MCP servers are still connecting; their tools become available once connected.";

const FIRST_PROMPT_WAIT: Duration = Duration::from_millis(120);
const NAMED_SERVER_WAIT: Duration = Duration::from_millis(1500);
const SEARCH_WAIT: Duration = Duration::from_millis(120);

/// Whether a call that reaches `reach` (see `AgentTool::reaches_tools`) needs the server: it reaches
/// every tool, or one of its words contains the server's namespace.
pub fn reaches_server(reach: &ToolReach, server: &str) -> bool {
    match reach {
        ToolReach::All => true,
        ToolReach::Words(words) => {
            let namespace = mcp_namespace(server);
            words.iter().any(|word| word.contains(&namespace))
        }
    }
}

impl McpManager {
    /// Give direct servers a short window to connect on the first prompt.
    pub async fn wait_for_direct_servers(&self) -> bool {
        self.wait_for_prompt_servers(None).await
    }

    /// Connect uncached direct servers in the background. Give explicitly named servers more time,
    /// including on later prompts. Returns false if the relevant connections are still pending.
    pub async fn wait_for_prompt_servers(&self, prompt: Option<&str>) -> bool {
        let names: Vec<&str> =
            prompt.filter(|text| text.contains("mcp__")).into_iter().flat_map(namespace_words).collect();
        let offers_direct = |server: &Server| server.enabled() && has_direct_tools(&server.entry);
        let (first_prompt, requested) = {
            let mut state = self.inner.lock();
            let first_prompt = !std::mem::replace(&mut state.waited_for_startup, true);
            let requested: Vec<u64> = state
                .servers
                .iter()
                .filter(|server| offers_direct(server) && mentions_namespace(&names, &server.entry.name))
                .map(|server| server.id)
                .collect();
            (first_prompt, requested)
        };
        if !first_prompt && requested.is_empty() {
            return true;
        }
        for id in self
            .inner
            .idle_without_tools(|server| offers_direct(server) && (first_prompt || requested.contains(&server.id)))
        {
            self.inner.connect_idle(id);
        }
        let ready: Vec<Ready> = {
            let state = self.inner.lock();
            state
                .servers
                .iter()
                .filter(|server| {
                    offers_direct(server) && !server.cached && (requested.is_empty() || requested.contains(&server.id))
                })
                .filter_map(|server| server.ready.clone())
                .collect()
        };
        if ready.is_empty() {
            return true;
        }
        let all = futures::future::join_all(ready);
        let limit = if requested.is_empty() { FIRST_PROMPT_WAIT } else { NAMED_SERVER_WAIT };
        let wait = self.inner.options.startup_wait.min(limit);
        let finished = tokio::time::timeout(wait, all).await.is_ok();
        if !finished {
            self.inner.notify(STILL_CONNECTING_MESSAGE, NotifyLevel::Info);
        }
        finished
    }

    /// The `mcp_servers` system prompt section as the servers are now.
    pub fn servers_section(&self) -> Option<String> {
        let state = self.inner.lock();
        let listings: Vec<McpServerListing> = state
            .servers
            .iter()
            .map(|server| McpServerListing {
                entry: server.entry.clone(),
                instructions: server
                    .connection
                    .as_ref()
                    .and_then(McpServerConnection::instructions)
                    .or_else(|| server.cached_instructions.clone()),
            })
            .collect();
        render_servers_section(&listings)
    }

    /// Whether `query` explicitly mentions an enabled, uncached server by namespace (`mcp__<name>`)
    /// or server name, so `tool_search` should wait for it even when other tools already matched.
    pub fn mentions_uncached_server(&self, query: &str) -> bool {
        let state = self.inner.lock();
        state
            .servers
            .iter()
            .any(|server| server.enabled() && !server.cached && mentions_server(query, &server.entry.name))
    }

    /// Refresh uncached search results within a short window. An explicit namespace or server name
    /// scopes the lookup to matching servers and gives those connections more time.
    pub async fn wait_for_tool_search(&self, query: &str, cancel: &CancellationToken) -> bool {
        let matched_ids: Vec<u64> = {
            let state = self.inner.lock();
            state
                .servers
                .iter()
                .filter(|server| server.enabled() && mentions_server(query, &server.entry.name))
                .map(|server| server.id)
                .collect()
        };
        let scoped = !matched_ids.is_empty();
        let matches = |server: &Server| !scoped || matched_ids.contains(&server.id);
        for id in self.inner.idle_without_tools(matches) {
            self.inner.connect_idle(id);
        }
        let ids: Vec<_> = self
            .inner
            .lock()
            .servers
            .iter()
            .filter(|server| server.enabled() && !server.cached && server.ready.is_some() && matches(server))
            .map(|server| server.id)
            .collect();
        if ids.is_empty() {
            return true;
        }
        let limit = if scoped { NAMED_SERVER_WAIT } else { SEARCH_WAIT };
        tokio::time::timeout(self.inner.options.startup_wait.min(limit), self.inner.wait_for_servers(&ids, cancel))
            .await
            .is_ok()
    }

    /// Wait before a tool call for the servers it needs: those a tool that reaches other tools may
    /// reach (`reach`, from `AgentTool::reaches_tools`), all of them for the resource tools, else the
    /// tool's own server. Reached `lazy` servers without a tool cache connect first; other `lazy`
    /// servers connect when one of their tools is called.
    pub async fn wait_for_tool_call(&self, tool_name: &str, reach: Option<&ToolReach>, cancel: &CancellationToken) {
        if let Some(reach) = reach {
            for id in self.inner.idle_without_tools(|server| reaches_server(reach, &server.entry.name)) {
                self.inner.connect_idle(id);
            }
        }
        let waiting: Vec<u64> = {
            let state = self.inner.lock();
            let ready = state.servers.iter().filter(|server| server.enabled() && server.ready.is_some());
            let resource_tool = [LIST_MCP_RESOURCES_TOOL, LIST_MCP_RESOURCE_TEMPLATES_TOOL, READ_MCP_RESOURCE_TOOL]
                .contains(&tool_name);
            if let Some(reach) = reach {
                ready.filter(|server| reaches_server(reach, &server.entry.name)).map(|server| server.id).collect()
            } else if resource_tool {
                ready.map(|server| server.id).collect()
            } else {
                let owner = state.registry.owner(tool_name);
                let owned = ready.filter(|server| owner.as_deref() == Some(server.entry.name.as_str()));
                owned.map(|server| server.id).collect()
            }
        };
        self.inner.wait_for_servers(&waiting, cancel).await;
    }
}

fn namespace_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !ch.is_alphanumeric() && ch != '_').filter(|word| word.starts_with("mcp__"))
}

fn mentions_namespace(names: &[&str], server: &str) -> bool {
    if names.is_empty() {
        return false;
    }
    let namespace = mcp_namespace(server);
    names
        .iter()
        .any(|name| name.strip_prefix(&namespace).is_some_and(|suffix| suffix.is_empty() || suffix.starts_with("__")))
}

/// Whether `query` names `server` via `mcp__<sanitized>[__...]` or as a whole word matching its
/// configured name / sanitized identifier (case-insensitive, at least 3 characters to avoid
/// matching short common words).
fn mentions_server(query: &str, server: &str) -> bool {
    let namespace = mcp_namespace(server);
    let sanitized = namespace.strip_prefix("mcp__").unwrap_or(server);
    let raw_lower = server.to_ascii_lowercase();
    let sanitized_lower = sanitized.to_ascii_lowercase();
    let ns_lower = namespace.to_ascii_lowercase();
    let match_bare = sanitized_lower.len() >= 3;
    query.split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-').any(|word| {
        if word.is_empty() {
            return false;
        }
        let lower = word.to_ascii_lowercase();
        if lower.strip_prefix(&ns_lower).is_some_and(|suffix| suffix.is_empty() || suffix.starts_with("__")) {
            return true;
        }
        match_bare && (lower == raw_lower || lower == sanitized_lower)
    })
}

impl Inner {
    /// Wait for the latest connection tries of the servers, including ones queued while waiting.
    pub(super) async fn wait_for_servers(&self, ids: &[u64], cancel: &CancellationToken) {
        loop {
            let ready: Vec<(u64, Ready)> = {
                let state = self.lock();
                let servers = ids.iter().filter_map(|id| state.server(*id)).filter(|server| server.enabled());
                servers.filter_map(|server| Some((server.id, server.ready.clone()?))).collect()
            };
            if ready.is_empty() || cancel.is_cancelled() {
                return;
            }
            tokio::select! {
                _ = futures::future::join_all(ready.iter().map(|(_, ready)| ready.clone())) => {}
                () = cancel.cancelled() => return,
            }
            let state = self.lock();
            let settled = ready.iter().all(|(id, ready)| match state.server(*id) {
                Some(server) => !server.enabled() || server.ready.as_ref().is_some_and(|current| current.ptr_eq(ready)),
                None => true,
            });
            if settled {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use pi_agent::ToolReach;

    use super::{mentions_server, reaches_server};

    fn words(text: &[&str]) -> ToolReach {
        ToolReach::Words(text.iter().map(|word| word.to_string()).collect())
    }

    #[test]
    fn calls_need_the_servers_they_may_reach() {
        assert!(reaches_server(&words(&["await", "tools", "mcp__my_docs__search"]), "my-docs"));
        assert!(reaches_server(&ToolReach::All, "docs"));
        assert!(!reaches_server(&words(&["mysearchTools"]), "docs"));
        assert!(!reaches_server(&words(&["mcp__other__x"]), "docs"));
        assert!(!reaches_server(&words(&[]), "docs"));
    }

    #[test]
    fn mentions_server_matches_namespace_and_server_name_words() {
        assert!(mentions_server("use mcp__my_docs__search", "my-docs"));
        assert!(mentions_server("obscura screenshot", "obscura"));
        assert!(mentions_server("Obscura navigation", "obscura"));
        assert!(mentions_server("my-docs query", "my-docs"));
        assert!(mentions_server("my_docs query", "my-docs"));
        assert!(!mentions_server("myobscura screenshot", "obscura"));
        assert!(!mentions_server("go build", "go"));
        assert!(mentions_server("mcp__go", "go"));
    }
}

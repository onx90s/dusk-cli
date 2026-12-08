# Dusk CLI

Agente de código interativo em Rust para o terminal — com **Orquestrador Multi-Modelo**, **memória nativa híbrida**, **MCP**, **subagentes** e suporte a múltiplos provedores de LLM em um único binário nativo.

## Instalação (binário pré-compilado, sem Rust e sem compilar)

**Linux / macOS:**

```sh
curl -fsSL https://raw.githubusercontent.com/onx90s/dusk-cli/main/install.sh | sh
```

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/onx90s/dusk-cli/main/install.ps1 | iex
```

**npm (Linux, macOS e Windows):**

```sh
npm install -g duskcli
```

Os três caminhos baixam o binário pré-compilado do seu sistema das [GitHub Releases](https://github.com/onx90s/dusk-cli/releases) de `onx90s/dusk-cli`, validam o `SHA-256` contra o `SHA256SUMS` e deixam o comando `dusk` disponível — **sem `git`, sem Rust, sem baixar código-fonte**.

| Sistema | Arquiteturas |
| --- | --- |
| **Linux** | `x86_64` (musl estático e glibc), `aarch64` (ARM64), `armv7` |
| **macOS** | `aarch64` (Apple Silicon), `x86_64` (Intel) |
| **Windows** | `x86_64`, `aarch64` |

Atualize depois com `dusk update --self`. Instalações via `cargo` e Homebrew são atualizadas pelo próprio gerenciador.

## Uso rápido

```sh
# 1. Autenticar (API key ou login por assinatura)
dusk
# dentro do Dusk, rode: /login

# 2. Ou definir chave por variável de ambiente
export ANTHROPIC_API_KEY=...
export OPENAI_API_KEY=...
export GEMINI_API_KEY=...

# 3. Comandos principais
dusk                                  # sessão interativa no diretório atual
dusk -p "Explique src/main.rs"        # modo print (executa uma vez e imprime)
dusk -c                               # continuar a última sessão nesta pasta
dusk -r                               # escolher uma sessão anterior para retomar
dusk --model openai/gpt-5.5 --thinking high
dusk --mode json -p "Liste os TODOs"  # eventos JSON por linha
dusk --mode rpc                       # JSON-RPC via stdio
```

No modo interativo, digite `/` para ver os comandos disponíveis (como `/login`, `/orchestrator`, `/model`, `/usage`, `/diff`, `/context`, `/review`).

## Principais recursos

- **Orquestrador Multi-Modelo (`/orchestrator`):** combina *Planejador / Revisor*, *Executor Principal* e *Executor Rápido* com streaming ao vivo no front-door, reuso de sessões quentes, execução paralela por ondas, checkpoint/retomada (`state.json`) e fallback automático de modelo em falhas transitórias.
- **Memória nativa híbrida:** busca híbrida local (workspace + global) com registro automático de contexto entre sessões.
- **MCP e ferramentas nativas:** integração completa com servidores MCP, ferramentas de arquivo/shell/web e subagentes isolados.
- **Compatibilidade com o ecossistema [pi](https://github.com/earendil-works/pi):** lê configurações de `~/.dusk/agent` (perfil `onx-native`) e suporta skills, prompt templates, temas e extensões.

<details>
<summary>Compilar a partir do código-fonte (opcional, para desenvolvimento)</summary>

```sh
cargo build --locked --release -p pi-coding-agent --bin dusk --features onx-native
./target/release/dusk --help
```

Mais detalhes em [Install](crates/dusk-coding-agent/docs/install.md).

</details>

## Documentation

| Page | Contents |
| --- | --- |
| [Install](crates/dusk-coding-agent/docs/install.md) | Script options, manual install, provenance check, update, and build from source |
| [Interactive commands](crates/dusk-coding-agent/docs/commands.md) | `/diff`, `/context`, `/export`, `/init`, `/review`, `/undo`, `/retry`, and prompt history |
| [CLI commands and flags](crates/dusk-coding-agent/docs/cli.md) | `dusk completion`, `dusk doctor`, `dusk sessions`, `dusk stats`, run limits, structured output, and `dusk extensions` |
| [Extension marketplace](crates/dusk-coding-agent/docs/marketplace.md) | Find, install, update, and remove native Rust extensions |
| [Providers](crates/dusk-coding-agent/docs/providers.md) | Wire protocols, logins, Cursor, Google Antigravity, `disabledProviders`, OpenRouter, and account model lists |
| [Status line](crates/dusk-coding-agent/docs/status-line.md) | The `marketplace:statusline` extension and the move from the built-in status line |
| [Terminal](crates/dusk-coding-agent/docs/terminal.md) | Themes, notifications, and the `marketplace:iterm2` extension |
| [ACP mode](crates/dusk-coding-agent/docs/acp.md) | `dusk --mode acp` for Zed and other editors |
| [ACP agents](crates/dusk-coding-agent/docs/acp-providers.md) | Kiro CLI, Amp, and ACP registry agents as providers, `/acp`, and the `acpAgents` setting |
| [Docs index](docs/INDEX.md) | Agent playbooks, parity, and the protocol notes of the subscription providers |

OpenCode Go and OpenCode Zen (`opencode`) refresh from their public model catalogs on online startup. Newly listed models with supported protocols enter the model registry automatically; requests still require the appropriate API key. Offline sessions use the last successful catalog or the bundled baseline.

For programming research, `web_search` can resolve a dependency version from `package-lock.json`, `pnpm-lock.yaml`, `Cargo.lock`, `uv.lock`, pinned `package.json` entries, or `requirements.txt` when given a `package`. Supply `version` to target a release and `prefer_domains` to prioritize official documentation or upstream hosts. Automatic search uses the local Obscura CDP service when available, with cached results and a cooldown on rate limits. If the browser is unavailable, the existing search providers remain available. Dusk opens selected pages, returns relevant excerpts with their URLs, and identifies when an opened URL carries the requested version.

Set `EXA_API_KEY` for Exa Auto or `PERPLEXITY_API_KEY` for Perplexity Search. The `auto` engine uses configured APIs and can fall back to DuckDuckGo and Bing. To search without an API key, select `duckduckgo` or `bing`. Commercial API requests use the quota of the configured key.

The default adaptive search starts with two queries and expands up to 12 when opened evidence lacks a matching version, a preferred source, or source diversity. Ask for deep research to plan 120 distinct queries. Set `max_searches` to go up to 240 or supply `related_queries` for specific hypotheses. The terminal reports actual completion and the number of excerpts read.

New sessions use the saved model and reasoning level when available. Native subagents use a compatible parent model unless their definition, tool call, or global settings select one. Set `subagentModel` to a `provider/model` identifier and `subagentThinkingLevel` to a supported reasoning level in the agent directory's `settings.json`.

Use `open_page` with a heading, an element ID, or a URL fragment to focus on a documentation section. It preserves headings, code blocks, and tables. For a long result, use the returned `nextOffset` as `offset_chars` with the same URL and section.

## Configuration

Dusk CLI reads the same files as upstream pi, so the two can use one setup. To use a different folder in place of `~/.pi/agent`, set `PI_CODING_AGENT_DIR`.

| Path | Contents |
| --- | --- |
| `~/.pi/agent/auth.json` | API keys and OAuth logins from `/login` or `dusk auth` |
| `~/.pi/agent/settings.json` | Settings. In a trusted project, `<project>/.pi/settings.json` overrides them. |
| `~/.pi/agent/models.json` | Custom providers and models |
| `~/.pi/agent/keybindings.json` | Key bindings |
| `~/.pi/agent/mcp.json`, `<project>/.pi/mcp.json` | MCP servers |
| `~/.pi/agent/{extensions,skills,prompts,themes}/` | Extensions, skills, prompt templates, and themes. `.pi/` in a project and `~/.agents/skills` also work. |
| `AGENTS.md`, `CLAUDE.md`, `SYSTEM.md`, `APPEND_SYSTEM.md` | Context files and system prompt overrides |
| `~/.pi/agent/sessions/` | Sessions as JSONL trees in the pi format |
| `~/.pi/agent/prompt-history.jsonl` | The prompts that you sent, for Up, Down, and Ctrl+R (Dusk CLI only) |

When Dusk CLI starts for the first time, it moves files from older pi layouts, as upstream pi does. For example, it moves `oauth.json` into `auth.json`.

## Differences from upstream pi

Dusk CLI ports the upstream `pi` CLI and its libraries. This section lists the differences and SDK limits.

### Runtime

- The browser page returned by Dusk after OAuth sign-in has no logo. CLI help and prompts use Dusk branding; upstream-compatible configuration and protocol identifiers are unchanged.
- On Linux, `/agentbot` configures AgentBot and controls which interactive Dusk terminal receives authorized WhatsApp `/c` requests. New sessions start OFF. Enabling a terminal transfers ownership from the previous terminal. Closing it disconnects WhatsApp, and resuming the enabled session restores it when no other terminal is active. First-time setup uses a QR code and per-number permissions. Remote requests send one completion screenshot of the terminal. Interactive local tasks send to WhatsApp only upon an explicit request. The service uses systemd and Node.js 22.13 or newer, and terminal PNG rendering uses `rsvg-convert`.
- Dusk's built-in coding-agent prompts specify English for internal reasoning and the user's language for replies.
- DeepSeek V4.1 Flash in the native session and subagents gets one recovery for repeated generation or repeated tool results. Lengthy reasoning triggers additional repetition checks. A short tool-free DeepSeek request advises the original agent on its next step. Dusk rechecks the session cost limit before the advisor and before resuming. The recovery request uses at most Low reasoning when it runs on DeepSeek. Later requests use the session's selected effort.
- `/models` opens the full picker. The native build hides the separate `openai` provider, whose models do not work with a ChatGPT login; ChatGPT models use `openai-codex`, which model lists show as `openai`, and `--model openai/<id>` selects them. OpenCode Go refreshes its chat models from the provider and marks confirmed free entries.
- Native `/login` numbers repeated credential labels within the provider and sign-in method. Press Enter on an account and use the arrows to change its priority, or click its arrows in the mouse-enabled terminal. An explicit quota error before response output or usage can switch the request to the next compatible credential. Interactive `/usage` opens a temporary account panel with the same quota meters per account. Press Esc to close it; click a failed saved login or press Enter on it to reconnect in place.
- The native slash menu shows common commands first. Typing a command prefix searches the full command catalog.

- Failed `edit` matches include up to three numbered excerpts from the target file to help the agent recover.
- New Kimi Code OAuth logins use the global `.ai` endpoints.
  - For a mainland China login, set `KIMI_CODE_OAUTH_HOST=https://auth.kimi.com`.
  - A new login stores its OAuth and API endpoints for later refreshes. Older logins without this metadata keep their mainland endpoints.
  - `KIMI_CODE_OAUTH_HOST` and `KIMI_CODE_BASE_URL`, when set, override the saved endpoints. A custom model `baseUrl` in `models.json` stays in effect.
- Kimi and Moonshot tool requests infer omitted types from enums, constants, and unambiguous schema structure.
- Extensions run on an embedded QuickJS engine, so Dusk CLI does not need Node.js. All Node built-in modules load. These include:
  - `zlib` with gzip, brotli, and zstd.
  - `async_hooks` with `AsyncLocalStorage`, and `v8` serialization.
  - The network modules `net`, `tls`, `dgram`, `dns`, `http`, `https`, and `http2`.
  - `vm` contexts with timeouts, `worker_threads`, and `cluster`. They can send socket and server handles over inter-process communication (IPC).
  - `node:sqlite` on the bundled SQLite, `node:test` with TAP and spec output, and `repl` over any streams.
  - In-process `inspector` sessions, and `wasi` with a `WebAssembly` global on the wasmi interpreter.

  The APIs that do not work throw `ERR_PI_UNSUPPORTED`. Examples are `crypto.subtle` other than `digest`, and rare `crypto` ciphers such as Camellia. `crates/dusk-js/src/unsupported.rs` lists all of them. Native npm addons cannot load on QuickJS.

  To run extensions on Node 22 or later, set `extensionRuntime` to `"node"` or `"auto"`, or use `--extension-runtime` or `PI_EXTENSION_RUNTIME`. On Node, native addons, `child_process.fork`, and V8-only modules work. If Node is missing, Dusk CLI uses QuickJS. See [Node backend](docs/agents/node-compat.md#node-backend).
- IPC handle retries use a pi-js-specific wrapper. Internal handle listeners receive an object with only `close()`. Cluster connections queued to a disconnected worker are not reclaimed. See [Extension runtime](docs/parity/GAPS.md#extension-runtime-pi-js).
- On non-Linux Unix, a concurrent child spawn can inherit an IPC socket before QuickJS marks it close-on-exec. Node closes inherited descriptors in its macOS `posix_spawn` path. See [Platform](docs/parity/GAPS.md#platform).
- In extensions, `ctx.sessionManager` reads return copies of entries, except `getEntries()` of the extension's own session. Upstream pi returns its own entry objects from all reads.
  - As in upstream pi, `getEntries()` of the extension's own session returns the same entry objects on each call, and a message entry holds the message object that the `message_end` handlers received. The `context` of `turn_end` and `agent_before_settle` holds these objects too.
  - The other reads, such as `getEntry()` and `getBranch()`, return new copies on each call. Changes to returned entries do not change the session.
- The extension SDK still has gaps in child sessions, resource loading, and model runtimes.
  - A `DefaultResourceLoader` with extensions serves one child session for each `reload()`. Its factories run in the caller's extension host.
  - `SettingsManager` supports custom storage and queued writes, with limits on JSON values and live object references.

  See [Extension module exports](docs/parity/GAPS.md#extension-module-exports) for the remaining differences.
- `pi.registerProvider(provider)` with an upstream `Provider` object, which has `getModels()` and no string `api`, registers nothing and reports a `register_provider` error. Use `pi.registerProvider(name, { api, baseUrl, models, streamSimple })`. An object with `id` and a string `api` registers as that config. See [Extension module exports](docs/parity/GAPS.md#extension-module-exports).
- The providers that extensions get from `@earendil-works/pi-ai/providers/all` stream, classify, generate images, and resolve auth in Rust. Their API key login asks for one key, including for Amazon Bedrock, Google Vertex AI, and Cloudflare. See [Extension module exports](docs/parity/GAPS.md#extension-module-exports).
- When you quit the interactive mode, Dusk CLI waits at most 3 seconds for the running turn and the `session_shutdown` handlers, then exits. Upstream Dusk CLI waits until they finish.
- An abort finishes in less than a second. Upstream Dusk CLI waits for every tool and handler.
  - The running tools and the extension handlers of the run's last events share 400 ms. Slow handlers keep running without blocking.
  - RPC `abort` answers within 1.5 s.
  - A prompt sent while a run aborts starts after the run ends. Upstream pi rejects it.
  - Extension prompts that were waiting to start do not run. Upstream pi starts them.

  See [RPC mode](crates/dusk-coding-agent/docs/rpc.md#abort).
- `grep` and `find` use the Rust `ignore` crate, so Dusk CLI does not download `rg` or `fd`.
- The version check and `dusk update --self` use the releases of this repository.
- The generated `system` theme paints the selection, the user's message box, borders, and links green, and emphasis (bold markdown) dark green. Upstream takes those four tokens from the terminal palette's blue and leaves emphasis to the terminal's bold attribute, which most palettes draw bright white. Only the hue of the solved colors changes, so contrast is unchanged, and every theme file, including `dark` and `nord`, keeps its own colors.
- The native build records crashes locally. The non-native build provides `/bug` for report upload, GitHub issue preparation, and zip export.
- Word movement in Chinese, Japanese, Korean (CJK), and Thai text uses ICU4X dictionaries, so some word boundaries differ from `Intl.Segmenter` in Node.
- `pi-env` looks for remote daemons in a `pi-env-daemons` folder next to the `dusk` program. Each release has a `pi-env-daemons-<tag>.tar.gz` archive with the daemons for Linux, Android (Termux), macOS, and Windows on x86-64 and arm64. Extract this archive in the folder that contains `pi`.
- `dusk experimental` and its commands `server`, `client`, `durable`, and `vacation` need `PI_EXPERIMENTAL=1`, as in upstream pi. `server` and `client` use Unix sockets. On Windows, they show a message that they need Unix. Upstream pi also has no Windows transport.
- When a local shell command exits, pi-durable stops waiting for output as upstream does: 100 ms after the exit, or 100 ms after the last chunk that follows the exit. Then:
  - It delivers the queued chunks and any chunk that the readers finish reading before they observe the stop signal.
  - On Unix, it also takes at most 64 KiB more per stream, if that data is readable without waiting.
  - On Windows, it starts no further read.

  See [Platform](docs/parity/GAPS.md#platform).
- When you clear the message queue, Dusk removes only your queued messages. Upstream pi drops queued extension messages with the queue.
  - Esc while the agent works, the dequeue key, and the RPC `clear_queue` command clear the queue.
  - Queued extension messages, such as subagent or background task results, stay queued.
  - When a run is aborted, queued extension messages join the conversation without starting a turn, so the agent sees them with your next prompt.
  - A message that an extension sends with `triggerTurn` while the run is ending continues that run. Upstream pi leaves that message queued until the next prompt.
- In a linked git worktree, Dusk reads the project files that the worktree lacks from the main checkout. Upstream pi reads only the worktree.
  - Files: `.pi/settings.json`, `.pi/mcp.json`, `.pi/SYSTEM.md`, and `.pi/APPEND_SYSTEM.md`.
  - Folders: `.pi/skills`, `.pi/prompts`, `.pi/extensions`, and `.pi/themes`.
  - The worktree's own copy wins.
  - Project packages and relative entries resolve from the folder of the settings file that applies.
  - A trust decision for the main checkout covers its worktrees, unless the worktree folder has its own.

  See [Settings](crates/dusk-coding-agent/docs/settings.md#git-worktrees).
- Extension and login `select` menus show at most 10 options, with a `(n/total)` counter, so the selected option stays visible. Short terminals show fewer options. Upstream pi shows all options.

### Additions

| Addition | Upstream pi | Docs |
| --- | --- | --- |
| The slash commands `/diff`, `/init`, `/review`, `/context`, `/undo`, and `/retry` | Has none of them. Shows context use only in the footer. | [Interactive commands](crates/dusk-coding-agent/docs/commands.md) |
| Markdown export: `/export notes.md` and `dusk --export session.jsonl notes.md` | Exports only HTML and JSONL | [Export](crates/dusk-coding-agent/docs/commands.md#export) |
| Prompt history across sessions, with the Ctrl+R search and the `promptHistory` settings | Keeps prompt history only while the process runs | [Prompt history](crates/dusk-coding-agent/docs/commands.md#prompt-history) |
| Alt+Down (Alt+S on Windows, `app.message.sendNow`) sends the queued follow-ups after the current turn. It moves them to the steering queue. | Can only edit the queue or abort the turn | [Interactive commands](crates/dusk-coding-agent/docs/commands.md) |
| Ctrl+Enter (`app.message.interrupt`) stops the agent, also during a long tool call, and sends the queued messages and the editor text as one prompt | Needs Esc, which moves the queue to the editor, and then Enter | [Interactive commands](crates/dusk-coding-agent/docs/commands.md) |
| Esc clears the input draft when the agent is idle. Undo restores the draft. | | |
| Submitted slash commands join prompts and shell commands in the Up and Down history | | |
| `dusk completion` and `dusk doctor` | Has neither command | [CLI](crates/dusk-coding-agent/docs/cli.md) |
| `dusk sessions` and `dusk stats` | Lists and deletes sessions only in its session picker (`pi -r` and `/resume`). Shows usage only for the current session (`/session`). | [Sessions](crates/dusk-coding-agent/docs/cli.md#sessions) |
| `dusk extensions` lists, installs, removes, enables, and disables extensions through the package and resource settings | | [Extensions](crates/dusk-coding-agent/docs/cli.md#extensions) |
| `marketplace:` package sources, `dusk extensions search`, and `dusk extensions info`, which use signed indexes and checksummed native binaries | Has no Rust extension marketplace | [Marketplace](crates/dusk-coding-agent/docs/marketplace.md) |
| The `/extensions` browser searches, installs, updates, removes, enables, and disables extensions, then offers a reload | Has no `/extensions` command | [/extensions](crates/dusk-coding-agent/docs/commands.md#extensions) |
| Run limits (`--max-turns`, `--max-cost`) and structured output (`--output-schema`, `--output-retries`) | | [Run limits](crates/dusk-coding-agent/docs/cli.md#run-limits) |
| `dusk --mode acp`, with several sessions per connection and the client's stdio and HTTP MCP servers | Needs the separate pi-acp adapter. pi-acp accepts no HTTP MCP servers, keeps one session per connection, rejects a prompt while pi runs on its own, and ends failed turns with `end_turn`. | [ACP mode](crates/dusk-coding-agent/docs/acp.md) |
| RPC and ACP modes run `/usage`, `/context`, `/extensions`, `/fast`, and `/reload` without a model call. RPC mode also runs `/session`, `/changelog`, `/export`, and `/name`. | Sends these prompts to the model in RPC mode | [RPC mode](crates/dusk-coding-agent/docs/rpc.md) |
| Account model lists for OpenAI Codex, Anthropic, GitHub Copilot, OpenAI, xAI, Google, and Cursor | Limits only OpenRouter | [Account model lists](crates/dusk-coding-agent/docs/providers.md#account-model-lists) |
| Claude Mythos 5.2 (`claude-mythos-5-2`) is in the `anthropic` catalog with the settings and prices of Claude Fable 5.2. pi removes it for an account whose model list does not name it. | Has no Mythos 5.2 model | [Account model lists](crates/dusk-coding-agent/docs/providers.md#account-model-lists) |
| `/usage`, `dusk usage`, and the native extension method `usage.get` can show subscription limits for ChatGPT (Codex), OpenCode Go, Claude, Cursor, SuperGrok (`xai`, with Grok Build), and Google Antigravity | Has no usage report | [Subscription usage limits](docs/providers/usage.md) |
| Fast mode for models that have one: `/fast`, `--fast`, the `fastMode` setting, the ACP **Fast mode** option, and RPC `set_fast_mode` | Has no fast mode | [Fast mode](crates/dusk-coding-agent/docs/providers.md#fast-mode-dusk-cli-extension) |
| The subscription providers `cursor` and `google-antigravity` | Has none of them | [Subscription providers](crates/dusk-coding-agent/docs/providers.md#cursor-and-google-antigravity-dusk-cli-extension) |
| ACP agents as providers: Kiro CLI (V3), Amp, and the agents of the ACP registry run over stdio with their own tools. `/acp` installs and manages them. | Has no ACP client | [ACP agents](crates/dusk-coding-agent/docs/acp-providers.md) |
| The global `disabledProviders` setting hides providers from model selection and keeps their credentials. The TUI `/settings` menu has a **Disabled providers** list. | | [Disable providers](crates/dusk-coding-agent/docs/providers.md#disable-providers) |
| The global `rememberLastModel` setting (on by default) saves each model you switch to as the default | Saves the default model only with the selector's set-as-default key | [Remember the last model](crates/dusk-coding-agent/docs/providers.md#remember-the-last-model-dusk-cli-extension) |
| `/settings` items for the `retry.*` and `retry.provider.*` values | Sets these values only in `settings.json` | [Retry settings](crates/dusk-coding-agent/docs/providers.md#retry-settings) |
| Local workspace research memory and symbol lookup, enabled by default and controlled by **Memory** in `/settings` | Has no built-in equivalent | [Memory](crates/dusk-coding-agent/docs/settings.md#memory) |
| `listOverflow` and **List overflow** in `/settings`: truncate, wrap, or scroll long list rows; `PI_REDUCED_MOTION=1` disables scrolling | Truncates list rows | [List overflow](crates/dusk-coding-agent/docs/settings.md#list-overflow) |
| A terminal notification when a run takes 10 seconds or more | Has this only as the example extension `notify.ts` | [Notifications](crates/dusk-coding-agent/docs/terminal.md#notifications) |
| The status line and `/statusline`, as the `marketplace:statusline` extension | Changes the footer only through extensions | [Status line](crates/dusk-coding-agent/docs/status-line.md) |
| More harness themes | | [Themes](crates/dusk-coding-agent/docs/terminal.md#themes) |
| The iTerm2 integration and `/terminal-setup`, as the `marketplace:iterm2` extension | | [iTerm2 integration](crates/dusk-coding-agent/docs/terminal.md#iterm2-integration) |
| The extension UI call `ctx.ui.writeTerminal(data, { tmuxPassthrough })` writes raw bytes to the terminal | Has no such call | |
| Footer data of `ctx.ui.setFooter` also has `getSessionStats()` (`input`, `output`, `cacheRead`, `cacheWrite`, `cost`, `contextTokens`, `contextWindow`, `contextPercent`) and `getRunState()` (`idle`, `working`, `blocked`, `done`, or `error`) | Has neither | |
| Native extensions: a package lists programs in `package.json` `pi.native`, and Dusk runs each one as an extension over a JSON-RPC protocol on stdio | Loads only TypeScript and JavaScript extensions | [Native extension protocol](docs/extensions/native-protocol.md) |
| Extensions call tools of the session's MCP servers outside a tool call, for example from a hook: `pi.callMcpTool(server, tool, args)` and the native method `mcp.callTool` | Has no MCP tool calls for extensions | [mcp.callTool](docs/extensions/native-protocol.md#mcp) |
| Extension events for hook runners: `instructions_loaded`, `prompt_expansion`, `notification`, `tool_call_blocked`, `cwd_changed`, and `before_provider_auth`. `session_start` handlers can call `ctx.switchSession()`. | Has none of these events. Only command contexts have `switchSession`. | [Dusk CLI events](docs/extensions/native-protocol.md#dusk-cli-events) |
| A `session_before_compact` result can set `customInstructions` for that compaction. The text replaces the instructions of the event, so a handler that keeps them adds its text to `event.customInstructions`. | Reads only `cancel` and `compaction` | [Events](docs/extensions/native-protocol.md#events) |
| Native extensions draw the rows of tools without renderers, such as the built-in tools (`toolRenderers`). They can also animate a spinner inside drawn rows, refresh rows on a timer, read the TUI theme, and set the working indicator. | | [Renderers](docs/extensions/native-protocol.md#renderers) |
| `ctx.ui.setChatStyle` (`ui.setChatStyle`) puts prefixes before user and assistant messages, collapses finished thinking, and rounds the editor. It also sets the editor border color and the prompt layout (`frame`, `caret`, or `harbor`). | | [Chat style](docs/extensions/native-protocol.md#ui) |
| An expanded tool row can show an extension's view of the result (`pi.registerToolResultExpander`, native `toolResultExpander`), for example the full text behind a shortened result | Has no expander for other tools' results | [Renderers](docs/extensions/native-protocol.md#renderers) |
| Native extensions write their own top-level settings key in the global or a trusted project `settings.json` with `settings.set`. Dusk refuses its own setting keys. | Extensions have no settings write | [settings.set](docs/extensions/native-protocol.md#settings) |
| `pi.registerProvider` takes `oauth: { builtin: "<provider id>", name? }`: the provider logs in and refreshes with a login flow of pi, and stores the credential under its own id | Reuses a flow only through an imported OAuth object | [provider.register](docs/extensions/native-protocol.md#providers) |
| Extension widgets above and below the editor share a budget of a third of the terminal rows. Over the budget, each widget shows its first line. | Caps only text widgets, at 10 lines each | [/widgets](crates/dusk-coding-agent/docs/commands.md#widgets) |
| MCP servers with `"lifecycle": "lazy"` in `mcp.json` connect on first use. A saved tool list makes their tools known before they connect. The first generic prompt waits up to 120 ms for direct tools, and a prompt naming a direct server gives that server more time. | Connects every enabled server when the session starts | [MCP server lifecycle](crates/dusk-coding-agent/docs/mcp.md) |
| MCP elicitation: servers can ask the user for form data or to open a URL. The extension events `mcp_elicitation` and `mcp_elicitation_result` can answer a request or change the answer of the user. | Has no MCP elicitation | [MCP elicitation events](docs/extensions/native-protocol.md#mcp-elicitation-events) |
| Native work memory recalls related activity from previous sessions and saves dated notes locally without an MCP server. | Has no native work memory | [Memory](crates/dusk-coding-agent/docs/settings.md#memory) |
| The extension event `message_display` replaces the text of an assistant message on the screen in the TUI. The session and the model context keep the original text. | Has no display-only event. `registerMarkdownTransformer` changes the Markdown at each render. | [Events](docs/extensions/native-protocol.md#events) |
| `@skill:name` mentions expand a skill anywhere in a prompt, and `@` completion offers skills next to file paths | Expands skills only from a leading `/skill:name` command | [Skill mentions](crates/dusk-coding-agent/docs/commands.md#skill-mentions) |
| Deferred context: the `contextExposure` setting and the skill frontmatter `exposure: deferred` keep skills and extension context entries, such as agent configs, out of the system prompt. `tool_search` finds them. | Lists every skill in the system prompt. Only tools can be deferred. | [Deferred context](crates/dusk-coding-agent/docs/deferred-context.md) |
| A choice of extension engine: the `extensionRuntime` setting, `--extension-runtime`, and `PI_EXTENSION_RUNTIME` (`quickjs`, `node`, or `auto`) | Always runs extensions on Node | [Extension runtime](crates/dusk-coding-agent/docs/cli.md#extension-runtime) |

### Bug fixes that are open upstream

The numbers are upstream issue numbers.

- If you remove a tool from the first tool list, later Anthropic requests do not fail (upstream issue 11376).
- On Bedrock, `strict: "prefer"` tools change to non-strict when the strict tools have more than 16 optional parameters (11416).
- `modelOverrides` in `models.json` also apply to classifier and image models: `name`, `input`, `inputLimits`, and `cost`. For classifiers, `contextWindow` and `compat` also apply (11223).
- The editor removes escape sequences from pasted text. If the end marker of a paste does not arrive, the paste ends after 10 seconds without input or at 16 MiB. Then Ctrl+C works again (11383).
- MCP HTTP replies that are plain JSON obey `maxMessageBytes` (11335).
- A code mode script can declare its own top-level `tools` or `console` (11226).
- Branch summaries from `/tree` use the selected thinking level (11444). If you resume a session after `/tree`, pi restores the thinking level that you used last (11451).
- pi removes mouse reports and other escape sequences with private parameters, such as `ESC[<35;59;1M`, from tool output (11377).
- In `dusk -p`, a prompt that an extension command sends with `sendUserMessage` runs before Dusk exits (11238).
- An unpinned `-e npm:` package updates when npm has a newer version (11375).
- `pi.exec` keeps a maximum of 16 MiB of output from a command. It stops the command when the output gets to that limit (11360).
- `pi-env` watches a directory again after the kernel drops the watch and the directory keeps its inode (11342).

## Crates

| Crate | Contents |
| --- | --- |
| [`pi-ai`](crates/dusk-ai) | Message types (JSON-compatible with pi), streaming events, providers, OAuth, the model registry, and catalogs |
| [`pi-agent`](crates/dusk-agent) | The agent loop, tool argument validation, and the stateful `Agent` |
| [`pi-tui`](crates/dusk-tui) | The terminal UI library: differential rendering, editor, markdown, images, and components |
| [`pi-mcp`](crates/dusk-mcp) | The MCP client (stdio and HTTP, OAuth) and server manager |
| [`pi-codemode`](crates/dusk-codemode) | Codemode: a sandboxed JavaScript runtime in which the model writes scripts that call tools |
| [`pi-js`](crates/dusk-js) | Embedded QuickJS with Node-style modules and TypeScript, for dusk extensions |
| [`pi-coding-agent`](crates/dusk-coding-agent) | Tools, sessions, compaction, resources, extensions, the interactive TUI, the print, JSON, RPC, and ACP modes, and the `dusk` CLI |
| [`pi-chord`](crates/dusk-chord) | Chord: an application composition runtime for services, replicated state, RPC, and plugins |
| [`pi-telemetry`](crates/dusk-telemetry) | Vendor-neutral telemetry contracts and typed schema utilities |
| [`pi-schema`](crates/dusk-schema) | TypeBox-compatible JSON Schema checks, defaults, and value cleanup, for pi-ai and pi-chord |
| [`pi-embedded`](crates/dusk-embedded) | In-process dusk sessions for native and Rust applications, with a C ABI (`include/pi_embedded.h`) |
| [`pi-protocol`](crates/dusk-protocol), [`pi-client`](crates/dusk-client), [`pi-server`](crates/dusk-server) | The CBOR wire protocol, its client, and its server over Unix sockets |
| [`pi-durable`](crates/dusk-durable) | Pi Durable: durable sessions on memory, SQLite, or JSONL storage, the harness, and its coding tools |
| [`pi-env`](crates/dusk-env), [`pi-env-daemon`](crates/dusk-env-daemon) | Remote execution environments for Pi Durable over SSH, and the `pi-env` daemon that runs on the remote machine |
| [`pi-evals`](crates/dusk-evals) | Behavioral evals for the coding agent: host evals and a documentation-lift comparison in Docker (not published) |

## Development

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The tests use the `faux` provider and local mock HTTP servers. They do not need API keys or network access.

## Releases

Versions obey [Semantic Versioning](https://semver.org/). The commit messages set the next version, as in [Conventional Commits](https://www.conventionalcommits.org/):

| Commit | Release |
| --- | --- |
| `fix:`, `perf:`, `revert:` | patch |
| `feat:` | minor (patch before 1.0) |
| `feat!:`, `fix!:`, or a `BREAKING CHANGE:` footer | major (minor before 1.0) |
| `docs:`, `chore:`, `ci:`, `test:`, `refactor:`, `style:`, `build:` | none |

After continuous integration (CI) passes on `main`, the Release workflow runs `cargo xtask plan`. If a release is necessary, the workflow does these steps:

1. It increases the workspace version.
2. It adds the new section at the top of `CHANGELOG.md`.
3. It commits `chore(release): vX.Y.Z` and adds the tag `vX.Y.Z`.
4. It builds the prebuilt binaries on a Windows + Linux matrix (`x86_64-pc-windows-msvc`,
   `x86_64-unknown-linux-musl`, `x86_64-unknown-linux-gnu`, `aarch64`, `armv7`, and macOS), plus the
   pi-env daemons. Every archive is named `dusk-<tag>-<target>` (`.zip` on Windows, `.tar.gz`
   elsewhere), which is what `install.sh`, `install.ps1` and `dusk update --self` expect.
5. It publishes the GitHub release with those archives, `SHA256SUMS`, the npm tarball, and build
   provenance attestations.

Other ways to start the workflow:

- Push a `vX.Y.Z` tag that matches `Cargo.toml`. The workflow releases that version.
- Push a `vX.Y.Z-rc.1` tag. The workflow publishes a pre-release.
- Run the workflow manually with `dry_run`. The workflow builds all targets and does not release.
- Run the workflow manually with `bump` set to `patch`, `minor`, or `major`, and with `dry_run` off. The workflow releases when the commits do not need a release.

```sh
cargo xtask plan                 # next version and release decision
cargo xtask prepare 0.2.0        # set the version and update CHANGELOG.md
cargo xtask notes 0.2.0          # print release notes
```

## License

MIT. Dusk CLI is based on [pi](https://github.com/earendil-works/pi) by Mario Zechner. See [LICENSE](LICENSE).

These parts come from other projects. Each release archive includes their license notices.

| Part | Source | License file |
| --- | --- | --- |
| ACP mode | [pi-acp](https://github.com/svkozak/pi-acp) by Sergii Kozak | [`LICENSE-pi-acp`](crates/dusk-coding-agent/src/acp/LICENSE-pi-acp) |
| Some JavaScript modules of the extension runtime | [Node.js](https://github.com/nodejs/node) | [`LICENSE-node`](crates/dusk-js/src/js/LICENSE-node) |
| JSON syntax diagnostics in the extension runtime | [V8](https://github.com/nodejs/node/tree/v22.12.0/deps/v8) | [`LICENSE-v8`](crates/dusk-js/src/js/LICENSE-v8) |
| MCP OAuth code, ported from upstream pi | [MCP TypeScript SDK](https://github.com/modelcontextprotocol/typescript-sdk) | [`LICENSE-mcp-typescript-sdk`](crates/dusk-mcp/src/oauth/LICENSE-mcp-typescript-sdk) |
| Warning colors of `loadProjectContextFiles` in the extension SDK | [chalk](https://github.com/chalk/chalk) 6.0.0 by Sindre Sorhus | [`LICENSE-chalk`](crates/dusk-coding-agent/src/extensions/js/LICENSE-chalk) |
| Settings JSON error messages | [V8](https://github.com/v8/v8), BSD 3-Clause | [`LICENSE-v8-settings`](crates/dusk-coding-agent/src/settings/LICENSE-v8) |
| Edit diffs and the word highlights of the diff view | [jsdiff](https://github.com/kpdecker/jsdiff) 8.0.4 by Kevin Decker, BSD 3-Clause | [`LICENSE-jsdiff`](crates/dusk-diff/LICENSE-jsdiff) |
| File locks and exit cleanup for `ProjectTrustStore` | [proper-lockfile](https://github.com/moxystudio/node-proper-lockfile) 4.1.2 and [signal-exit](https://github.com/tapjs/signal-exit) 3.0.7 | [`LICENSE-proper-lockfile`](crates/dusk-coding-agent/src/extensions/js/LICENSE-proper-lockfile), [`LICENSE-signal-exit`](crates/dusk-coding-agent/src/extensions/js/LICENSE-signal-exit) |

The release archives also include `THIRD-PARTY-LICENSES.md` with the licenses of the third-party Rust crates in the binaries. The Release workflow writes it with [cargo-about](https://github.com/EmbarkStudios/cargo-about) from `about.toml` and `about.hbs`.

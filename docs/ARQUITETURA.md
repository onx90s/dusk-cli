# Arquitetura do Dusk CLI — mapa completo

Mapa arquitetural do repositório (v0.12.26), mantido em sincronia com o workspace e validado por `cargo xtask docs-check`.

Este é o mapa de "como tudo funciona": por onde o processo entra, quem monta o quê, o caminho de um prompt até a resposta, onde cada estado é gravado e onde tocar para mudar cada comportamento. Nomes de tipos, flags e arquivos aparecem como no código; a prosa está em português.

---

## 1. O que é o Dusk

- **Produto**: `dusk`, uma CLI de coding agent interativa com modos headless (texto, JSON, RPC, ACP).
- **Origem**: porte em Rust do [earendil-works/pi](https://github.com/earendil-works/pi) (TypeScript), sobre o fork MIT `yannelli/pi-rust`. O binário e a documentação usam **Dusk**; bibliotecas, variáveis de ambiente, caminhos e protocolo continuam com nomes `pi` por compatibilidade.
- **Código**: workspace com **21 membros**, sendo `dusk-coding-agent` o único crate de aplicação (~181 mil linhas de Rust em `src/`) e os demais bibliotecas ou binários/ferramentas auxiliares.
- **Binário**: `pi-coding-agent` produz o executável `dusk` (`crates/dusk-coding-agent/src/main.rs`).
- **Regra de nomes**: diretório `crates/dusk-*`, biblioteca `pi-*` (e crates novos `dusk-diff`, `dusk-memory` já com nome `dusk-*`).

O que o Dusk acrescenta ao upstream está catalogado no [README](../README.md#additions) e no [allowlist de paridade](parity/allowlist.json). Em resumo: `web_search`/`open_page` nativos, [memória nativa de workspace](MEMORIA-NATIVA.md) (`dusk-memory`, CLI `dusk memory` e tool `memory`), subagentes, `/goal` e `/swarm` no perfil nativo, sandbox opcional via `bwrap` no Linux (`bashSandbox`), ACP mode + cliente ACP (`acp_client/`), `/diff`, `/review`, `/undo`, `/retry`, `/context`, entrada de voz opcional (`voice`), suporte a servidor local (`llama/`), marketplace de extensões, `dusk doctor|sessions|stats|usage|completion`, run limits, output schema, fast mode e provedores Cursor/Antigravity.

---

## 2. Camadas e crates

```
pi-coding-agent  (bin dusk)
  ├─► dusk-diff        (diff minimalista sem dependências)
  ├─► dusk-memory      (SQLite FTS5 + busca vetorial zero-alloc + retenção)
  ├─► pi-agent ──► pi-ai ──► pi-schema, pi-telemetry
  ├─► pi-tui
  ├─► pi-mcp
  ├─► pi-codemode
  ├─► [feature extensions-js] pi-js  ◄── feature "js" ── pi-chord
  ├─► [feature voice]         cpal, sherpa-onnx
  └─► [feature experimental]  stack experimental
        pi-chord ────► pi-schema, pi-telemetry, [pi-js]
        pi-durable ──► dusk-diff, pi-chord, pi-agent, pi-ai, pi-codemode
        pi-server ───► pi-protocol, pi-chord
        pi-client ───► pi-protocol, pi-chord
        pi-protocol ─► pi-chord
```

No build nativo enxuto (`--no-default-features --features onx-native`), o binário `dusk` linka apenas **7 crates do workspace** (`dusk-diff`, `dusk-memory`, `pi-agent`, `pi-ai`, `pi-codemode`, `pi-mcp`, `pi-tui`), removendo `pi-js` (QuickJS/oxc/Node) e todo o stack `experimental`.

Fora do caminho do CLI: `pi-env` (execução remota via SSH, sem dependente), `pi-env-daemon` (binário `pi-env`, artefato de release separado), `pi-embedded` (sessões in-process + ABI C), `pi-evals` (QA, depende de `pi-coding-agent` no sentido inverso) e o runtime `host2`/chord2 do `pi-chord` (só testes próprios).

| Crate | Lib | Responsabilidade | Está no `dusk`? |
|---|---|---|---|
| `dusk-coding-agent` | `pi_coding_agent` | CLI, sessões, ferramentas, extensões, TUI, modos, recursos | é o binário |
| `dusk-diff` | `dusk_diff` | algoritmo de diff sem dependências (`edit_diff` e renderers) | sim (sempre) |
| `dusk-memory` | `dusk_memory` | memória nativa SQLite (FTS5 + vetores + retenção de auto-notas) | sim (sempre) |
| `dusk-agent` | `pi_agent` | loop do agente, streaming de turno, execução/validação de tools, eventos | sim |
| `dusk-ai` | `pi_ai` | tipos de mensagem, streaming, 13 protocolos de wire, auth/OAuth, catálogo de modelos | sim |
| `dusk-tui` | `pi_tui` | componentes, render diferencial, editor, markdown, imagens, teclado, loop de UI | sim |
| `dusk-mcp` | `pi_mcp` | cliente MCP (stdio/HTTP), OAuth, cache de tools | sim |
| `dusk-codemode` | `pi_codemode` | sandbox de scripts JS que chamam tools | sim |
| `dusk-schema` | `pi_schema` | JSON Schema compatível com TypeBox | indireto (via `pi-ai`) |
| `dusk-js` | `pi_js` | QuickJS embutido + módulos Node + TypeScript; backend Node opcional | feature `extensions-js` |
| `dusk-chord` | `pi_chord` | facets, serviços, estado replicado, RPC, plugins | feature `experimental` |
| `dusk-durable` | `pi_durable` | sessões duráveis (SQLite/JSONL/memória), harness, tools de código | feature `experimental` |
| `dusk-server` | `pi_server` | servidor local de sessões duráveis | feature `experimental` |
| `dusk-client` | `pi_client` | cliente do protocolo remoto + transporte Unix | feature `experimental` |
| `dusk-protocol` | `pi_protocol` | envelopes CBOR e framing (protocolo 8) | feature `experimental` |
| `dusk-telemetry` | `pi_telemetry` | contratos de span/métrica | indireto |
| `dusk-env` | `pi_env` | `ExecutionEnv` remoto via SSH e daemon | não |
| `dusk-env-daemon` | bin `pi-env` | daemon do ambiente remoto | não |
| `dusk-embedded` | `pi_embedded` | sessões in-process com ABI C | não |
| `dusk-evals` | `pi_evals` | evals comportamentais | não |
| `xtask` | — | release, catálogo de modelos, paridade, vendor de JS, `docs-check` | ferramenta |

---

## 3. Entrada do processo

### 3.1 `main()` (`crates/dusk-coding-agent/src/main.rs`)

1. `install_broken_pipe_guard()`: instala um hook de pânico que, num "broken pipe" (stdout fechado), restaura o terminal e sai com 0 em vez de imprimir stack trace.
2. `pi_js::runner::child_main()`: compilado apenas com a feature `extensions-js` (e desligado em `onx-native`); se o processo foi reexecutado por `child_process.fork` de uma extensão (`PI_JS_FORK`), age como `node` e executa o script antes do parse de argumentos.
3. `--version`/`-v` de uma palavra só responde direto no build `onx-native`.
4. Cria uma thread "main" com **8 MiB** de pilha (o padrão do Windows é 1 MiB e futures de debug estouram) e nela um runtime Tokio multi-thread, também com 8 MiB por worker (`onx-native` limita a 2 workers). O trabalho real roda em `run()`.
5. Alocador global `mimalloc` (devolve memória ao SO; evita heaps de 64 MiB do glibc ficarem residentes).
6. Ao sair, `pi_tui::restore_terminals_on_exit()` restaura modos de terminal antes de `process::exit` — `exit` não roda destrutores.
7. Se a thread driver entrar em pânico, o processo termina com **101**.

### 3.2 `run()` e `start()`

`run()` tem dois atalhos antes do CLI normal (compilados apenas com a feature `experimental`):

- `experimental::process::run_internal_process_from_env`: reexecução interna com papel (`server`, `session-worker`, ...), usada pela camada remota.
- `experimental::entry::run_experimental_entry`: `dusk experimental ...`, só com `PI_EXPERIMENTAL=1`.

Depois, `start()` executa os subcomandos **antes** de interpretar os argumentos como prompt. A ordem é significativa: cada um pode consumir o argv e encerrar o processo.

| # | Etapa | Consome | Onde |
|---|---|---|---|
| 1 | `dusk completion bash\|zsh\|fish\|powershell` | argv | `completion/` |
| 2 | contexto de crash + `prepare_process` | — | `startup.rs`, `diagnostics/` |
| 3 | `dusk auth ...` | argv | `auth_cli.rs` |
| 4 | `dusk usage [provider]` | argv | `usage_cli.rs` |
| 5 | `dusk doctor` | argv | `doctor/` |
| 6 | `dusk sessions ...`, `dusk stats ...` | argv | `sessions_cli/` |
| 7 | `dusk memory ...` | argv | `memory_cli.rs` |
| 8 | settings de bootstrap (`SettingsManager::create`) + HTTP | — | `settings/`, `agent_session/auth.rs` |
| 9 | `dusk install/remove/update` e `dusk extensions ...` | argv | `packages/` |
| 10 | `dusk config` | argv | `packages/config_cmd.rs` |
| 11 | `dusk mcp add\|remove\|list\|login\|logout` | argv | `mcp_cli.rs` |
| 12 | `parse_args` | argv | `cli.rs` |
| 13 | `--version` | Args | `main.rs` |
| 14 | restrição `onx-native` a extensões externas | Args | `main.rs` |
| 15 | `--export <sessão> [saída.md]` | Args | `export/` |
| 16 | `--terminal-login` (ACP Terminal Auth) | Args | `main.rs` |
| 17 | escolha do modo + `take_over_stdout` | Args + tty | `main.rs` |
| 18 | validação de `--fork`/`--session-id` | Args | `main.rs` |
| 19 | migrações de layout/credenciais | cwd/agent dir | `migrations.rs` |
| 20 | `--help` (com flags de extensões) | Args | `cli_help.rs`, `app.rs` |
| 21 | `--list-models [busca]` | Args | `main.rs` |
| 22 | `--output-schema` (só print) | Args | `output_schema/` |
| 23 | `--mode acp` | Args | `acp/` |
| 24 | first-time setup (interativo) | settings | `startup_dialogs.rs` |
| 25 | `--use-theme`, benchmark de startup | Args | `main.rs` |
| 26 | confiança no projeto (UI ou headless) | cwd | `interactive/startup_ui.rs`, `app.rs` |
| 27 | criação do `SessionManager` | Args + settings | `main.rs` (`create_session_manager`) |
| 28 | `AgentSessionRuntime` | AppOptions | `app.rs` |
| 29 | stdin piped + `@arquivos` + mensagens | stdin/Args | `files.rs` |
| 30 | despacho para o modo | Args | `interactive`/`print_mode`/`rpc` |

Detalhes do passo 17: `app_mode` decide `Rpc`/`Json` por `--mode`, senão `Print` quando `-p`, stdin ou stdout não é TTY, senão `Interactive`. `--mode acp` é tratado à parte e não passa por `app_mode`.

Detalhes do passo 27: `--no-session` cria sessão só em memória; `--fork` cria uma nova sessão a partir de outra; `--session` aceita caminho ou id (parcial ou completo); `--resume` abre o seletor de sessões; `--continue` pega a mais recente do cwd; `--session-id` abre ou cria com id exato. Sessão de outro diretório pede confirmação para fork no modo interativo e falha nos demais. Sessão cujo cwd desapareceu pergunta (interativo) ou erra.

### 3.3 Códigos de saída

| Código | Significado |
|---|---|
| 0 | sucesso |
| 1 | erro de execução, resposta com `stopReason` de erro/abort, diagnóstico fatal |
| 3 | run limit (`--max-turns`/`--max-cost`) parou o run |
| 4 | `--output-schema` não validou após as retentativas |
| 101 | pânico na thread driver |

---

## 4. Montagem do runtime

`app.rs` traduz `Args` em `AppOptions` e constrói uma **fábrica** de sessões; cada sessão nova (startup, `/new`, `/resume`, fork, import, subagente) passa pela mesma fábrica.

```
Args ──► AppOptions ──► runtime_factory(options) ──┐
                                                   │ RuntimeTarget { cwd, agent_dir, session_manager, reason }
                                                   ▼
                              create_runtime_parts(target)
                                 1. TrustCache::project_trusted(cwd)
                                 2. create_agent_session_services(...)
                                      settings, ModelRuntime, credenciais, ResourceLoader
                                 3. extensions::load(...)  → ExtensionRunner + tools/comandos
                                 4. apply_flags / claim_run_limit_flags / claim_output_schema
                                 5. virtual models + refreshes offline
                                 6. setup::choose_cli_model(--provider/--model/--thinking/--models)
                                 7. --api-key no provider escolhido
                                 8. create_agent_session(...)
                                                   │
                                                   ▼
                                        RuntimeParts { session, diagnostics, model_fallback_message }
```

`AgentSessionRuntime` (`agent_session/runtime.rs`) mantém:

- `current`: a sessão ativa (`Arc<AgentSession>`) e o listener de atividade;
- `background`: sessões retidas quando o multi-sessão está ligado (`/multi-session`), podendo continuar um turno enquanto outra sessão está na frente;
- `factory`: reaproveitada em `switch_session`, `new_session`, `fork`, `clone_session`, `import_from_jsonl`;
- `operation`: mutex assíncrono que serializa trocas de sessão.

Cadeia de posse:

```
AgentSessionRuntime
 └── AgentSession (agent_session/mod.rs)
      ├── Agent (pi-agent)         estado da conversa + loop + fila
      ├── SessionManager           arquivo JSONL, branch, leaf
      ├── AgentSessionServices     settings, ModelRuntime, ResourceLoader, credenciais
      ├── ExtensionRunner          host JS/Node + registry de extensões
      ├── BuiltinState             codemode, tool_search, MCP, subagentes
      └── listeners                UI, JSON, RPC, ACP
```

`AgentSession` é o único ponto de entrada usado por todos os modos: `prompt`, `steer`, `follow_up`, `send_custom_message`, `abort`, `compact`, `subscribe`, `wait_for_idle`, `switch_session`.

---

## 5. Um turno do agente, ponta a ponta

```
prompt (texto + imagens)
  └─► AgentSession::prompt_guarded
        ├─ espera handlers agent_settled, comandos de extensão, /skill, templates
        ├─ backpressure: steer / followUp se já existe stream
        └─► prepare_run ──── compactação pendente, before_agent_start, imagens,
              │               mensagens nextTurn, patch de sistema + tool loadout
              └─► Agent::run_prompt ──► run_agent_loop (pi-agent)
                    ├─► prepare_request ─── modelos virtuais, auto-compactação
                    ├─► transform_context ─ handlers "context", flatten de system
                    ├─► stream_fn ──► auth por request ──► provedor HTTP
                    │                     └─► MessageBuilder: Start/Delta/ToolcallEnd/Done
                    ├─► execute_tool_calls ─ before_tool_call → validar → executar → after
                    └─► TurnEnd ──► run limits ──► próximo turno | AgentEnd
                                                         └─► AgentSettled
```

Passo a passo com os símbolos reais:

1. **Entrada**: `AgentSession::prompt` → `prompt_with` → `prompt_guarded` (`agent_session/prompt.rs`). Antes de rodar: espera handlers `agent_settled`, executa comandos de extensão (`/comando`), recusa prompt durante compactação manual, trata `/mcp`, roda handlers `input`, expande `/skill:` e templates, e enfileira (`steer`/`followUp`) se já existe stream.
2. **Pré-checagens**: `cost_limit_reached()` e `ensure_auth()` (falha cedo se o provedor não tem credencial).
3. **Início do run**: `start_run_guarded` marca `run_active`, cria `run_cancel: CancellationToken`, mede o tempo de preparação e chama `prepare_run`.
4. **Preparação**: `prepare_run` checa compactação pendente, roda `before_agent_start` (pode trocar modelo/thinking/opções de prompt), normaliza imagens, consome mensagens `nextTurn`, e `prepare_prompt_and_tool_loadout` — que pode inserir um `Message::System` de patch no começo.
5. **Loop**: `run_agent_prompt` → `drive_run` → `Agent::prompt_messages` → `run_agent_loop` (`crates/dusk-agent/src/agent_loop.rs`). O loop emite `AgentStart`, `TurnStart`, declara mudanças de tools (`declare_tool_changes`) e a mensagem do usuário.
6. **Preparação da request**: o hook `prepare_request` (no coding agent, `routing.rs`) roteia modelos virtuais, decide auto-compactação e devolve `AgentRequestUpdate`.
7. **Contexto**: `transform_context` aplica handlers `context` de extensões, esconde declarações de tools e o prompt de sistema forçado; `convert_to_llm` converte entradas de sessão (bash, custom, branch summary, compaction) em mensagens. No coding agent o prompt de sistema e as declarações viajam **dentro do transcript** (mensagens `system`), então `Context.system_prompt` é `None`; provedores que não aceitam `system` no meio são achatados (`flatten_context`).
8. **Stream**: `open_response_stream` chama `config.stream_fn` → `loop_stream_fn` → `auth_stream_fn` → `pi_ai::stream` → protocolo de wire (ex.: `AnthropicMessages::stream`) → `send_request` com retry HTTP. `MessageBuilder` produz `Start`, `TextDelta`, `ThinkingDelta`, `ToolcallDelta`, `ToolcallEnd`, `Done`/`Error`.
9. **Mapeamento**: `Start` vira `MessageStart`; deltas viram `MessageUpdate` com a mensagem parcial sobrescrevendo a última; `Done`/`Error` vira `finish_response`/`MessageEnd`. `AgentSession::on_agent_event` persiste cada mensagem via `SessionManager::append_message_as`.
10. **Tools**: se a resposta tem `tool_calls`, `execute_tool_calls` roda o lote — em paralelo por padrão, sequencial se algum tool pedir ou se o modo for sequencial. Cada chamada passa por `prepare` (resolver tool, preparar argumentos, validar com `pi-schema`, `before_tool_call`), `execute_prepared` e `finalize` (`after_tool_call`), emitindo `ToolExecutionStart/Update/End`.
11. **Fim do turno**: `finish_turn` roda o hook `finish_turn` (extensões podem pedir `Continue`), emite `TurnEnd`; o listener checa run limits e pode chamar `request_abort`.
12. **Próximo turno ou fim**: se há mais tool calls, steering ou `Continue`, o loop repete a partir do passo 7 com `prepare_next_turn` (compacta e insere patch de sistema). Senão emite `AgentEnd`; `handle_post_agent_run` decide retry (erros transitórios) ou compactação; `settle_run` espera mensagens enfileiradas; `AgentSettled` fecha o run.

### Eventos

- `pi_agent::AgentEvent` (`crates/dusk-agent/src/types.rs`): `AgentStart`, `AgentEnd`, `TurnStart`, `TurnEnd`, `MessageStart/Update/End`, `ToolExecutionStart/Update/End`. Serializa com tag `type` em snake_case.
- `AgentSessionEvent` (`agent_session/events.rs`): o superconjunto do coding agent — compactação, fila, entrada adicionada, nome da sessão, thinking, fast mode, troca de modelo, auto-retry, run limit, subagentes etc. Cada modo assina o que precisa.

Consumidores:

| Consumidor | Como assina | O que emite |
|---|---|---|
| TUI | `EventBridge` (`interactive/bridge.rs`) converte em `UiEvent` e acorda o loop | componentes da conversa |
| print texto | não assina; lê `last_assistant_text()` | resposta final |
| `--mode json` | listener que escreve `event.to_json()` por linha (`print_mode.rs`) | JSONL |
| RPC | `rpc/server.rs` assina e escreve JSONL; UI de extensão pelo protocolo | JSON-RPC/JSONL |
| ACP | `acp/runtime.rs::EventEncoder` | `session/update` ACP |

---

## 6. Provedores, modelos e autenticação

- **Protocolos de wire** (13, `crates/dusk-ai/src/registry.rs`): `openai-completions`, `openai-responses`, `anthropic-messages`, `bedrock-converse-stream`, `openai-codex-responses`, `google-generative-ai`, `google-vertex`, `mistral-conversations`, `pi-messages`, `antigravity-acp`, `acp`, `cursor-agent`, `azure-openai-responses`. Adaptadores em `providers/`.
- **Catálogo**: `crates/dusk-ai/models.json` gerado (1758 modelos, 42 provedores) + `models.extra.json` + `models.json` do usuário sobreposto e validado por schema. Gerado por `cargo xtask models`.
- **Seleção**: `choose_cli_model` aplica `--provider`, `--model` (padrão/glob, com sufixo `:thinking`), `--thinking`, `--models` (escopo do ciclo Ctrl+P) e o último modelo salvo (`rememberLastModel`).
- **Auth por request**, não na criação da sessão: `auth_stream_fn` resolve modelo virtual, pergunta a extensões por conta, enumera logins e aplica chave/headers/env/timeouts/retries. Ordem da chave: `StreamOptions.api_key` → `API_KEY_ENV_VARS` (~40 provedores) → `auth.json`.
- **`auth.json`** (`crates/dusk-ai/src/auth/store.rs`): entradas `api_key` ou `oauth`, arquivo 0600, lock `auth.json.lock`. O valor pode ser literal, `$VAR` ou `!comando`.
- **OAuth embutido** (11): anthropic, github-copilot, kimi-coding, meta, openai (ChatGPT), openai-codex, openrouter, radius, xai, cursor, google-antigravity.
- **Duas camadas de retry**: HTTP dentro de `send_request` (408/409/429/5xx, `retry-after`, `x-should-retry`) e retry de agente em `run.rs` (exclui overflow de contexto e erro de quota).
- **Contrato**: todo `ApiProvider::stream` termina com exatamente um `Done` ou `Error` e honra `options.cancel`; `MessageBuilder::Drop` sintetiza `Error` se o provedor sumir no meio.

---

## 7. Ferramentas

### 7.1 Registro e seleção

Há duas camadas:

- `ToolState` (`agent_session/tools.rs`): quais tools a sessão tem e permite. Resolve `defaultTools`, `-t/--tools`, `-xt/--exclude-tools`, `-nt/--no-tools`, `-nbt/--no-builtin-tools`.
- `pi_agent::ToolRegistry`: conjunto ativo (declarado ao modelo), chamável e oculto. Distingue `Direct`, `Codemode`, `Deferred`, `Hidden` (`tool_model.rs`).

Semântica importante: `-nt` zera a allowlist (nem MCP sobra); `-nbt` só esvazia os defaults, permitindo ativar tools por nome depois. Tools MCP sobrevivem a `--tools`, exceto allowlist vazia ou padrão `mcp__`.

### 7.2 Built-ins

`DEFAULT_TOOLS` = `read`, `bash`, `edit`, `write`, `grep`, `find`, `ls`, `web_search`, `open_page` (9 tools).
`ALL_TOOLS` = as mesmas (+ `powershell` no Windows). Além delas, extensões built-in nativas expõem `codemode`, `tool_search`, `Agent` (subagentes) e `memory` (busca híbrida, leitura de snapshot e notas curadas na memória nativa `dusk-memory`, complementando o recall/capture automático da sessão).

| Tool | Para quê | Arquivo | Detalhe |
|---|---|---|---|
| `read` | texto e imagem | `tools/read.rs` | offset/limit, corte de 2000 linhas/50 KiB, resize de imagem por modelo |
| `bash` | shell | `tools/{bash,shell,shell_process,sandbox}.rs` | timeout, background, grupo de processos, artefato temporário, sandbox opcional `bwrap` no Linux |
| `edit` | substituição por blocos | `tools/{edit,edit_diff,mutation_queue}.rs` | match no original, unicidade/overlap, fuzzy, BOM/CRLF, diff via `dusk-diff` |
| `write` | criar/sobrescrever | `tools/write.rs` | cria diretórios, guarda conteúdo anterior para `/undo` |
| `grep` | regex em arquivos | `tools/grep.rs` | respeita ignore, 100 matches |
| `find` | glob | `tools/find.rs` | 1000 resultados |
| `ls` | listar | `tools/ls.rs` | 500 entradas |
| `web_search`/`open_page` | web | `tools/web.rs` + `tools/web/{http,parse,plan,rank,tokens,research,evidence,page,obscura,providers}.rs` | read-only (auto-aprovadas no ACP) |
| `powershell` | shell Windows | `tools/powershell.rs` | mesmo motor, config distinta |

Não existe tool de todo/plano no port; planejamento vem de subagentes/packages.

### 7.3 Caminho de uma chamada

```
tool_call ─► prepare (resolver, prepare_arguments, validate_tool_arguments)
          ─► before_tool_call
               ├─ espera MCP lazy
               ├─ handlers "tool_call" de extensões (podem bloquear/reescrever args)
               ├─ bloqueio de edit/write se instruções do projeto não foram lidas
               └─ tool_authorizer do front-end (confirmEachAction / ACP permissions)
          ─► execute_with_context (token de cancelamento filho)
          ─► finalize
               ├─ handlers "tool_result"
               ├─ resize de imagens
               └─ apêndices de instruções
          ─► emit ToolExecutionEnd + Message::ToolResult
```

- **Truncamento**: `format_output` corta para 2000 linhas/50 KiB e escreve o texto completo em `/tmp/pi-bash-*.log` quando estoura; `details.fullOutputPath` permite ao `read` reler.
- **Só `content` vai ao modelo**; `details` e `structured_content` ficam para UI/sessão.
- **Mutações por arquivo** são serializadas por um lock global por caminho canônico, mesmo em lote paralelo.
- **Sandbox opcional de FS no Linux (`bwrap`)**: configurável via `settings.bashSandbox` (`off` padrão | `autonomous` | `always`, em `tools/sandbox.rs`). Quando ativo (ou automaticamente durante execuções autônomas `/goal`, `/swarm` e gates de workflow no modo `autonomous`), `bash` roda sob `bwrap` com `--ro-bind / /`, `--dev /dev`, `--proc /proc`, `--tmpfs /tmp`, `--bind <workspace> <workspace>` e `--die-with-parent`, mantendo toolchains legíveis e restringindo escrita ao workspace e `/tmp`. `before_tool_call` continua sendo o ponto de aprovação de alto nível.

---

## 8. MCP e codemode

### MCP

- Config `mcp.json` (`mcpServers`), global em `<agent>/mcp.json` e de projeto em `.pi/mcp.json` — o de projeto só sobrepõe `enabled`, `exposure`, `toolExposure`, `lifecycle` e exige projeto confiável.
- Transportes: **stdio** e **HTTP streamable**; `type: "sse"` é rejeitado de propósito (o arquivo `transport/sse.rs` é só o parser incremental usado pelo HTTP).
- Ciclo de vida `eager` (conecta no start, em background) ou `lazy` (conecta na primeira chamada; tools em cache aparecem antes).
- Cache em `<agent>/mcp-cache/<server>.json`, invalidado por fingerprint SHA-256 de comando/args/env/cwd/url/headers/oauth.
- Nomes `mcp__<server>__<tool>`, saneados; colisão/limite de 64 chars ganha sufixo hash de 8 hex.
- Exposição por servidor e por tool: `codemode` (padrão), `deferred`, `direct`, `hidden`.
- OAuth: PKCE S256, registro dinâmico/CIMD, callback loopback, credenciais em `mcp-auth.json`, HTTP puro recusado fora de loopback.
- `dusk mcp login|logout` reaproveita o mesmo runtime; `--local` restringe ao `.pi/mcp.json`.

### Codemode

- O modelo escreve JavaScript que chama tools; roda em QuickJS dedicado, **sem** Node, FS, rede, timers ou módulos.
- Limites: heap 256 MiB, timeout padrão 300 s, saída 16 MB/100 mil itens, store ≤256 KiB por valor.
- Pool global padrão de **2** workers por processo, ajustável via `PI_CODEMODE_MAX_WORKERS` ou `settings.codemodeMaxWorkers` (`1..=16`; em `onx-native`, sem override explícito, ajusta para `available_parallelism().clamp(2, 4)` com spawn sob demanda e zero RAM ociosa); um script espera até 60 s por um worker livre.
- Chamadas passam pelo `CodemodeHost`; quando há `ToolContext`, voltam pelo loop (com aprovação e contagem de chamadas aninhadas).
- `tool_search` é `ModelOnly`, ranqueia por BM25 e **ativa** as tools encontradas para a próxima request.

---

## 9. Sessões e persistência

### 9.1 Formato

Arquivo JSONL, versão **3** (`session/entry.rs`): uma linha `session` (cabeçalho) e uma linha por entrada.

```json
{"type":"session","version":3,"id":"019...","timestamp":"...","cwd":"/proj","parentSession":"..."}
{"type":"message","id":"a1b2c3d4","parentId":null,"timestamp":"...","message":{...}}
{"type":"compaction","id":"...","parentId":"...","summary":"...","firstKeptEntryId":"...","tokensBefore":123}
```

Tipos de entrada: `message`, `thinking_level_change`, `model_change`, `usage`, `compaction`, `branch_summary`, `custom`, `custom_message`, `context_edit`, `label`, `session_info`; tipos desconhecidos são preservados como `Other`. Cada `Entry` guarda o objeto JSON cru **mais** uma visão tipada, para reescrever arquivos do pi TypeScript sem perder campos.

- IDs de sessão: UUIDv7 (ou id customizado validado). IDs de entrada: 8 hex.
- Nome do arquivo: `<timestamp ISO>_<id>.jsonl`; diretório `--<cwd com /,\,: virados em ->--`.
- Criação **preguiçosa**: a sessão só vira arquivo depois da primeira mensagem `user`/`assistant`; entradas de setup sozinhas não persistem.
- Escrita e leitura concorrentes: primeira gravação com `create_new`, depois `append` sob lock exclusivo (`File::lock()`, assim como `repair_missing_newline`); reescritas usam arquivo temporário + `rename`. Leituras (`load_entries_from_file_with_report`) usam lock compartilhado (`File::lock_shared()`), reportam linhas JSONL malformadas em diagnósticos visíveis sem descartar silenciosamente, e append falho desfaz a entrada em memória restaurando o leaf.

### 9.2 Replay, branch e compactação

- `build_index` percorre o arquivo e define `leaf` = **última entrada na ordem do arquivo** (não há ponteiro persistido). Editar/reordenar o arquivo muda o ramo retomado.
- `get_branch` sobe por `parentId` até a raiz (com guarda de ciclo); `build_session_context` projeta esse caminho.
- Compactação: só a **última** contribui; mantém de `firstKeptEntryId` em diante, ignora mensagens de sistema antigas e anexa o resumo. Sem `firstKeptEntryId` válido, nada anterior é mantido (perda por desenho).
- `context_edit` substitui/remove a contribuição de uma entrada, aplicado por último-ganha e só se o alvo está no caminho.
- `/tree`, `branch`, `create_branched_session` movem o leaf/criam arquivo novo; `fork_from` copia o transcript inteiro para outro cwd com `parentSession`; `serialize_branch` exporta o ramo atual; `import_session_file` importa preservando id e cwd.

### 9.3 Diretório do agente

Resolução (`config.rs`): `DUSK_CODING_AGENT_DIR` (só `onx-native`) → `PI_CODING_AGENT_DIR` → `~/.dusk/agent` (se existir) / `~/.pi-onx/agent` (perfil nativo) → `~/.pi/agent` (padrão). Config de projeto continua `.pi` (`CONFIG_DIR_NAME`), com fallback para o checkout principal quando o cwd é um worktree git sem o arquivo.

| Caminho | Conteúdo |
|---|---|
| `settings.json` | settings globais |
| `auth.json` (+ `.lock`) | credenciais |
| `models.json` | overlay de modelos do usuário |
| `trust.json` (+ `.lock`) | decisões de confiança por projeto |
| `sessions/--<cwd>--/<ts>_<id>.jsonl` | transcripts |
| `sessions/.../subagents/<parent>/result.json` | resultados de subagentes |
| `sessions/.../swarm/<id>/board.jsonl` | board do `/swarm` |
| `memory/memory.db` | memória nativa SQLite (FTS5 + vetores + retenção automática de auto-notas com preservação de notas curadas `note-%`) |
| `prompt-history.jsonl` | histórico de prompts entre sessões |
| `crashes.json`, `keybindings.json`, `models-store.json`, `login-accounts.json` | crashes, atalhos, cache de catálogo, ordem de contas |
| `mcp.json`, `mcp-auth.json`, `mcp.log`, `mcp-cache/` | MCP |
| `npm/`, `git/`, `url/`, `marketplace/`, `tmp/extensions/` | pacotes instalados e temporários |
| `cache/pi-js-node/` | bootstrap do backend Node |
| `skills/`, `prompts/`, `themes/`, `extensions/`, `agents/`, `workflows/` | recursos do usuário |
| `SYSTEM.md`, `APPEND_SYSTEM.md`, `AGENTS.md` | prompt global/instruções |
| `bin/` | auxiliares gerenciados (`fd`/`rg`) |

Migrações rodam no boot e ao abrir sessões antigas (v1→v2→v3, `oauth.json`→`auth.json`, `tools/`→`bin/`).

---

## 10. Settings, confiança e recursos

### Settings

Precedência real (`settings/manager.rs`):

```
global  <  projeto (só se confiável)  <  overrides de runtime (apply_overrides)
```

- Sem camada genérica de variável de ambiente/flag: flags específicas (ex.: `--use-theme`) chamam `apply_overrides`; alguns acessores leem env pontual (`EDITOR`, `PI_CLEAR_ON_SHRINK`, `PI_HARDWARE_CURSOR`).
- Merge profundo: objetos fundem, arrays substituem, `defaultTools` tem delta (`+nome`/`-nome`).
- Escrita: lock, re-leitura, aplica só as chaves editadas, preserva chaves desconhecidas; arquivo inválido faz o setter virar no-op.
- Chave inválida é descartada com diagnóstico por chave; chaves desconhecidas vão para `Settings::extra`. `PI_SETTINGS_KEYS` impede extensão de escrever namespace do pi.
- Algumas chaves são globais por definição (`disabledProviders`, `cacheWarming`, `defaultProjectTrust`, `subagentModel`, `confirmEachAction`).

### Confiança no projeto

`resolve_project_trust` (`resources/trust.rs`):

1. `-a/--approve` ou `-na/--no-approve`;
2. sem entradas `.pi` protegidas → confiável automaticamente;
3. decisão de handler `project_trust` de extensão (pode ser lembrada);
4. decisão salva mais próxima em `trust.json`;
5. `defaultProjectTrust` (`always`/`never`/`ask`); `ask` sem UI = **não confiável**.

Protegidos: `settings.json`, `mcp.json`, `extensions`, `skills`, `prompts`, `themes`, `SYSTEM.md`, `APPEND_SYSTEM.md` e `.agents/skills` de ancestrais. Confiança é cacheada por cwd no processo.

### Recursos

Ordem de descoberta/precedência (primeiro vence): settings do projeto → diretórios automáticos do projeto → settings do usuário → automáticos do usuário → pacotes → built-ins.

- **Skills**: `SKILL.md` (frontmatter com nome/descrição/exposure/allowed-tools); entram no prompt como `<available_skills>` salvo `disable-model-invocation` ou `exposure: deferred`; `/skill:nome` e `@skill:nome` expandem.
- **Prompt templates**: `.md` em `prompts/`; viram `/nome`; variáveis `$1`, `$@`, `$ARGUMENTS`, `${N:-default}`.
- **Temas**: `.json`; colisão mantém o primeiro.
- **Contexto**: `AGENTS.md`/`CLAUDE.md` de cada diretório até a raiz + `SYSTEM.md`/`APPEND_SYSTEM.md` (projeto confiável, senão agent dir); limite 40 KiB para contexto/append (`PI_PROMPT_FILE_LIMIT_KB`), `SYSTEM.md` sem limite.
- **Pacotes**: `npm:`, `marketplace:`, URL git/tar/zip ou caminho local; instalam em `<agent>/{npm,git,url}` ou no projeto; `package.json` declara `pi.{extensions,skills,prompts,themes}` ou `pi.native`. Instalação automática de pacote faltante (exceto offline e `onx-native`).

---

## 11. Extensões

### Descoberta e carga

1. `ResourceLoader` monta a lista (mesma precedência dos recursos), filtra `builtin:` e resolve pacotes.
2. `ExtensionLoader` aceita arquivo, diretório com `package.json`/`index.ts`, executável nativo ou `pi.native`.
3. `extensions::load` cria o `ExtensionRunner` (QuickJS ou Node), importa cada entry, chama a factory e publica o `Registry` (handlers, tools, comandos, flags, atalhos, renderers).
4. Tools duplicadas: primeira vence; comandos duplicados ganham sufixo `:1`, `:2`; flags idem.

Extensão de projeto só carrega com projeto confiável; extensões de usuário e `-e` temporárias carregam antes — por isso uma extensão global pode responder `project_trust`.

### Runtime JS (`dusk-js`)

- **QuickJS** (padrão): Node-like embutido — `fs`, `child_process`, `net`, `tls`, `http`, `http2`, `dns`, `dgram`, `zlib`, `crypto`, `os`, `worker_threads`, `vm`, `sqlite`, `wasi`, `node:test`, `inspector` — com event loop, timers e `fetch`. `process.version` reporta `22.12.0`.
- **TypeScript**: transpilado com oxc; resolução de módulos compatível com jiti; módulos virtuais para TypeBox, pi-tui, pi-ai, pi-agent-core, pi-coding-agent.
- **Node backend** (`--extension-runtime node|auto`, `PI_EXTENSION_RUNTIME`, setting `extensionRuntime`): sobe um `node` 22+ real num worker, comunicação por TCP loopback com token de 32 bytes; `auto` escolhe Node só se o pacote pede (`pi.runtime: "node"`) ou traz `.node`. Sem Node → fallback QuickJS com um aviso.
- `child_process.fork` reexecuta o próprio `dusk` como node (`PI_JS_FORK` → `runner::child_main`).

### API e ciclo de vida

`pi` expõe `on`, `registerTool`, `registerCommand`, `registerShortcut`, `registerFlag`, `registerMessageRenderer`, `registerEntryRenderer`, `registerToolRenderer`, `registerToolResultExpander`, `registerMarkdownTransformer`, `registerProvider`, `registerVirtualModel`, `registerMcpServer`, barramento de eventos e ações de sessão.

Eventos incluem `session_start/shutdown`, `before_agent_start`, `agent_end`, `agent_settled`, `turn_end`, `message_*`, `tool_call`, `tool_result`, `context`, `instructions_loaded`, `prompt_expansion`, `session_before_*`, `mcp_elicitation*`, `notification`, `cwd_changed`, `before_provider_auth`.

Execução: tools de extensão viram `ExtensionTool` (hooks bloqueantes com timeout de 2 s para `prepareArguments`/loadout); comandos entram em `try_extension_command`; providers são registrados no `ModelRuntime` e o stream JS é ponte para `pi_ai`.

Recarga (`/reload`): emite `session_shutdown`, desregistra modelos/tools, derruba o runner, recarrega recursos, sobe runner novo e emite `session_start(reason:"reload")`. Objetos `pi`/`ctx` capturados ficam obsoletos.

**Não há sandbox de SO para extensões JS**: QuickJS pode usar FS, rede, `child_process` e `pi.exec` com os privilégios do usuário. Quando a feature `extensions-js` é desligada (como no build enxuto `--no-default-features --features onx-native`), o compilador usa o stub zero-cost `extensions/stub.rs` sem linkar `pi-js`, `oxc` nem backend Node; além disso, em `onx-native`, extensões externas e `--extension-runtime` são recusados (`main.rs`), e só built-ins carregam.

---

## 12. TUI

`dusk-tui` é uma biblioteca single-thread: estado em `Rc<RefCell<_>>`, um `LocalSet` no modo interativo e comunicação entre threads só por `TuiWaker`/`EventBridge`.

```
stdin (thread leitora) ──► StdinBuffer ──► LoopEvent::Input ──► ui_loop
                                                                 │
   EventBridge (AgentSessionEvent) ──► UiEvent ─────────────────► dispatch
                                                                 │
   Tui::handle_terminal_input ──► foco/overlay/componente ──► request_render
                                                                 │
   flush_render ──► main_screen (diff + scrollback) | alt_screen (viewport)
                                                                 │
                                                              stdout
```

- **Entrada**: `process_terminal` põe o terminal em raw mode, lê bytes numa thread, decodifica UTF-8, separa sequências (Kitty keyboard, modifyOtherKeys, bracketed paste) e entrega um evento por vez.
- **Loop**: `run_once_async` espera `Notify`, drena eventos, roda timers e faz `flush_render` em cada cliente vivo. Render é limitado a **16 ms**; teclado fura o limite.
- **Frame**: `render(width) -> Vec<String>` com ANSI; overlays compostos por ordem de foco; cursor falso/real resolvidos.
- **Main screen**: compara linha a linha com o frame anterior; crescimento de scrollback é feito emitindo `\r\n`; deltas saem dentro de synchronized output (`?2026h`/`?2026l`); qualquer mudança acima do viewport força redraw completo; linha mais larga que o terminal é erro fatal (`LineTooWide`).
- **Fullscreen**: viewport fixo, busca, seleção, copiar-ao-selecionar, scrollbar.
- **TUI do agente**: `InteractiveMode::run` (`interactive/mode.rs`) monta layout, editor, header, autocomplete, histórico, atalhos, e processa `/comandos` definidos em um registro único (`interactive/command_registry.rs`: `CommandId`, `COMMAND_SPECS`, `match_command`), compartilhado entre autocomplete (`autocomplete.rs`) e despacho (`commands.rs`), mais templates, skills e comandos de extensão. Diálogos de startup (first-time setup, trust, resume) rodam em TUIs próprias antes do modo principal.
- **Comandos**: `interactive/commands.rs` faz o despacho sobre `CommandId` a partir de `command_registry::match_command`; comando desconhecido vira sugestão ou prompt para o modelo.

---

## 13. Modos headless

| Modo | Entrada | Saída | Observações |
|---|---|---|---|
| `interactive` | TTY | TUI | `ExtensionMode::Tui` |
| `-p` / texto | argv/stdin | última resposta | exit 1 em erro/abort, 3 em run limit, 4 em schema |
| `--mode json` | argv | JSONL de eventos | header + `to_json()` por evento; termina com evento `output` se houver schema |
| `--mode rpc` | JSONL stdin | JSONL stdout | comandos, eventos, UI de extensão, `command_output`, `agentInvoked` |
| `--mode acp` | JSON-RPC 2.0 stdio | `session/update` | múltiplas sessões por conexão, MCP do cliente |

- **Print**: sem assinatura de eventos; ao final lê `last_assistant_text()`. Com `--output-schema`, valida o JSON (aceita uma cerca de código), reenvia erros no mesmo contexto e tenta de novo (`--output-retries`, padrão 1).
- **RPC**: comandos `prompt`, `abort`, `clear_queue`, `set_model`, `set_fast_mode`, `reload`, etc.; comandos embutidos que não chamam modelo (`/usage`, `/context`, `/extensions`, `/fast`, `/reload`, e em RPC `/session`, `/changelog`, `/export`, `/name`). `abort` responde em ≤1,5 s.
- **ACP**: uma sessão por thread do editor, até 8 ociosas por conexão; mapa de ids em `~/.pi/pi-acp/session-map.json`; permissões `auto` (só read-only), `ask`, `bypass`.
- **Fila e abort**: abort termina em <1 s; ferramentas e handlers em curso têm 400 ms (`ABORT_GRACE`); mensagens enfileiradas sobrevivem ao abort. Ao sair do interativo, espera até 3 s pelo turno e pelos handlers `session_shutdown`.

---

## 14. Camada remota e experimental (`PI_EXPERIMENTAL=1`)

`dusk experimental server|client|durable|vacation` (Unix apenas para server/client) usa o stack `pi-chord` + `pi-durable` + `pi-server` + `pi-client` + `pi-protocol`. **Não é esqueleto**: há sockets, supervisão de processos, workers SQLite e testes de integração.

```
client TUI ── pi_client::Client ── framed CBOR (pi-protocol v8) ── Unix socket
                                                                   │
                                                          pi_server::Server
                                                                   │ SessionRouter
                                                                   ▼
                                            SessionWorker (processo reexecutado)
                                                                   │
                                            pi_durable::Harness (SQLite) + pi-chord services
```

- `dusk experimental client` descobre servidores (`discover_unix_servers`) ou inicia um (`activate_server`, reexecutando o próprio `dusk` no papel `server`).
- O servidor apenas roteia; quem abre `session.sqlite` é o worker (`open_sqlite_storage` → `Harness::open` → `Harness::root`).
- Serviços de sessão (`agent_controller`, `models`, `transcript`) viajam por `create_client_service_transport`.
- No caminho normal do CLI, utilitários de diff ficam no crate dedicado `dusk-diff` (zero dependências, reexportado por `pi-durable`); todo o stack `pi-chord`/`pi-durable`/`pi-server`/`pi-client`/`pi-protocol` e `src/experimental/` só é compilado quando a feature Cargo `experimental` está ativa.
- `pi-env` e `pi-embedded` **não** entram no binário: `pi-env` é o daemon separado `pi-env` (release asset), `pi-embedded` é superfície de embed (ABI C) sem consumidor no workspace.
- `pi-schema` é crítico em produção: valida argumentos de tools, `--output-schema` e resultados do durable.

---

## 15. Build, release e ferramentas

- **Features** (`crates/dusk-coding-agent/Cargo.toml`):
  - `default = ["experimental", "extensions-js"]` — build completo compatível com o upstream.
  - `experimental` — compila `src/experimental/` e os crates `pi-{chord,client,durable,protocol,server}`.
  - `extensions-js` — compila o host JS/TS (`pi-js`, QuickJS/oxc/Node); sem ela entra `extensions/stub.rs`.
  - `onx-native` — compila o perfil local nativo: rejeita extensões externas, limita workers, fixa o modelo inicial em `opencode-go/deepseek-v4.1-flash` (thinking `max`), esconde o provedor `openai` do seletor, usa `~/.dusk/agent`, desliga package install automático e troca `/bug` por crash local. Build enxuto recomendado: `cargo build --release --locked -p pi-coding-agent --bin dusk --no-default-features --features onx-native`.
  - `voice` — captura opcional de microfone e reconhecimento de fala local em CPU (`cpal`, `sherpa-onnx`).
- **Perfis**: `release` com thin LTO, 1 codegen unit, strip; `release-fast` sem LTO e com 16 codegen units para iteração local; `dev` com line-tables-only e `rquickjs-sys` sempre otimizado.
- **`xtask`**: `plan`, `prepare`, `notes`, `check-tag` (versão por Conventional Commits), `models` (regenera `models.json`), `vendor-js`, `parity --upstream <path>`, `docs-check` (valida sincronia entre `Cargo.toml`, `DEFAULT_TOOLS`, features e `docs/ARQUITETURA.md`).
- **Instalação**: `install.sh`/`install.ps1` baixam o tar do release, verificam SHA256SUMS, instalam em `~/.local/bin`.
- **CI**: fmt, clippy `-D warnings`, build, nextest, testes de harness próprio, doc tests, testes no backend Node, build `onx-native` + smoke, testes dos install scripts, goldens de Windows.
- **Release**: workflow próprio publica `dusk-v*` e `pi-env-daemons-*`; changelog derivado de commits.

---

## 16. Onde mexer

| Quero mudar | Vá para |
|---|---|
| Uma flag/argumento | `src/cli.rs` (+ `cli_help.rs`, testes em `cli_tests.rs`) |
| Um subcomando novo | `src/main.rs` (`start`) + módulo próprio + `run_*_command` |
| O modo como um prompt roda | `agent_session/prompt.rs`, `run.rs` |
| O loop/ordem de tools | `crates/dusk-agent/src/agent_loop.rs`, `tool_execution.rs` |
| Um provedor | `crates/dusk-ai/src/providers/` + registro em `registry.rs` |
| Uma tool built-in | `src/tools/` + `ALL_TOOLS`/`TOOL_INFOS` em `tools/mod.rs` + docs de permissão |
| Uma tool/efeito de extensão | `extensions/js/api.js`, `src/extensions/*`, `docs/extensions/native-protocol.md` |
| Um evento de extensão | `agent_session/events.rs` + host JS + protocolo nativo |
| Um comando `/` | `interactive/command_registry.rs` + `commands.rs` + `autocomplete.rs` |
| Memória nativa | `crates/dusk-memory/`, `agent_session/memory/`, `memory_cli.rs` |
| Sandbox de `bash` (`bwrap`) | `tools/sandbox.rs`, `tools/{bash,shell_process}.rs`, `settings/schema.rs` |
| Busca/leitura web | `tools/web.rs` + `tools/web/{http,parse,plan,rank,tokens,research,evidence,page,obscura,providers}.rs` |
| `/swarm` e subagentes | `agent_session/swarm/`, `agent_session/builtins/subagents/` |
| Aparência/entrada do terminal | `crates/dusk-tui/`, `interactive/components/`, `theme/` |
| Formato de sessão | `session/entry.rs`, `storage.rs`, `mod.rs` (+ bump de versão e migração) |
| Uma chave de settings | `settings/schema.rs`, `accessors*.rs`, `docs/settings.md` |
| MCP | `crates/dusk-mcp/`, `docs/mcp.md` |
| Confiança/recursos | `resources/trust.rs`, `resources/discovery.rs`, `docs/settings.md` |
| Modo RPC/ACP | `rpc/`, `acp/`, docs correspondentes |
| Stack remoto | `crates/dusk-{chord,durable,server,client,protocol}/`, `src/experimental/` |

---

## 17. Invariantes e armadilhas

1. Todo stream de provedor termina em `Done` ou `Error`; `Drop` do `MessageBuilder` sintetiza `Error`.
2. O prompt de sistema e as declarações de tools viajam no transcript; provedores sem `system` no meio recebem contexto achatado.
3. O leaf da sessão é a **última linha** do arquivo; não há ponteiro persistido.
4. Sessão só cria arquivo após a primeira mensagem de conversa.
5. Escritas de sessão (`append_line`, `repair_missing_newline`) usam lock exclusivo `File::lock()`; leituras usam `File::lock_shared()` e reportam linhas JSONL malformadas em diagnósticos.
6. `StopReason::Length` invalida **todas** as tool calls daquela resposta.
7. `terminate` só encerra o run se **todo** o lote concordar.
8. Abort tem 400 ms de carência; ferramenta que ignora o token não trava o abort.
9. Run limits abortam de dentro do listener de `TurnEnd` e sintetizam uma resposta abortada.
10. `-nt` remove tudo (até MCP); `-nbt` só os defaults.
11. Extensões não são sandbox; projeto confiável é o único portão para extensões de projeto.
12. Settings de projeto são ignorados se o projeto não é confiável; `ask` sem UI = false.
13. TUI é single-thread; nada fora da thread de UI toca componentes.
14. Scrollback é append-only; mudança acima do viewport força redraw total; linha mais larga que o terminal é fatal.
15. Codemode tem pool global padrão de 2 workers (ajustável via `codemodeMaxWorkers` ou `PI_CODEMODE_MAX_WORKERS`) e nenhum acesso a FS/rede/timers.
16. MCP SSE legado é rejeitado; nome exposto pode diferir do nome real da tool.
17. A camada remota é opcional (feature `experimental`), Unix-only para sockets e não recebe correções do upstream.
18. `onx-native` com `--no-default-features` remove tanto `experimental` quanto `extensions-js` do binário, além de desligar extensões externas, backend Node, marketplace e instalação automática de pacotes.
19. `bashSandbox` (Linux `bwrap`) é opt-in (`off` por padrão; `autonomous` isola `/goal`, `/swarm` e gates de workflow; `always` isola todo `bash`).

---

## 18. Verificação

- Invariantes entre o workspace (`Cargo.toml`), `DEFAULT_TOOLS`, Cargo features e este documento são verificados por `cargo xtask docs-check`.
- Comportamento em tempo de execução de provedores externos (rede, quotas, OAuth) continua dependente de credenciais e serviços externos.

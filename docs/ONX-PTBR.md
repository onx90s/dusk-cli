# Dusk CLI

O original está em `~/Documents/pi` ([earendil-works/pi](https://github.com/earendil-works/pi), `9c4652688590`). O checkout está em `~/Documents/dusk-cli`, sobre o port MIT [yannelli/pi-rust](https://github.com/yannelli/pi-rust) em `3b85b2cf05e2`. O perfil `onx-native` compila as personalizações locais no executável, sem substituir o Pi 1.6.0 instalado.

## Compilar e executar

```bash
cd ~/Documents/dusk-cli
cargo build-dusk
./target/debug/dusk --offline --no-mcp --no-session
```

O alias `cargo build-dusk` reaproveita o cache de compilação incremental de `target/debug` e evita o LTO da release. Use `cargo build-dusk --timings` para medir a compilação local. `dusk --version` consulta a versão; o cabeçalho não a exibe.

O perfil nativo prefere `~/.dusk/agent`. Se só existir `~/.pi-onx/agent`, o Dusk continua usando esse perfil sem copiar arquivos. Use `/login` na nova CLI ou as variáveis de ambiente do provedor. Configurações, modelos e sessões continuam usando os formatos do Pi. `DUSK_CODING_AGENT_DIR` permite escolher outro diretório (`PI_CODING_AGENT_DIR` continua aceito); apontá-lo para a instalação original compartilha também os arquivos graváveis. O perfil reaproveita temas, skills e prompts como dados, mas não carrega extensões externas e não instala pacotes ao iniciar. `update --self` não troca esta build por uma versão upstream; recompile para atualizar.

## Mapa do código e da paridade

| Área original em `~/Documents/pi` | Correspondência na CLI Rust e o que verificar |
|---|---|
| `packages/coding-agent/src/cli.ts`, `main.ts`, `cli/`, `modes/` | `crates/dusk-coding-agent/src/{main,cli,app}.rs`, `interactive/`, `print_mode.rs`, `rpc/`. Argumentos, stdin e stdout, modos TUI, texto, JSONL e RPC. Há também modo ACP no port. |
| `packages/coding-agent/src/core/` | `crates/dusk-coding-agent/src/{agent_session,session,settings,resources,compaction,model_resolver,tools}/`. Sessões em JSONL encadeado, troca de sessões, compactação, configurações, confiança no projeto e ferramentas de arquivos/shell. |
| `packages/agent` | `crates/dusk-agent/`. Loop, eventos, streaming, ordem de ferramentas e cancelamento. |
| `packages/ai` | `crates/dusk-ai/` e `crates/dusk-coding-agent/src/{agent_session,catalog}/`. Catálogo, credenciais, OAuth, adaptadores de streaming e seleção de modelos. Cobertura do código não comprova acesso a cada provedor. |
| `packages/tui` | `crates/dusk-tui/` e componentes da CLI. Layout normal/fullscreen, render incremental, suporte a cores e largura visível, eventos de teclado, overlays e terminal. |
| `packages/{mcp,codemode,schema}` | `crates/dusk-{mcp,codemode,schema}/` e `crates/dusk-coding-agent/src/agent_session/builtins/`. Cliente MCP e roteamento de ferramentas já em Rust. Code Mode continua aceitando código JS como entrada quando usado; isso é separado de carregar plugins locais. |
| `packages/{chord,durable,env,telemetry,evals}` | Crates correspondentes, incluindo `pi-env-daemon`; têm evolução e testes próprios. O formato JSONL da CLI não é o armazenamento Durable. |
| `apps/p2`, `apps/p2-mac`, `apps/p3` | Aplicações/hosts separados: web, TUI, serviço de voz, shell macOS e serviços headless. **Não convertidos** por este perfil da CLI. |

O port registra sincronização formal até `531340f10` (Pi 1.4.0), com mudanças posteriores portadas seletivamente. Veja [`parity/upstream.json`](parity/upstream.json) e [`parity/GAPS.md`](parity/GAPS.md). Não há alegação de paridade total com o checkout acima nem com toda a instalação 1.6.0.

## Personalizações instaladas

| Recurso | perfil nativo |
|---|---|
| `compact-header` | Marca cinza e versão, truncadas pela largura. `/reload` mantém os erros e omite o aviso de sucesso na origem, sem timer inspecionando o chat. |
| `plain-editor` | Linhas finas, status na linha superior, sugestões em cinza, `Ctrl+A` para selecionar tudo e substituição por texto/colar. `Ctrl+Backspace` e `Ctrl+Delete` têm atalhos nativos configuráveis. |
| `speed` | Rodapé de caminho, Git, modelo, pensamento e tok/s. Cronometragem de resposta e leitura de `speed`/`response-timer` no histórico. |
| Modelo inicial | Toda sessão nova abre em `opencode-go/deepseek-v4.1-flash` com pensamento `max`, compilado em `src/onx_defaults.rs`, em vez de seguir o último modelo salvo. O catálogo do perfil nativo oferece `opencode-go`, `openai` e `openai-codex`. Os modelos disponíveis no seletor dependem das credenciais de cada provedor. `--model`, `--provider`, `--thinking` e `--models` continuam mandando dentro desse catálogo, e uma sessão retomada restaura a escolha que ela própria gravou. |
| Login OpenCode Go | Somente API key: `/login` → `Sign in with an API key` → `OpenCode Go`. Não há fluxo OAuth/device code para esse provedor, e a lista de API key do perfil nativo contém somente `opencode-go`. |
| Login OpenAI | `/login openai-codex` conecta ChatGPT ao backend do Codex. `/login openai` usa o fluxo de assinatura da API Responses. A seleção de modelos sobrevive a reinícios. Após um 401 antes do stream, o cliente tenta renovar a credencial OAuth uma vez. |
| Resiliência OpenCode Go | Até quatro retentativas HTTP por padrão, com backoff e `Retry-After`. Chat Completions compartilha esse limite entre falhas HTTP e quedas até o primeiro evento. O cabeçalho `x-opencode-session` fica estável por conversa. O fallback existente do HungerG para DeepSeek se aplica à sessão principal quando o HungerG está sobrecarregado. |
| Tema `mono` | Paleta nativa escura com texto claro, links azuis, sintaxe colorida e cores distintas para sucesso, alerta e erro. |
| Subagentes | `Agent` delega pesquisas em background e entrega resultados à conversa principal automaticamente. Os workers usam HungerG Free em `high` ou DeepSeek V4.1 Flash em `max`, sem limites de turnos, tempo, tokens, workers ou concorrência. `/agents` mostra os estados, o uso e o custo. |
| MCP `web-search`, `rea`, `elevenlabs` | São serviços externos, não extensões TUI. Configuração, perfis e credenciais não foram migrados nem os servidores conectados para os testes. O cliente MCP já está na CLI; `elevenlabs` está desabilitado na instalação original. |

## Subagentes

A IA principal escolhe um dos dois modelos em `Agent.model`. O esforço efetivo vem do nível mais alto que o catálogo aceita. Os workers têm acesso de leitura aos arquivos permitidos pelo pai e passam pelos hooks de autorização da sessão. Os resultados de background entram no contexto do pai em grupo. Enquanto a fila trabalha, a sessão interativa continua aceitando mensagens.

- A IA escolhe um nome curto e único com base na tarefa, como `@auditor-sessoes`. Quem delega pode definir o nome no campo `name`. Um worker iniciado sem esse campo escolhe o nome na primeira ação. O painel, os resultados e o título da transcrição usam o mesmo nome.
- `/agents` lista os workers. `/agents steer <nome-ou-id> <mensagem>` envia uma orientação. `/agents stop <nome-ou-id>` cancela um worker e preserva o parcial. `/agents background <nome-ou-id>` libera uma chamada em primeiro plano e deixa o mesmo worker terminar em background.
- `@agent` enfileira pesquisas com entrega automática. Cada ocorrência solta dispara uma pesquisa, sem limite por prompt. Menções em código cercado e em blocos de skill são texto.
- Não há vagas de execução, limite de workers ativos, deadline de dez minutos ou limite de turnos. `max_turns` continua aceito por compatibilidade, mas não interrompe o worker. O cancelamento manual e os limites físicos do modelo permanecem disponíveis.
- `Agent.cwd` aceita um diretório absoluto como raiz de inspeção read-only. Sem ele, o worker usa o cwd do pai. Caminhos relativos, arquivos e diretórios inexistentes são rejeitados; componentes protegidos como `.git`, `.pi`, `.ssh` e credenciais não podem virar a raiz do worker.
- Não há orçamento de tokens por prompt nem truncamento automático de resultados. A janela de contexto e o máximo de saída do modelo continuam sendo limites físicos. Se o pai foi aberto com `--no-session`, o armazenamento fica em memória.
- Transcrições JSONL e resultados ficam em `<session-dir>/subagents/<sessão-pai>/<id>/`. `Agent.resume` usa uma cópia do histórico do worker anterior e preserva a transcrição original. O pai registra o uso de cada execução uma vez. `get_subagent_result` restitui o uso como metadados.
- Com `--max-cost`, os workers da sessão compartilham o orçamento estimado. Cada chamada reserva espaço antes de consultar o provedor e ajusta a saída à verba restante. O painel `/agents` atualiza o uso a cada resposta do modelo, e a sessão registra o total do worker ao terminar. O valor faturado depende dos tokens e preços informados pelo provedor.
- `isolation: "worktree"` cria uma cópia do commit atual em `<agent-dir>/subagent-worktrees`. Mudanças staged e locais do checkout principal ficam de fora. O Git remove o worktree limpo. Se houver mudanças, o checkout é preservado e o resultado informa a branch local. O isolamento se limita ao filesystem. A retomada de um worker com worktree exige começar pelo checkout preservado.
- Definições Markdown podem vir de `.pi/agents`, `.agents/agents` de um projeto confiável ou `<agent-dir>/agents`, nessa ordem. O frontmatter aceita `name`, `description`, `model`, `tools`, `disallowed_tools`, `max_turns`, `run_in_background`, `inherit_context` e `enabled`. `max_turns` é apenas compatibilidade e não aplica limite. O corpo fornece instruções específicas para o papel. `memory: project|local|user` lê `MEMORY.md` do diretório correspondente. `skills: { enabled: true, names: [...] }` carrega as skills selecionadas.
- O perfil mantém workers em modo de leitura. Delegação aninhada, agendamentos, edição de memória pelo worker e um navegador completo de frotas permanecem fora desta versão.

### Workflows

Salve um manifesto versionado em `.pi/workflows/revisao.json` de um projeto confiável ou em `<agent-dir>/workflows`. Use `/agents workflow revisao` para iniciar. Para retomar, acrescente o ID da execução. O comando `/agents allow-workflow revisao` concede uma chamada de `SubagentWorkflow` ao modelo. Não há limite de nós, agentes ou paralelismo; relatóções anteriores são preservados integralmente. Gates executam os argumentos definidos no manifesto com a permissão de `bash` do pai e mantêm seu timeout explícito.

```json
{
  "version": 1,
  "name": "revisao",
  "description": "Confere o build e pesquisa o código",
  "nodes": [
    {"id": "build", "type": "gate", "command": ["cargo", "check"]},
    {"id": "analise", "type": "agent", "task": {"prompt": "Resuma a estrutura do projeto"}},
    {"id": "resultado", "type": "join", "needs": ["build", "analise"]}
  ]
}
```

Cada nó grava um checkpoint. Ao retomar, o workflow reaproveita sucessos quando o nó e suas entradas mantêm o mesmo hash. Um gate que falha bloqueia seus dependentes e deixa os ramos independentes terminar.

## Memória e inicialização

O perfil nativo abre sem VM de extensões. A ajuda, o tema e o editor também funcionam no binário Dusk. O benchmark inclui o tempo e o consumo de memória da inicialização.

Para repetir o benchmark no Linux, compare a CLI instalada diretamente pelo executável da release (não pelo launcher de atualização) com o binário local. O script é uma ferramenta de medição, não uma dependência do executável.

```bash
python3 scripts/bench-cli-memory.py \
  "$HOME/.pi/agent/install/releases/1.6.0/node_modules/.bin/pi" \
  ./target/release/dusk \
  --path "$HOME/.local/share/pi-node/current/bin:/usr/bin:/bin"
```

Ele usa diretórios temporários, `--offline --no-mcp --no-session`, um terminal virtual de 100×30 e cinco processos novos por ação. Mede o pico de RSS para `--version`/`--help` e RSS/PSS de toda a árvore de processos para a TUI parada. PSS divide páginas compartilhadas proporcionalmente. O cenário não mede sessões longas, modelos, ferramentas ou servidores externos.

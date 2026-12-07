# Memória nativa do Dusk

A memória liga sessões diferentes do mesmo workspace. Por exemplo, diga “Salve na memória o nome Nilo Venturim” e, depois da resposta, abra outra sessão no mesmo workspace e pergunte “Qual foi o nome que pedi para salvar na memória?”. O Dusk procura a anotação e mantém a grafia original. Para retomar um trabalho, pergunte “o que fizemos?”: o Dusk recupera a atividade mais recente e notas relacionadas. A busca não diferencia `árvore` de `arvore`. Se duas notas compartilham um tópico ou arquivo, um resultado pode levar à outra mesmo sem a palavra pesquisada.

## O que é gravado

O Dusk cria uma nota para cada rodada com mensagem do usuário em sessão persistente. Ela tem data UTC, estado, referência à sessão e à entrada, tópicos do pedido e da resposta, contagens de ferramentas e caminhos relativos registrados por `edit` e `write` bem-sucedidos. Também mantém o fato curto pedido explicitamente, objetivos reconhecíveis (por exemplo, “crie um script para contar arquivos CSV”) e pendências reconhecíveis na resposta. Os comandos de verificação conhecidos recebem um rótulo, não uma cópia da linha de comando nem uma afirmação de que um teste específico passou.

Os registros têm título pesquisável, objetivo quando reconhecido, resultado relatado, pendências, atividade observada e referência ao transcript da sessão. O Dusk procura primeiro correspondências textuais e só segue vínculos a partir delas; atividade recente aparece separadamente. O prompt interno orienta o agente a consultar a ferramenta nativa `memory` quando precisar de outro assunto ou do código arquivado, sem procurar via shell ou MCP.

Depois de um `write` ou `edit` bem-sucedido, o Dusk pode guardar os bytes exatos do código-fonte em `memory/source/<workspace-id>/<sha256>`, deduplicados por conteúdo. O caminho e ID ficam na nota. A leitura usa páginas; a busca automática só entrega IDs e descrições, não o código. Arquivos não UTF-8, alterados desde a escrita, maiores que 128 KiB ou identificados como potencialmente sensíveis são ignorados. O total copiado por rodada é de até 512 KiB. A extração é local: não chama outro modelo nem copia transcrições completas, saídas de ferramentas ou comandos brutos. Alterações feitas só via shell ficam referenciadas no transcript, não são descobertas por varredura. O filtro de dados sensíveis é heurístico: não use a memória para guardar segredos.

```text
<diretório do agente>/memory/
  index.sqlite
  notes/<workspace-id>/YYYY/MM/DD/<id>.md
```

**Memory** fica ligada por padrão em sessões persistentes da CLI. Desative em `/settings` ou com `"nativeMemory": false` na configuração global. `--no-session` não lê ou grava essa memória. A memória combina **escopo do workspace** (padrão, isolado por repositório) e **escopo global** (`scope: "global"`, para preferências e fatos do usuário compartilhados entre projetos). A ferramenta nativa `memory` suporta `search`, `read_source`, `save`, `update` e `delete`. Notas recuperadas são tratadas como dados históricos e entram na requisição enviada ao provedor, não diretamente no JSONL. O provedor ainda pode retê-las e a resposta do modelo pode citá-las.

## Processo, busca híbrida e manutenção

A própria CLI inicia um único processo por diretório do agente, sem abrir janela. No Linux ele usa um socket Unix privado; no Windows, um named pipe local autenticado. Use um diretório do agente privado do usuário. Não usa MCP, rede externa ou GPU. Em repouso, uma thread espera pelo sistema operacional. Após cinco minutos sem pedidos, o processo encerra e libera sua RAM; a próxima consulta ou gravação o abre novamente. O SQLite combina **FTS5** (busca lexical sem distinção de acentos), grafo de vínculos (`links`) e **vetores locais leves** (`vectors`) fundidos por RRF.

Para manutenção direta pela CLI:

- `dusk memory stats [--json]` — contagem de notas (workspace/global), vínculos, vetores, snapshots arquivados e uso em disco.
- `dusk memory search <consulta> [--json]` — busca híbrida no workspace atual e no escopo global.
- `dusk memory rebuild [--json]` — reconstrói `index.sqlite` (notas, FTS5, vínculos e vetores) a partir dos espelhos Markdown em `memory/notes/`.
- `dusk memory prune [--json]` — executa checkpoint de WAL, `VACUUM`, `PRAGMA optimize` e remove diretórios vazios.

O `codegraph` e a sincronização automática de memória via Obsidian foram retirados. Os arquivos antigos não são apagados nem importados automaticamente; um servidor Obsidian configurado continua utilizável como MCP comum.

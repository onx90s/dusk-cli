# Interactive commands

In interactive mode, type `/` to see the list of commands. Examples are `/login`, `/model`, `/settings`, `/tree`, `/fork`, `/compact`, `/export`, `/share`, `/mcp`, and `/hotkeys`.

An unknown command stays in the editor so you can correct it. A clear match gets a suggestion such as “Did you mean /resume?”.

If you type while the agent works, pi puts your input in the queue as steering. pi sends steering after the tool calls of the current turn. It sends follow-ups only when the agent stops.

| Action | Key | Key on Windows |
| --- | --- | --- |
| Put your input in the queue as a follow-up. | Alt+Enter | Ctrl+Q |
| Send the queued follow-ups now. | Alt+Down | Alt+S |
| Edit the queue. | Alt+Up | Alt+Q |

Alt+Down (Alt+S on Windows) moves the follow-ups to the steering queue and does not stop the current turn. To use a different key for it, set `app.message.sendNow` in `keybindings.json`.

To stop the agent and send your message immediately, press Ctrl+Enter. Ctrl+Enter does the same as Esc and then Enter:

1. pi stops the current turn or the compaction. This includes a tool call that runs for a long time.
2. pi sends the queued messages and the text in the editor as one prompt, with a blank line between the messages.

A slash command or a `!` command in the editor runs as with Enter and does not stop the agent. When the agent does not work, Ctrl+Enter does the same as Enter.

To use a different key, set `app.message.interrupt` in `keybindings.json`. Terminals without the Kitty keyboard protocol or modifyOtherKeys send Ctrl+Enter as Enter, or in Windows Terminal as a new line. In these terminals, set a different key. If your `keybindings.json` gives Ctrl+Enter to `tui.input.submit` or `tui.input.newLine`, Ctrl+Enter keeps that action, and `app.message.interrupt` has no key until you set one.

Dusk CLI adds these commands:

| Command | Effect |
| --- | --- |
| `/diff` | Shows the uncommitted git changes. |
| `/context` | Shows how much of the context window the conversation uses. |
| `/usage` | Shows the subscription limits of the providers that you are logged in to. |
| `/init` | Tells the agent to write an `AGENTS.md` file, or to improve the existing context file. |
| `/review` | Tells the agent to review the uncommitted changes. |
| `/undo` | Restores the files that the edit and write tools changed during the last prompt. |
| `/retry` | Runs the last prompt of the current branch again. |
| `/continue` | Continues a task stopped by account quota without rewinding the branch. |
| `/extensions` | Opens a browser for the installed extensions and the marketplace. |
| `/widgets` | Shows all widgets in full, or changes how they collapse. |
| `/fast` | Turns fast mode on or off. See [Fast mode](providers.md#fast-mode-dusk-cli-extension). |
| `/swarm` | Runs a team of named agents on one shared board: `@coordinator`, workers, a `@verifier` and a `@monitor`. |

Dusk CLI also adds the prompt history and the Markdown output of `/export`. The `/export` command itself is in upstream pi.

## /swarm

`/swarm <task>` turns the current conversation into the coordinator of a swarm, a port of the
Antigravity `/swarm` preview:

- `@coordinator` splits the task into fronts that cannot collide, names one worker per front, and
  posts each brief to the board: what the worker owns, what it must not touch, and what "done"
  means. It does not write product code itself.
- Workers start from a clean conversation, implement their front, and post a delivery. A delivery
  always reaches the verifiers. Deliveries and verdicts do not wake `@coordinator`; the monitor
  wakes it when every piece is verified or frozen.
- `@verifier` reads the diff, runs the project's tests and posts either a verdict or the exact
  command and error back to the worker that wrote the code. A verdict is `PASS @worker` or
  `FAIL @worker` as whole words; when one post judges a worker both ways, FAIL wins.
- `@monitor` is not a model: it stays parked while the swarm makes progress and posts only when
  every member has gone quiet before the work is done, naming whoever can move the swarm again. It
  ends the run when the coordinator spawns no worker.

Members talk on the shared board with `@name`, `@workers`, `@verifiers`, `@monitor` and `@all` mentions.
A saved session stores the board and member transcripts under `<session dir>/swarm/<run>/`.
With `--no-session`, the board and transcripts stay in memory. Each member has one of three states.

| State | Meaning |
| --- | --- |
| `ACTIVE` | Running a turn: thinking, using a tool, or waiting on the model. |
| `WAITING` | Parked on the board and spending no tokens until a post mentions it. |
| `KILLED` | Removed from the swarm. A killed member cannot be revived; the coordinator adds a new one. |

Every swarm agent runs on `opencode-go/deepseek-v4.1-flash`. The coordinator plans its first turn
at the highest supported reasoning level; its later turns, workers, and verifiers prefer high
reasoning.

Members inherit the active repository tools from the conversation. In a clean, trusted Git
checkout, workers and verifiers use temporary worktrees. A worker's patch is applied to the
shared workspace at the end of its turn if every change is inside its assigned paths and the patch
applies cleanly. A verifier's checkout includes the delivered patches. In a dirty, untrusted, or
non-Git directory, workers share the current files through the scoped editor tools. Shell commands
are available only in temporary worktrees. Worktrees provide separate working copies.

| Command | Effect |
| --- | --- |
| `/swarm <task>` | Starts a swarm and hands the task to a new `@coordinator`. |
| `/swarm board` | Opens the live board (Alt+S): roster, posts and the focused message. |
| `/swarm status` | Prints the roster and the latest post into the transcript. |
| `/swarm stop` | Stops the run and retires every member. |
| `/swarm kill <name>` | Kills one member permanently. |

A run starts quietly: one confirmation line, then the coordinator splits the task and the workers start
in the background, and the verified report appears in the transcript when the coordinator finishes. On
this machine the first worker is briefed in about ten to a hundred seconds depending on how much the
coordinator specifies, and a detailed one-file scene takes ten to twenty minutes because every piece is
built and browser-verified at full quality.

How the run is kept short:

- The coordinator plans from a workspace digest instead of reading the repository, and spawns every
  worker in its first turn. It also explains the split in the transcript, so the conversation shows the
  pieces and the agents before you open the board.
- One worker per piece, named after it: a scene gets `@walls`, `@roof`, `@openings`, `@garden`; a page
  gets `@layout`, `@inputs`, `@logic`; a service gets `@schema`, `@handlers`, `@tests`; a document gets
  `@outline`, `@content`. Each piece owns its own file, and an assembler worker owns the final file when
  the result must be one file. Nothing about the split is specific to one kind of task.
- A small change is one piece and one worker: a docstring, a rename, a failing test.
- Only posts that ask for action wake a member (`task`, assignment, question, delivery, verdict, stall,
  report, and your own messages). Relays and status notes land on the board and wake nobody, and
  acknowledgements are dropped.
- A `PASS` verdict retires the worker named right after it, so a verified piece cannot be woken again by
  a thank-you note, and a `FAIL` wakes exactly the worker that must fix it.
- The coordinator writes each brief as a specification (dimensions, materials, palette, lighting,
  camera, minimum detail), and anything that renders must pass a browser gate: the verifier opens it in
  headless Chromium, screenshots it at 1280×800, looks at the image and fails work that is not detailed
  enough. The worker that owns the page does the same before delivering.
- The coordinator cannot kill a member that is still working, and a corrupted fan-out stops instead of
  looping. A turn that has been running for six minutes with a quiet board is reported as hung, so one
  stuck command cannot freeze the team.
- A worker may deliver its piece three times; after that the piece is frozen as delivered, which ends the
  polish loop.
- The run has a clock. At 14 minutes the monitor announces **RELEASE MODE** (no new workers, no new
  work), and at 20 minutes it ships. When every piece is verified it does not wait for the coordinator at
  all: one nudge, and the next tick releases the run.
- Shipping is gated on verification. If any piece is still unverified at the deadline, the run stops with
  "N piece(s) still unverified" instead of presenting the tree as delivered work; the files stay on disk,
  so a new `/swarm` can continue from them.

The row below the prompt lists the agents and their states, for example
`swarm · @coordinator ACTIVE · @verifier WAITING · @monitor WAITING · @impl ACTIVE · 12 posts · alt+s`.

While a swarm runs, a plain prompt goes to `@coordinator`; `@worker message` goes to that member
only, exactly like messaging a subagent.

The board is two lists and one message pane, with plain words: **working**, **waiting**, **done**,
**removed**.

| Key | Action |
| --- | --- |
| `j` / `k`, `↓` / `↑` | Move through posts or agents, or scroll the message pane. |
| `Enter` | Show or hide the message pane, or open the selected agent. |
| `Space` | Show or hide the message pane. |
| `Tab` | Move between the agents and the posts. |
| `f` | Turn live mode on or off (keeps the newest post selected). |
| `g` / `G` | Jump to the first or last post. |
| `o` | Open the selected agent's conversation. |
| `Esc` / `q` | Close the board. |

## /diff

`/diff [--stat] [path]` shows the uncommitted git changes in the working directory:

- The `git diff HEAD` stat.
- The untracked files.
- The diff of the staged and unstaged changes.

With `--stat`, `/diff` does not show the diff. With a path, it shows only the changes to that path. It shows a maximum of 500 lines. A note gives the number of lines that it did not show.

## /context

`/context` shows how much of the context window of the current model the conversation uses. It shows these items:

- The model and the window size.
- The tokens in use and their percentage.
- The point where auto-compaction starts.
- A bar of 10 braille cells that fills from left to right in steps of 5%. A cell is empty (`⠀`, U+2800), half (`⡇`), or full (`⣿`). Each part of the context has a different shade of the theme accent, and a cell has the shade of the part that fills its left half.
- A table with the estimated tokens for each part of the context, and the free space. Each row starts with a `⣿` in the shade of its part.

The parts of the context are the system prompt, built-in tools, extension tools, MCP tools, context files, skills, user messages, assistant messages, and tool results. Extension tools are the tools of extensions, packages, the SDK, and built-in extensions other than MCP. Extensions can read the same breakdown with `ctx.getContextBreakdown()`.

The count of tokens in use is the usage that the last response reported, plus estimates for newer messages. Before a response reports usage, the count is an estimate of the next request.

## Background shell jobs

The assistant can pass `background: true` to the built-in `bash` tool (or `powershell` on Windows). Dusk returns a job ID immediately. The assistant can finish independent work without polling. When the command exits, Dusk shows its actual success or failure and sends the model the exit status and a short output tail so it can report back. A timeout or launch error counts as a failure. Print mode waits for pending reports before exiting.

Use the tracked option instead of `&`, `nohup`, or launching a separate process manager. Dusk cannot report the eventual exit status of a process that detached itself from the tracked shell.

## /usage

`/usage` shows the subscription limits of each of these providers that you are logged in to:

- `anthropic`
- `openai-codex`
- `cursor`
- `xai` (SuperGrok, which includes Grok Build)
- `google-antigravity`

In the terminal, `/usage` opens a temporary panel; press Esc to go back to the chat. The panel lists every account at once with its last known report and updates each one as its fresh report arrives. While the panel is open, it refreshes reports when their cache expires (60 seconds, 5 minutes for Google Antigravity) and, at most every 20 seconds, the accounts of the model in use after each of its responses, so the meters follow your usage. Use the arrow keys or mouse to select an account. Each account uses the same quota bars and reset times as a single-account report. Click a failed saved account or press Enter to reconnect it in place. `/usage <provider>` limits the panel to one provider.

The status line extension (`marketplace:statusline`) shows the limits of the current provider with its `usage` and `usageReset` segments. [Subscription usage limits](../../../docs/providers/usage.md) lists the endpoints.

## /export

`/export [file]` writes the session to an HTML file. If the file name ends in `.jsonl`, it writes JSONL. `dusk --export <session.jsonl> [output]` exports a saved session file to HTML.

With both commands, an output path that ends in `.md` gives a Markdown file. The Markdown file contains the current branch:

- A title, the date, the models, the working directory, the tokens, and the cost.
- Each user turn and assistant turn.
- Thinking in collapsed `<details>` blocks.
- Tool calls with their JSON arguments.
- Tool results. Each result stops after 200 lines.

Images change to placeholders.

## /init

`/init [instructions]` tells the agent to examine the project in the working directory. Then the agent writes an `AGENTS.md` file there, based only on what it finds. The file contains these items:

- An overview.
- The build, test, and lint commands.
- The code layout.
- The conventions.
- The known problems.

If the directory already has a context file that pi loads, the agent improves that file. These context files are `AGENTS.md`, `CLAUDE.md`, and `AGENTS.override.md`.

dusk adds the text after `/init` to the prompt as more instructions. The prompt is a normal message. It shows in the chat, uses the current model, and pi saves it in the session.

As with other built-in commands, `/init` has priority over a prompt template or an extension command with the name `init`. `/init` works only in interactive mode.

## /review

`/review [instructions]` tells the agent to review the uncommitted changes in the working directory. The prompt tells the agent to do these steps:

1. Run `git status` and `git diff HEAD`.
2. Read the untracked files.
3. Report bugs, risky changes, and missing tests in order of severity, with `path:line` references.

The agent does not change files. pi adds the text after `/review` as more instructions, for example an area to examine or a base branch for the comparison. Outside a git repository, `/review` shows an error and sends nothing. As with `/init`, the prompt is a normal message.

## /undo

`/undo` restores the files that the edit and write tools changed during the last prompt. It writes back the earlier content of these files and deletes the files that the agent created. To go back one more prompt, run `/undo` again.

If a file changed after the agent wrote it, `/undo` does not restore that file and shows it in a list. For example, you or a bash command can change the file. `/undo` does not change the conversation. To move in the conversation, use `/tree`.

`/undo` has these limits:

- It records only the changes from the edit and write tools. It does not record the changes from bash commands.
- It keeps checkpoints in memory for the last 20 prompts of the current session.
- It does not keep files that are larger than 4 MB.
- It loses all checkpoints when pi stops or when you change to a different session.

## /continue

If a request stops on an explicit account quota error, Dusk keeps completed work in the current session. After another account becomes available or you switch models, `/continue` asks the agent to resume on that branch with its existing tool results. Unlike `/retry`, it does not replay the original prompt from an earlier branch. An unused quota-rejected request can already switch automatically to the next eligible saved account of the same authentication method.

## /retry

`/retry` runs the last prompt of the current branch again:

1. It moves to the point before that prompt, as `/tree` does.
2. It sends the same text and images as a new prompt.

The new answer starts a new branch. To go back to the old answer, use `/tree`.

`/retry` ignores custom messages and prompts from extensions, so it uses the last prompt that you sent. pi knows which prompts came from extensions only while the session that received them is open. After a resume, pi does not know. If the agent works or compacts, or if there is no prompt yet, `/retry` shows an error and sends nothing.

## /extensions

`/extensions` opens a browser with two tabs:

- **Installed** shows the packages in the `packages` settings first, then the extensions that pi loads. The details of a package show its extensions. A filled dot (●) shows an enabled extension. An empty dot (○) shows a disabled extension.
- **Marketplace** shows the extensions in the latest signed marketplace index. A check mark (✓) shows an installed extension. The [Marketplace](marketplace.md) page gives the index and verification rules.

A row can show the version, the source, `disabled`, and `update available`.

| Key | Action |
| --- | --- |
| Tab, Shift+Tab | Go to the other tab. |
| Typed text | Search the names, IDs, descriptions, sources, and tags. |
| Up, Down, Page Up, Page Down | Select a row. |
| Enter | Show the details and the actions of the selected row. In the details, use Up and Down to select an action, and Enter to run it. |
| Space | On the Installed tab, enable or disable the selected extension. For a package, this applies to all of its extensions. When the search box contains text, Space types a space. |
| Ctrl+I | On the Marketplace tab, install the selected extension. |
| Ctrl+U | Update the selected package. On the Marketplace tab, this applies to an installed extension. A row with `update available` has a newer release. |
| Ctrl+D | Remove the selected package, or the selected installed extension on the Marketplace tab. Press `y` to remove it, or `n` or Esc to cancel. |
| Ctrl+R | Close the browser and reload, as `/reload` does. This key works after a change. |
| Esc | Close the details or clear the search. With an empty search, close the browser. |

Terminals without the Kitty keyboard protocol send Ctrl+I as Tab. In these terminals, press Enter and select **Install**.

Changes:

- Install adds `marketplace:<name>` to the `packages` user settings. The [Marketplace](marketplace.md) page gives the files that pi writes.
- Remove deletes the package and removes its source from the settings.
- Enable and disable write the same extension entries in the settings as `dusk config`.
- Update moves a marketplace extension to the latest release. A source with a tag stays on its release. Other packages update as `dusk update <source>` does.

After a change, the browser shows `Extensions changed. Ctrl+R to reload.` pi loads the change after the reload. While a change runs, the browser shows `busy: changes disabled`. Until the change is complete, you cannot start a different change or close the browser.

If the marketplace index does not load, the Marketplace tab shows `Marketplace unavailable:` and the error. For example, the signature is not correct, or `PI_OFFLINE=1` is set. The Installed tab continues to work.

If an install fails, the status line shows `Extension change failed:` and the error. For example, the SHA-256 digest of the archive is not correct. pi does not install the extension or change the settings.

## /widgets

Extensions show widgets above and below the editor, for example the todo list, background tasks, subagents, and goals. All widgets together can use a third of the terminal rows. When they need more rows, each widget shows only its first line and the number of hidden lines. When there are more widgets than rows in the budget, the last row shows `+N more widgets · /widgets`.

- `/widgets` shows all widgets in full in the chat, each under its key.
- `/widgets collapse` shows one line for each widget.
- `/widgets expand` shows all lines.
- `/widgets auto` collapses the widgets only when they need more rows than the budget.
- Alt+W (`app.widgets.toggle`) changes between the collapsed and the expanded view. On macOS, Option+W sends Alt+W only when the terminal uses Option as Meta.

## /statusline and /terminal-setup

These commands are in marketplace extensions:

| Command | Extension | Install |
| --- | --- | --- |
| `/statusline` | `marketplace:statusline` | `dusk install marketplace:statusline` |
| `/terminal-setup` | `marketplace:iterm2` | `dusk install marketplace:iterm2` |

Without the extension, the command shows the install command. See [Status line](status-line.md) and [iTerm2 integration](terminal.md#iterm2-integration).

## Skill mentions

Type `@` in the editor to complete a skill next to the file paths. pi offers `@skill:<name>` for each loaded skill, with the skill description and its source tag, and completes it as a mention.

dusk expands a mention anywhere in the prompt, not only at its start:

| Prompt | What the agent gets |
| --- | --- |
| `@skill:pdf summarize report.pdf` | The PDF skill block, then `summarize report.pdf` |
| `analyze this @skill:live-cuts` | `analyze this`, then the live-cuts skill block |
| `@pdf` | The `pdf` skill block, when `pdf` is the name of a loaded skill |

`@skill:` matches the name ignoring case. A bare `@name` matches the name exactly. An unknown name, an address such as `dev@example.com`, and an `@` inside a word stay as typed. If a skill file cannot be read, pi sends the prompt as typed and warns.

Mentions follow the **Skill commands** setting, like `/skill:<name> args`. The chat shows each expanded block collapsed as `[skill] <name>`, with the rest of the prompt as the user message. The session keeps the full block, so the model reads it.

## Prompt history

The interactive editor keeps your prompts from all sessions and projects in `~/.pi/agent/prompt-history.jsonl`. The file has one JSON string on each line. On Unix, only you can read the file. If a prompt starts with a space, pi does not save it in the file.

To move through the prompts, press Up and Down. The newest prompt comes first.

To search the history:

1. Press Ctrl+R to start a reverse search.
2. Type text to filter the prompts. The search ignores case.
3. To go to the next older match, press Ctrl+R again.
4. To put the match in the editor, press Enter. pi does not send it.

To go back to your draft, press Esc.

Settings:

- To turn off the history, set `"promptHistory": {"enabled": false}` in `settings.json`.
- To keep a different number of prompts, set `"maxEntries"`. The default is 1000.
- To use a different key for the search, set `tui.editor.historySearch` in `keybindings.json`.

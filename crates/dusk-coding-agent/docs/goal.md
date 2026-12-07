# `/goal` in Dusk

Use `/goal` for work with a clear finish line that may need more than one round. State the outcome and how it should be checked:

```text
/goal Make the checkout parser tests pass without changing the public API
/goal --tokens 25000 Reduce startup RSS below 150 MiB on the saved-session benchmark
/goal --verify cargo test -- Fix the failing parser tests
```

| Command | Action |
| --- | --- |
| `/goal` | Show the goal, its state, usage, and the last report. |
| `/goal <objective>` | Start a goal for the current interactive session. |
| `/goal --tokens N <objective>` | Start with an optional token budget checked between rounds. |
| `/goal --verify <command> -- <objective>` | Run your shell command in the session directory when the model reports completion. An exit code of zero verifies the goal. |
| `/goal pause` | Stop the running turn and leave the objective saved. Escape during a round also pauses it. |
| `/goal resume` | Start work again. At an exhausted budget, this explicitly grants another budget window. |
| `/goal resume --verify <command>` | Resume a goal with a verifier and explicitly supply the command to run. |
| `/goal clear` | Remove the active objective from the session without deleting its conversation. |

Dusk saves the goal in the session file. A goal never starts automatically when opening a saved session; use `/goal resume` to restart it. A completed goal can be replaced with a new objective; clear an existing unfinished goal before replacing it.

Dusk continues after a round when the model reports meaningful progress, a tool succeeded, and the editor and session are idle. Each window has up to eight rounds. The model is asked to keep working within a round until the goal is verified or blocked, so most goals finish in one or two rounds.

- The first round, and the first round after a compaction, states the objective in full. Later rounds send a short update with the round number, the remaining budget, and the last report, since the objective is already in the conversation.
- Dusk pauses the goal when a round edits nothing and its report repeats the previous one, as another round would most likely do the same.
- The token budget counts input, output, and cache-write tokens. Cache reads are not counted: they re-count the same context on every request. Dusk checks the budget after a round, so an in-flight round can exceed it.
- A goal without a verifier labels completion as reported by the agent.

With `--verify`, the last ` -- ` separates the shell command from the objective, and you can place `--tokens N` before `--verify`. The round prompt names the command, so the model can run it before it reports completion. The check has five minutes to finish, and its output stays out of the model context. The first two failed checks send the goal back to work with the last 40 lines of the check's output; the third failure or a failure at the round limit blocks the goal. An interruption pauses it. A resumed check takes the command directly from your new `/goal resume --verify` invocation.

Design reference: [Using Goals in Codex](https://developers.openai.com/cookbook/examples/codex/using_goals_in_codex). Dusk uses its own interactive run loop and session persistence; it does not depend on Codex.

# Multi-session mode

Interactive Dusk can keep agent turns running while you open another session with `/resume` or `/new`.

## Behavior

- Start a turn in session A, then use `/resume` to select session B. A keeps running; B can start its own turn at the same time.
- A background run is visible only inside `/resume`: its row shows the same animated spinner Dusk uses while working, followed by the current activity. Nothing is drawn in the transcript area or a corner of the screen.
- The `/resume` list marks every retained session that is running or waiting on an extension dialog.
- Selecting A again focuses the same live session. Dusk restores its saved transcript and any in-flight assistant response; it does not abort or duplicate the run.
- Background output does not render into the foreground session. Focus that session to see its transcript.
- At most four background sessions are retained. Completed background sessions are released automatically, so `/resume` opens them from disk again.
- `/multi-session` lists active and retained sessions. `/multi-session stop <session-id-prefix>` stops and releases one background session.
- A running session cannot be deleted from `/resume`. Stop it first. Quitting Dusk stops all retained sessions.

## Resource boundaries

Only the focused session has an interactive transcript and tool-component tree. Background sessions keep their agent/runtime state so work can continue, but Dusk does not buffer their message/tool events for rendering. Sessions share one agent-wide model catalog and credential runtime; cwd-bound resources remain separate. The four-session cap bounds the cost of concurrent histories, extension hosts, and MCP connections.

Background extension UI is isolated: notifications become session activity, while dialogs and editor-changing requests cannot steal the foreground terminal. A session waiting on an extension decision shows `Needs input` in `/resume` and in `/multi-session`; focus it to interact. ACP permission and plan UI are routed by Pi session id.

## Commands

```text
/multi-session
/multi-session stop 01a22239
/resume
```

This is an interactive-mode feature. Print, RPC, and ACP runtime replacement semantics are unchanged.

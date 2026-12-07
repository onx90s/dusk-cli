# Dusk CLI Development Rules

[Dusk](crates/dusk-coding-agent/src/main.rs) is the `dusk` executable built by Cargo package `pi-coding-agent`. Use **Dusk** in user-facing text and the actual identifiers in code and commands. **Pi** means upstream `earendil-works/pi`.

## Working in this repository

- Keep replies short and technical. For non-trivial work, explain the problem, show a concrete example, then describe the solution. Answer questions before implementing; when addressing feedback, say whether you agree before describing changes.
- Ask before removing intentional behavior, adding a dependency, changing a documented public contract, or making an exception to these rules. Otherwise, proceed with the requested work.
- Other sessions may share this worktree. Check `git status`, preserve unrelated changes, and commit only when asked. No emojis in commits, issues, PR comments, or code.

## Code Quality

- For a small edit, read the whole affected function, section, or test and its relevant callers. For audits, cross-crate changes, and public contract changes, read the complete affected files and end-to-end flow. Search snippets locate code; they do not establish behavior on their own.
- Before proposing a new pattern, compare it with sibling providers, adapters, or commands. Follow the existing pattern or explain the difference.
- Write Rust without `unsafe`. Use enums and `match` for distinct states and results. Use typed data internally; validate untrusted input at its boundary rather than rechecking values already guaranteed by their types.
- Compare values directly: by identity when that is the intended equality, otherwise by fields. Do not serialize values for comparison. If a string map key is necessary, build it once and reuse it.
- Inline simple one-line helpers with one caller. Keep comments short and explain non-obvious reasons, not the next line of code. Keep imports at the module level unless a narrower scope is required.
- In JavaScript or TypeScript shipped with the extension runtime, check the actual external types and runtime support. Avoid `any`, use discriminated unions instead of property-presence checks for typed variants, and keep imports at the top level. Use strip-only TypeScript where the target runtime requires it; a compatibility fixture may deliberately exercise an exception.
- Resolve coding-agent assets through existing configuration and resource helpers, not through assumptions about the working directory or install layout. Start with [the config module](crates/dusk-coding-agent/src/config.rs).
- Define shortcut defaults in the [app keybinding registry](crates/dusk-coding-agent/src/keybindings.rs) or [TUI keybinding registry](crates/dusk-tui/src/keybindings/definitions.rs). Bind actions by name so shortcuts remain configurable.
- Preserve documented upstream contracts, including JSON fields, session files, and config paths. Do not add unsolicited compatibility shims.
- Fix incompatible dependency versions at the source. Do not remove functionality or weaken types to work around outdated dependencies.
- Update model metadata from upstream catalog data with `cargo xtask models <upstream-data-dir>`. Do not hand-edit the generated [model catalog](crates/dusk-ai/models.json).
- Providers emit through `pi_ai::MessageBuilder`; every stream must terminate with `Done` or `Error`.

## Chord

For work in [`crates/dusk-chord`](crates/dusk-chord), read the relevant implementation and tests before changing a mechanism. Use [`crates/dusk-durable`](crates/dusk-durable) as a reference where the runtimes share a pattern. For ported slices, also read the relevant upstream design, slice spec, and feature map in the upstream checkout.

- One concept per module. Put imports and public types first, then the main entry point and its helpers in use order where practical. Split by responsibility, not by line count alone. Document public entry points in one line.
- Keep functions focused. Use separate operations or an enum instead of boolean flags that change behavior. Where an API takes context, keep required domain arguments before it and optional arguments after it unless the existing API specifies otherwise.
- Use typed states and results. Explain casts or runtime checks that enforce an invariant the type system cannot express. Do not add defensive code for invalid states that the API already rules out.
- Avoid unneeded copying, traversal, or allocation on hot paths. The operation that incurs a measured cost reports it. Use owner-scoped caches that do not retain owners unnecessarily, and test cleanup.
- Follow existing Chord terminology and error contracts. Export only what callers need; do not add dev-only switches or unrequested options.
- Keep tests grouped by mechanism in `crates/dusk-chord/tests/`. Cover behavior, error boundaries, cost, and lifetime where applicable. Add a runnable test or example when it helps document a new mechanism. Record work intentionally deferred to a later slice in its design or parity notes.
- Re-read changed files from top to bottom before reporting, then run the affected checks and tests.

## Reviews

- When several reviewers are working, wait for their reports and give one consolidated review. Verify important findings against the code before reporting them.

## Commands and Tests

- Documentation only: read back the edit, check any touched links, and run `git diff --check`. No Cargo build or tests are required.
- Local Rust change: format the edited code, lint the affected crate and targets, and run focused tests (for example, `cargo test --locked -p pi-coding-agent --test integration -- <filter>`). Run every added or changed test. For terminal changes, also check the visible behavior when feasible.
- Cross-crate, persistence, protocol, or other shared changes: trace the affected flow, run tests for each affected crate, and extend validation to relevant platforms. Before a PR, run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked --no-fail-fast`; see [CI](.github/workflows/ci.yml). Fix new warnings and report verified pre-existing failures separately.
- Use `pi_ai::providers::faux` or a local mock server for provider tests. Do not use real provider APIs, keys, or paid tokens. Follow the [coding-agent test harness](crates/dusk-coding-agent/tests/main.rs) and its offline guard. Reference the issue next to a regression test when it helps explain the case.
- Native Dusk: use `--features onx-native` for checks specific to that build. Run `cargo build --locked -p pi-coding-agent --bin dusk --features onx-native` for `target/debug/dusk`; add `--release` for `target/release/dusk`. When reporting a rebuild, check which executable the shell resolves and confirm it with `dusk --version`.
- Write ad hoc multi-line scripts to a temporary file, run them, and clean them up. Do not embed them in a shell command.

## Dependency and Install Security

- Review `Cargo.toml` and `Cargo.lock` changes together. Keep lockfile changes limited to the intended dependency work and use `--locked` for reproducible validation. Read release notes for updates that may affect behavior or security.
- When a JavaScript fixture needs npm, use `npm install --ignore-scripts` or `npm ci --ignore-scripts`. Do not enable dependency lifecycle scripts or bypass lockfile checks without explicit approval.

## Git, Issues, and PRs

- Stage only paths changed for the requested task. Check the staged diff before committing.
- Do not use `git reset --hard`, `git checkout .`, `git clean -fd`, `git stash`, `git add -A`, `git add .`, `git commit --no-verify`, or force-push. If a rebase conflicts in files outside your changes, stop and ask before resolving it.
- Ask before pushing to `main`, merging, or changing GitHub settings. Keep each PR focused; name the upstream commits, gaps, or `unsupported.rs` entries it addresses.
- Review PRs with `gh pr view`, `gh pr diff`, `gh api`, or local Git refs. Do not switch the worktree to the PR branch without a request.
- Label issues with the repository's existing component labels. Post comments only when asked; use `--body-file` for multi-line text. Keep the message concise and technical and include an attribution line when required by the workflow. When a change is meant to close issues, include one `Fixes #<number>` or `Closes #<number>` per issue.
- Use Conventional Commits such as `feat(tui): ...` or `fix(coding-agent): ...`. Use `!` for breaking changes.

## Upstream Parity

- [The upstream baseline](docs/parity/upstream.json) tracks the revision Dusk has caught up to. For a ported change, include `upstream <sha>` with the nine-character Git SHA in the commit message. Use that marker only for a commit actually ported.
- Record intentional differences with their reasons in [the parity allowlist](docs/parity/allowlist.json), and open gaps in [the gap list](docs/parity/GAPS.md). Record user-visible differences in [the README](README.md#differences-from-upstream-pi).
- Use `cargo xtask parity --upstream <checkout>` for the gap report. The [Parity workflow](.github/workflows/parity.yml) maintains the scheduled report.

## Changelog and Releases

- Dusk has one root [CHANGELOG.md](CHANGELOG.md). Do not edit versions or the changelog by hand. The release workflow derives them from Conventional Commits via `cargo xtask`.
- Read [the release guide](docs/agents/release.md) before preparation, publication, verification, or recovery. Do not publish by hand or move a release tag.

## Playbooks

| Task | Read |
| --- | --- |
| Find or port upstream gaps | [Parity](docs/parity/README.md) |
| Change edit diffs or word highlights | [Diff parity](docs/parity/jsdiff.md) |
| Change Node compatibility | [Node compatibility](docs/agents/node-compat.md) and [Dusk JS rules](crates/dusk-js/AGENTS.md) |
| Diagnose CI failures | [CI triage](docs/agents/ci-triage.md) |
| Ship or recover a release | [Release guide](docs/agents/release.md) |
| Run a scheduled gap review | [Daily gap check](docs/agents/daily-gap-check.md) |
| Change Cursor or Google Antigravity providers | [Subscription providers](docs/providers/subscription-providers.md) |
| Change MCP connections or caching | [MCP](crates/dusk-coding-agent/docs/mcp.md) |
| Change a `fancy-regex` markdown rule in Dusk TUI | [Regex guidance](crates/dusk-tui/docs/fancy-regex.md) |
| Change RSA in `node:crypto` | [RSA compatibility](crates/dusk-js/docs/rsa.md) |

See the [documentation index](docs/INDEX.md) for other project guides.

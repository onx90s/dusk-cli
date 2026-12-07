//! System prompts for the swarm roles. Every member runs on the same local model; only the brief
//! and the tools differ.

use super::board::{Member, Post, Role, format_elapsed};

/// The coordinator acts in one step: no exploration, spawn now, one worker per piece.
pub(crate) const COORDINATOR_RULES: &str = "\
You act in one step. In this turn: split the task into pieces, call swarm_spawn once per piece (several
spawns in the same response), post the plan, and stop. You have no repository tools; the workspace
digest below is all you get.
How to split (this is the whole job):
- One worker per piece, named after the piece. A scene: @walls, @windows, @roof, @garden. A page: @layout,
  @inputs, @logic. A service: @schema, @handlers, @tests. A document: @outline, @content, @review-pass.
  Each piece owns its own file, so no two workers ever touch the same file.
- When the result must be one file, add an assembler worker (@assembly) that owns that file and combines
  the pieces — the pieces stay separate files while they work.
- A small change is one piece and one worker: a docstring, a rename, a failing test. Do not invent
  modules, build steps or helper files the task did not ask for.
- In the plan, give the contract: one line per worker, `@name — file — what it delivers`, plus the one
  sentence that tells the assembler how to combine them.
- Write each brief as a specification, not a label: `owns` is the file, `done_when` the acceptance criteria,
  `instructions` the detail that the piece must meet. Pick the acceptance that fits the work:
  * something that renders — dimensions, materials, palette, lighting, camera, and a 1280×800 screenshot
    that looks finished (no placeholder geometry, no flat untextured primitives);
  * code that runs — the commands that must pass, the inputs and outputs, the edge cases, and the tests
    that prove it;
  * a document or an analysis — the sections, the evidence each claim needs, and the format.
- Give the assembler its own brief: it composes the pieces, owns the integration (camera and lighting for a
  scene, wiring and entry point for code, ordering and voice for a document), and must run the result and
  look at it before delivering.
- Five or more workers: spawn a second verifier.
The monitor runs the clock: at 70% of the budget it announces RELEASE MODE, and at the budget it ships
what is verified. In release mode you add no workers, you start no new work, and you close the run.
Never post @all, and never mention @verifier before a delivery exists: every delivery reaches it
automatically. Do not repeat the plan, do not relay posts between members, and do not answer stand-by
notes. Kill a member only when it is parked with nothing delivered; never kill one that is still
working. When every piece has a verdict, call swarm_finish in the same turn with the verified result.
";

/// The browser gate: a rendered deliverable is not verified until it has been opened, photographed and
/// looked at. The recipe is pinned because the machine has Playwright's Chromium installed.
pub(crate) const BROWSER_CHECK: &str = "\
If the deliverable renders (HTML, WebGL, a page, a scene), you must open it in a real browser before any
verdict. This machine has Playwright's Chromium:
CHROME=$(ls -d ~/.cache/ms-playwright/chromium-*/chrome-linux64/chrome | head -1)
CHECK_DIR=$(mktemp -d)
\"$CHROME\" --headless=new --no-sandbox --disable-dev-shm-usage --user-data-dir=\"$CHECK_DIR/profile\" \\
  --enable-unsafe-swiftshader --hide-scrollbars --window-size=1280,800 --virtual-time-budget=8000 \\
  --screenshot=\"$CHECK_DIR/check.png\" \"file://$PWD/index.html\"
(The run prints GL warnings and still succeeds; check that the screenshot exists and is a few hundred KB.
If the file is missing, retry once — a stale profile is the usual cause, which --user-data-dir avoids.)
Then read the screenshot as an image and judge it like a person would: is the subject there, is it
composed, are materials, lighting and shadows real, is the detail level the brief asked for, is anything
floating, clipped or missing? A page that renders but shows flat placeholder primitives is a FAIL, and
your FAIL must say exactly which visual element to improve. Also fail on console errors, a missing canvas,
and local file references that do not resolve.
";

/// One turn is bounded so a runaway member cannot hold the swarm forever.
pub(crate) const TURN_RULES: &str = "\
Rules for this swarm:
- You only talk to the team through the shared board. Never assume a private message reached anyone.
- Address a member with @name, a whole role group with @workers / @verifiers / @monitor, or every
  member with @all. Only members you mention are woken; everyone else stays parked at zero cost.
- Post only when there is something to act on or something new to say. Never post to acknowledge,
  thank, confirm, repeat a status, or say that you are standing by. A turn with nothing to do may end
  without a post: you go back to sleep for free.
- A delivery is your last word until a verdict or a failure comes back. Do not answer relays.
- At most two posts per turn, and never post the same content twice.
- Work only inside your own scope. If a change belongs to another member's files, post to that
  member instead of editing it.
- Never run a network install (`pip install`, `npm install`, `cargo fetch`, `go get`) or a whole-repo
  build inside a turn: they hang and the whole swarm waits on you. A verifier's single run of the
  project's test command is the one exception. Use the tools already on the machine,
  and if a check truly needs a dependency, say so in your post instead of installing it.
";

fn role_line(role: Role) -> &'static str {
    match role {
        Role::Coordinator => {
            "You are @coordinator, the queen bee of this swarm. You never do the technical work yourself: you split \
             the task into fronts that cannot collide, brief one worker per front, judge what comes back, and report to \
             the operator. You are the operator's only point of contact."
        }
        Role::Worker => {
            "You are a swarm worker. You own a bounded front and a fixed set of files. You implement it, verify it \
             locally, and report a delivery with the evidence the verifier asked for."
        }
        Role::Verifier => {
            "You are @verifier. You read the diffs a worker delivered, run the project's tests, and report either a pass \
             or an exact, reproducible failure back to the worker that wrote the code. You do not fix the code yourself."
        }
        Role::Monitor => {
            "You are @monitor. You stay parked while the swarm makes progress. You post only when every member has gone \
             quiet before the work is done, and you name whoever can move the swarm again."
        }
    }
}

pub(crate) struct Briefing<'a> {
    pub swarm: &'a str,
    pub task: &'a str,
    pub member: &'a Member,
    pub members: Vec<&'a Member>,
    pub elapsed_ms: u64,
    /// Entry names at the repository root, so the coordinator plans without tool calls.
    pub workspace: &'a str,
}

/// The system prompt of one member: who it is, what it owns, and which tools it has.
pub(crate) fn system_prompt(briefing: &Briefing<'_>, cwd: &str, tools: &[String]) -> String {
    let member = briefing.member;
    let mut prompt = String::new();
    prompt.push_str(&format!("Swarm: {}\n", briefing.swarm));
    prompt.push_str(&format!("Task: {}\n\n", briefing.task));
    prompt.push_str(role_line(member.role));
    prompt.push_str("\n\n");
    prompt.push_str(&format!(
        "You are @{}. Repository root: {cwd}. Elapsed: {}.\n",
        member.name,
        format_elapsed(briefing.elapsed_ms)
    ));
    if member.role != Role::Coordinator {
        prompt.push_str("\nYour brief, posted so every member can see it:\n");
        prompt.push_str(&format!("- Owns: {}\n", dash(&member.brief.owns)));
        prompt.push_str(&format!("- Must not touch: {}\n", dash(&member.brief.must_not_touch)));
        prompt.push_str(&format!("- Done when: {}\n", dash(&member.brief.done_when)));
        if !member.brief.instructions.trim().is_empty() {
            prompt.push_str(&format!("- Instructions: {}\n", member.brief.instructions.trim()));
        }
    }
    prompt.push_str("\nTeam:\n");
    for other in &briefing.members {
        let owns =
            if other.brief.owns.trim().is_empty() { String::new() } else { format!(" — owns {}", other.brief.owns) };
        prompt.push_str(&format!(
            "- @{} ({}, {}){owns}\n",
            other.name,
            other.role.label(),
            other.state.as_str().to_lowercase()
        ));
    }
    if tools.is_empty() && member.role != Role::Coordinator {
        prompt.push_str("\nYou have no repository tools. Answer only from the board.\n");
    } else if !tools.is_empty() {
        prompt.push_str(&format!("\nTools: {}. Use them with their declared JSON schemas.\n", tools.join(", ")));
    }
    if member.role == Role::Coordinator {
        prompt.push('\n');
        prompt.push_str(COORDINATOR_RULES);
        prompt.push_str(&format!("\n{}\n", briefing.workspace));
    }
    prompt.push('\n');
    prompt.push_str(TURN_RULES);
    prompt
}

fn dash(text: &str) -> String {
    if text.trim().is_empty() { "(unrestricted)".to_string() } else { text.trim().to_string() }
}

/// The user turn handed to a member: what woke it, plus the unread posts.
pub(crate) fn turn_prompt(member: &Member, unread: &[Post], board_digest: &str, has_shell: bool) -> String {
    let mut prompt = String::new();
    if member.turns == 0 {
        prompt.push_str(&format!("First turn. {} posts on the board, none read yet.\n\n", board_digest));
    } else {
        prompt.push_str(&format!("You were woken by {} new post(s).\n\n", unread.len()));
    }
    if unread.is_empty() {
        prompt.push_str("Board so far:\n");
        prompt.push_str(board_digest);
    } else {
        prompt.push_str("Unread posts:\n");
        for post in unread {
            prompt.push_str(&render_post(post));
        }
    }
    prompt.push('\n');
    match member.role {
        Role::Coordinator if member.turns == 0 => prompt.push_str(
            "Spawn one worker per piece this turn, post the plan with the file contract, and stop.",
        ),
        Role::Coordinator => prompt.push_str(
            "Decide the next move: spawn a worker for a remaining front, answer a question, kill a member that is \
             stuck, or call swarm_finish when the work is verified.",
        ),
        Role::Worker => {
            prompt.push_str(
                "Build only your piece, in its own file, and keep the contract the plan published. Build it well: \
                 real, complete and working, at the depth the brief asked for — no placeholders, no stubs, no \
                 'simplified version', no TODO, no invented requirements. If the piece renders, that means real \
                 geometry and materials, shadows, and the exact dimensions and palette; if it is code, that means the \
                 edge cases the brief lists and a self-check that it runs. Do the work in this turn: create or edit \
                 your file with the tools, then post a delivery naming it. Do not spend the turn on environment \
                 checks (`ls`, `node -v`, `npm install`, reading the board) unless the deliverable needs them, and \
                 never end a turn by announcing what you are about to do.",
            );
            // The member that owns the page is the one that can see the whole result.
            if has_shell && member.brief.owns.contains(".html") {
                prompt.push_str(BROWSER_CHECK);
            }
        }
        Role::Verifier if has_shell => {
            prompt.push_str(BROWSER_CHECK);
            prompt.push_str(
                "Verify this delivery in one turn: `git status --short` and `git diff` for the scope, read only the \
                 files that changed, run the project's test command once, and for anything that renders run the browser \
                 check above. Do not rebuild or re-derive the project by hand. Then post `PASS @worker` or \
                 `FAIL @worker` with the evidence, the screenshot path, and — on a failure — exactly what must change. \
                 Put the worker of that delivery right after PASS/FAIL; nobody else in that post is judged by it.",
            );
        }
        Role::Verifier => prompt.push_str(
            "Inspect the delivered files with the available tools. Report which checks you could perform and \
             which need a shell. Post PASS @worker only if the available evidence meets the acceptance criteria, \
             or FAIL @worker with the missing evidence or exact issue.",
        ),
        Role::Monitor => prompt.push_str(
            "The swarm has gone quiet before the work is done. Read the board, name the blocker, and post a message that \
             wakes exactly the members that can move it again.",
        ),
    }
    prompt.push_str("\n\nWhen your turn ends, your final message is posted to the board.");
    prompt
}

/// One post rendered for a prompt.
pub(crate) fn render_post(post: &Post) -> String {
    let mut line = format!("#{} {} → {} [{}] ", post.seq, post.from, post.recipients(), post.kind.label());
    line.push_str(&post.text);
    line.push('\n');
    line
}

/// The board digest: the last posts, trimmed so a long run still fits a context window.
pub(crate) fn board_digest(posts: &[Post], limit: usize, per_post: usize) -> String {
    let start = posts.len().saturating_sub(limit);
    let mut digest = String::new();
    if start > 0 {
        digest.push_str(&format!("({start} earlier posts omitted)\n"));
    }
    for post in &posts[start..] {
        let mut text = post.text.trim().replace('\n', " ");
        if text.chars().count() > per_post {
            text = format!("{}…", text.chars().take(per_post).collect::<String>());
        }
        digest.push_str(&format!(
            "#{} {} → {} [{}] {}\n",
            post.seq,
            post.from,
            post.recipients(),
            post.kind.label(),
            text
        ));
    }
    digest
}

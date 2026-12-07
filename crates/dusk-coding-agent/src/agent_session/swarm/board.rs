//! The shared, append-only swarm board and the member records that read and post to it.
//!
//! Mirrors the Antigravity `/swarm` board: one ordered log, `@name` mentions are the only way to
//! address another member, and a member that has nothing to do parks in [`MemberState::Waiting`]
//! without spending tokens until a post mentions it.

use std::sync::Arc;

use pi_ai::{Message, Usage};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// What a member is for. The coordinator plans and judges, workers own files, the verifier runs
/// tests and reviews diffs, the monitor unblocks a stalled swarm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Coordinator,
    Worker,
    Verifier,
    Monitor,
}

impl Role {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Worker => "worker",
            Self::Verifier => "verifier",
            Self::Monitor => "monitor",
        }
    }

    /// The board mention that addresses every member of the role.
    pub(crate) fn group(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Worker => "workers",
            Self::Verifier => "verifiers",
            Self::Monitor => "monitor",
        }
    }

    pub(crate) fn is_verifier(self) -> bool {
        matches!(self, Self::Verifier)
    }
}

/// Antigravity's three member states. `Killed` is permanent: the coordinator adds a new member
/// instead of reviving one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemberState {
    Active,
    Waiting,
    Killed,
}

impl MemberState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Waiting => "WAITING",
            Self::Killed => "KILLED",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PostKind {
    Task,
    Assignment,
    Update,
    Question,
    Delivery,
    Verdict,
    Stall,
    Note,
    Report,
    User,
}

impl PostKind {
    /// Kinds that ask a member to do something. Every other post lands on the board for reading but
    /// wakes nobody, so relays and status notes cannot start a conversation.
    pub(crate) fn wakes(self) -> bool {
        matches!(
            self,
            Self::Task
                | Self::User
                | Self::Assignment
                | Self::Question
                | Self::Delivery
                | Self::Verdict
                | Self::Stall
                | Self::Report
        )
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Assignment => "assignment",
            Self::Update => "update",
            Self::Question => "question",
            Self::Delivery => "delivery",
            Self::Verdict => "verdict",
            Self::Stall => "stall",
            Self::Note => "note",
            Self::Report => "report",
            Self::User => "user",
        }
    }
}

/// One board post. `to` holds the resolved mentions, or `all` for a broadcast.
#[derive(Clone, Debug)]
pub(crate) struct Post {
    pub seq: u64,
    pub from: String,
    pub to: Vec<String>,
    pub kind: PostKind,
    pub text: String,
    /// Wall-clock milliseconds and the run-relative offset the UI prints.
    pub at_ms: u64,
    pub elapsed_ms: u64,
}

impl Post {
    pub(crate) fn addressed_to(&self, name: &str) -> bool {
        self.to.iter().any(|to| to == "all" || to == name)
    }

    pub(crate) fn recipients(&self) -> String {
        if self.to.is_empty() { "-".to_string() } else { self.to.join(" ") }
    }
}

/// The public brief a worker starts from: what it owns, what it must not touch, what done means.
#[derive(Clone, Debug, Default)]
pub(crate) struct Brief {
    pub owns: String,
    pub must_not_touch: String,
    pub done_when: String,
    pub instructions: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Member {
    pub name: String,
    pub role: Role,
    pub state: MemberState,
    pub brief: Brief,
    pub last_post: Option<u64>,
    /// How many times this worker has delivered its piece.
    pub deliveries: u32,
    /// When the current turn started, so a hung turn can be spotted.
    pub turn_started: Option<std::time::Instant>,
    pub working_on: String,
    pub turns: u32,
    pub usage: Usage,
    /// Board posts not yet read by this member.
    pub inbox: Vec<u64>,
    /// The member's own conversation, replayed on every turn.
    pub transcript: Vec<Message>,
    pub last_text: String,
    /// Whether the member posted through the board tool during its current turn.
    pub posted_in_turn: Option<String>,
    pub activity: Vec<String>,
    pub wake: Arc<Notify>,
    pub cancel: CancellationToken,
    pub killed_reason: Option<String>,
}

impl Member {
    pub(crate) fn new(name: &str, role: Role, brief: Brief, _model: &str, cancel: CancellationToken) -> Self {
        Self {
            name: name.to_string(),
            role,
            state: MemberState::Waiting,
            brief,
            last_post: None,
            deliveries: 0,
            turn_started: None,
            working_on: String::new(),
            turns: 0,
            usage: Usage::default(),
            inbox: Vec::new(),
            transcript: Vec::new(),
            last_text: String::new(),
            posted_in_turn: None,
            activity: Vec::new(),
            wake: Arc::new(Notify::new()),
            cancel,
            killed_reason: None,
        }
    }

    pub(crate) fn is_runnable(&self) -> bool {
        self.state == MemberState::Waiting && !self.inbox.is_empty()
    }

    pub(crate) fn note_activity(&mut self, text: impl Into<String>) {
        let text = text.into();
        if self.activity.last().is_some_and(|last| *last == text) {
            return;
        }
        self.activity.push(text);
        if self.activity.len() > 6 {
            self.activity.remove(0);
        }
    }
}

/// Standalone mentions in `text`, lowercased, first occurrence order, `all` kept.
///
/// A mention is `@` at a token boundary followed by `[A-Za-z0-9_-]`; email addresses inside a word
/// and fenced code are not mentions.
pub(crate) fn mentions(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let bytes = text.as_bytes();
    for (index, _) in text.match_indices('@') {
        let starts = index == 0 || !is_word(bytes[index - 1]);
        if !starts {
            continue;
        }
        let rest = &text[index + 1..];
        let len =
            rest.bytes().take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-').count();
        if len == 0 {
            continue;
        }
        let name = rest[..len].to_ascii_lowercase();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.'
}

/// Every `PASS @name` / `FAIL @name` in a verifier post, in order of first mention. A verifier
/// often reports several deliveries in one message, and each of them is a real verdict.
/// Verdict words count only as whole words (`BYPASS` is not one), a name binds to the nearest
/// verdict before it, and a FAIL for a name wins over any PASS for it in the same post.
pub(crate) fn verdicts(text: &str) -> Vec<(bool, String)> {
    let mut found: Vec<(bool, String)> = Vec::new();
    for line in text.lines() {
        let upper = line.to_ascii_uppercase();
        let bytes = upper.as_bytes();
        let mut marks: Vec<(usize, usize, bool)> = Vec::new();
        for (word, pass) in [("PASSED", true), ("PASS", true), ("FAILED", false), ("FAIL", false)] {
            let mut search = 0;
            while let Some(offset) = upper[search..].find(word) {
                let start = search + offset;
                let end = start + word.len();
                let before = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
                let after = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
                let overlaps = marks.iter().any(|(s, e, _)| start < *e && *s < end);
                if before && after && !overlaps {
                    marks.push((start, end, pass));
                }
                search = end;
            }
        }
        marks.sort_by_key(|(start, ..)| *start);
        for (index, (_, end, pass)) in marks.iter().enumerate() {
            let limit = marks.get(index + 1).map_or(line.len(), |(next, ..)| *next);
            let segment = &line[*end..limit];
            let Some(at) = segment.find('@') else { continue };
            let after = &segment[at + 1..];
            let len =
                after.bytes().take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-').count();
            if len == 0 {
                continue;
            }
            let name = after[..len].to_ascii_lowercase();
            match found.iter_mut().find(|(_, known)| *known == name) {
                Some(existing) => existing.0 &= *pass,
                None => found.push((*pass, name)),
            }
        }
    }
    found
}

/// What a member sees when rendering the board.
#[derive(Clone, Debug)]
pub(crate) struct PostView {
    pub seq: u64,
    pub from: String,
    pub to: Vec<String>,
    pub kind: PostKind,
    pub text: String,
    pub time: String,
}

#[derive(Clone, Debug)]
pub(crate) struct MemberView {
    pub name: String,
    pub role: Role,
    pub state: MemberState,
    pub turns: u32,
    pub last_post: Option<u64>,
    /// When the current turn started, so a hung turn can be spotted.
    pub turn_started: Option<std::time::Instant>,
    pub working_on: String,
    pub owns: String,
    pub done_when: String,
    pub killed_reason: Option<String>,
}

/// Everything the board panel and the status row need, without holding the run lock.
#[derive(Clone, Debug)]
pub(crate) struct SwarmSnapshot {
    pub id: String,
    pub title: String,
    pub phase: &'static str,
    pub post_count: usize,
    pub members: Vec<MemberView>,
    pub finished: bool,
    pub report: Option<String>,
    /// The coordinator's opening words, printed once in the transcript.
    pub announce: Option<String>,
    pub elapsed_ms: u64,
    pub errors: Vec<String>,
}

pub(crate) fn format_elapsed(ms: u64) -> String {
    let total = ms / 1000;
    format!("{:02}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_skip_words_and_code_and_resolve_groups() {
        assert_eq!(mentions("ping @parser and @Verifier-2 please"), vec!["parser", "verifier-2"]);
        assert_eq!(mentions("mail a@b.com stays whole"), Vec::<String>::new());
        assert_eq!(mentions("@all hands"), vec!["all"]);
        assert_eq!(mentions("@"), Vec::<String>::new());
    }

    #[test]
    fn a_post_addresses_all_or_a_named_member() {
        let post = Post {
            seq: 3,
            from: "worker".into(),
            to: vec!["all".into()],
            kind: PostKind::Update,
            text: String::new(),
            at_ms: 0,
            elapsed_ms: 0,
        };
        assert!(post.addressed_to("verifier"));
        let post = Post { to: vec!["verifier".into()], ..post };
        assert!(post.addressed_to("verifier"));
        assert!(!post.addressed_to("parser"));
    }

    #[test]
    fn a_parked_member_is_not_runnable() {
        let brief = Brief::default();
        let mut member =
            Member::new("parser", Role::Worker, brief, "opencode-go/deepseek-v4.1-flash", CancellationToken::new());
        assert!(!member.is_runnable());
        member.inbox.push(1);
        assert!(member.is_runnable());
        member.state = MemberState::Killed;
        assert!(!member.is_runnable());
    }
}

#[cfg(test)]
mod verdict_tests {
    use super::verdicts;

    #[test]
    fn verdicts_are_found_wherever_they_are_written() {
        assert_eq!(verdicts("PASS @parser"), vec![(true, "parser".to_string())]);
        assert_eq!(
            verdicts("Verified both.\n**1/2 — `PASS @conversions`** ok\n2/2 — FAIL @cli: bad exit"),
            vec![(true, "conversions".to_string()), (false, "cli".to_string())]
        );
    }

    #[test]
    fn passing_mentions_are_not_verdicts() {
        assert!(verdicts("@assembly may proceed once @parser lands").is_empty());
        assert!(verdicts("the PASS criterion is documented").is_empty());
        assert!(verdicts("BYPASS @cache for now").is_empty());
    }

    #[test]
    fn a_verdict_binds_to_its_own_name_and_fail_wins() {
        assert_eq!(verdicts("tests pass; FAIL @walls"), vec![(false, "walls".to_string())]);
        assert_eq!(verdicts("PASSED @ui"), vec![(true, "ui".to_string())]);
        assert_eq!(verdicts("PASS @api\nre-ran: FAIL @api"), vec![(false, "api".to_string())]);
    }
}

//! Swarm formatting, target resolution, and per-member actor loop helpers.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::ensure;
use pi_ai::Usage;
use tokio::sync::Notify;

use super::board::{Member, MemberState, MemberView, PostKind, Role};
use super::{State, Swarm, lock, turn};

/// The report the monitor ships when the coordinator did not write one: what was delivered, what was
/// verified, and what is still open.
pub(super) fn release_summary(state: &State) -> String {
    let mut shipped = String::new();
    let mut open = String::new();
    for member in &state.members {
        match (member.role, member.state, member.killed_reason.as_deref()) {
            (Role::Worker, MemberState::Killed, Some("front verified" | "piece frozen")) => {
                shipped.push_str(&format!(
                    "- `{}` — @{} delivered and verified\n",
                    dash(&member.brief.owns),
                    member.name
                ));
            }
            (Role::Worker, _, _) => {
                open.push_str(&format!("- @{} — `{}` not verified\n", member.name, dash(&member.brief.owns)));
            }
            _ => {}
        }
    }
    let mut report = String::from("The work that passed verification:\n");
    report.push_str(if shipped.is_empty() { "- nothing was verified\n" } else { &shipped });
    if !open.is_empty() {
        report.push_str("\nStill open:\n");
        report.push_str(&open);
    }
    report.push_str(&format!("\nBoard: {} posts. Same files stay on disk.", state.posts.len()));
    report
}

pub(super) fn member_view(member: &Member) -> MemberView {
    MemberView {
        name: member.name.clone(),
        role: member.role,
        state: member.state,
        turns: member.turns,
        last_post: member.last_post,
        turn_started: member.turn_started,
        working_on: member.working_on.clone(),
        owns: member.brief.owns.clone(),
        done_when: member.brief.done_when.clone(),
        killed_reason: member.killed_reason.clone(),
    }
}

pub(super) fn dash(text: &str) -> String {
    if text.trim().is_empty() { "unrestricted".to_string() } else { text.trim().to_string() }
}

pub(super) fn normalize_name(name: &str) -> anyhow::Result<String> {
    let name = name.trim().trim_start_matches('@').to_ascii_lowercase();
    ensure!(!name.is_empty(), "A member needs a name");
    ensure!(name.len() <= 32, "A member name is at most 32 characters");
    ensure!(
        name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "Member names use letters, numbers, '-' and '_'"
    );
    Ok(name)
}

/// `@workers` / `@verifiers` also match the group; a post never addresses its own sender.
pub(super) fn resolve_targets(members: &[Member], targets: &[String], from: &str) -> Vec<String> {
    let mut resolved = Vec::new();
    for target in targets {
        let lower = target.to_ascii_lowercase();
        if lower == from {
            continue;
        }
        if members.iter().any(|member| member.name.eq_ignore_ascii_case(&lower)) {
            if !resolved.contains(&lower) {
                resolved.push(lower);
            }
            continue;
        }
        if matches!(lower.as_str(), "workers" | "verifiers" | "monitor" | "coordinator") {
            if lower != from && !resolved.contains(&lower) {
                resolved.push(lower);
            }
            continue;
        }
        if lower == "all" && !resolved.contains(&lower) {
            resolved.push(lower);
        }
    }
    resolved
}

pub(super) fn group_matches(target: &str, role: Role) -> bool {
    target == role.group()
}

pub(super) fn millis_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as u64)
}

pub(super) async fn sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

pub(super) fn spawn_actor(swarm: Arc<Swarm>, name: String, wake: Arc<Notify>) {
    let owner = swarm.clone();
    owner.spawn(async move {
        loop {
            if swarm.cancelled() || swarm.orphaned() {
                return;
            }
            let runnable = {
                let state = lock(&swarm.state);
                let Some(index) = Swarm::member_index(&state, &name) else { return };
                let member = &state.members[index];
                if member.cancel.is_cancelled() || member.role == Role::Monitor {
                    return;
                }
                member.is_runnable()
            };
            if !runnable {
                tokio::select! {
                    () = swarm.cancel.cancelled() => return,
                    () = wake.notified() => {}
                    () = sleep(Duration::from_millis(400)) => {}
                }
                continue;
            }
            let role = {
                let state = lock(&swarm.state);
                Swarm::member_index(&state, &name).map(|index| state.members[index].role)
            };
            let _permit = match role {
                Some(Role::Worker) | Some(Role::Verifier) if swarm.max_parallel > 0 => {
                    tokio::select! {
                        () = swarm.cancel.cancelled() => return,
                        permit = swarm.lanes.clone().acquire_owned() => match permit {
                            Ok(permit) => Some(permit),
                            Err(_) => return,
                        },
                    }
                }
                _ => None,
            };
            if let Err(error) = turn::run_turn(&swarm, &name).await {
                swarm.record_error(format!("@{name}: {error:#}"));
                if name != "coordinator" && !swarm.cancelled() {
                    swarm.post(
                        "monitor",
                        PostKind::Question,
                        &format!("@{name} could not deliver this turn: {error:#}"),
                        Some(vec!["coordinator".into()]),
                    );
                }
                swarm.park(&name, "", Usage::default());
            }
        }
    });
}

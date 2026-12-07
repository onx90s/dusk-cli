use super::*;

fn member(name: &str, role: Role) -> Member {
    Member::new(name, role, Brief::default(), "opencode-go/deepseek-v4.1-flash", CancellationToken::new())
}

#[test]
fn names_are_normalized_and_checked() {
    assert_eq!(normalize_name("@Parser").expect("name"), "parser");
    assert!(normalize_name("fix-1").is_ok());
    assert!(normalize_name("two words").is_err());
    assert!(normalize_name("").is_err());
}

#[test]
fn a_post_never_addresses_its_sender_and_groups_expand() {
    let members = vec![
        member("coordinator", Role::Coordinator),
        member("parser", Role::Worker),
        member("verifier", Role::Verifier),
    ];
    let targets = resolve_targets(&members, &["workers".into(), "parser".into(), "worker".into()], "parser");
    assert_eq!(targets, vec!["workers".to_string()]);
    let targets = resolve_targets(&members, &["all".into()], "verifier");
    assert_eq!(targets, vec!["all".to_string()]);
}

#[test]
fn a_delivery_always_reaches_a_live_verifier() {
    let members = vec![member("verifier", Role::Verifier), member("parser", Role::Worker)];
    let targets = resolve_targets(&members, &["coordinator".into()], "parser");
    assert_eq!(targets, vec!["coordinator".to_string()]);
    assert!(group_matches("verifiers", Role::Verifier));
}

#[test]
fn counts_each_turn_once_and_retires_a_worker_before_the_next_turn() {
    let swarm = Swarm::new("test".into(), None, Weak::new(), "test", Model::default(), ThinkingLevel::Off);
    let mut worker = member("parser", Role::Worker);
    worker.turns = turn_cap(Role::Worker) - 1;
    lock(&swarm.state).members.push(worker);
    assert!(swarm.activate("parser").is_some());

    let usage = Usage { total_tokens: 12, ..Usage::default() };
    swarm.park("parser", "done", usage);
    swarm.park("parser", "", usage);
    assert_eq!(lock(&swarm.state).members[0].turns, turn_cap(Role::Worker));
    assert!(swarm.activate("parser").is_none());

    let state = lock(&swarm.state);
    assert_eq!(state.members[0].state, MemberState::Killed);
    assert_eq!(state.members[0].killed_reason.as_deref(), Some("turn limit reached"));
    assert_eq!(state.total_tokens, 12);
    assert!(state.posts.iter().any(|post| post.kind == PostKind::Question));
}

#[test]
fn deliveries_and_verdicts_leave_the_coordinator_parked() {
    let swarm = Swarm::new("test".into(), None, Weak::new(), "test", Model::default(), ThinkingLevel::Off);
    {
        let mut state = lock(&swarm.state);
        for (name, role) in [("coordinator", Role::Coordinator), ("parser", Role::Worker), ("verifier", Role::Verifier)]
        {
            let mut member = member(name, role);
            member.state = MemberState::Waiting;
            state.members.push(member);
        }
    }
    swarm.post("parser", PostKind::Delivery, "Done @coordinator, parser.rs is ready", None);
    swarm.post("verifier", PostKind::Verdict, "FAIL @parser: tests break. cc @coordinator", None);
    let state = lock(&swarm.state);
    let inbox = |name: &str| state.members.iter().find(|member| member.name == name).unwrap().inbox.len();
    assert_eq!(inbox("coordinator"), 0);
    assert_eq!((inbox("verifier"), inbox("parser")), (1, 1));
}

#[test]
fn the_coordinator_plans_deep_and_then_runs_lighter() {
    let model = Model { reasoning: true, ..Model::default() };
    let swarm = Swarm::new("test".into(), None, Weak::new(), "test", model, ThinkingLevel::Max);
    assert_eq!(swarm.thinking_for(Role::Coordinator, true), ThinkingLevel::Max);
    assert_ne!(swarm.thinking_for(Role::Coordinator, false), ThinkingLevel::Max);
}

#[test]
fn a_full_board_stops_with_one_final_post() {
    let swarm = Swarm::new("test".into(), None, Weak::new(), "test", Model::default(), ThinkingLevel::Off);
    for _ in 0..=MAX_POSTS {
        swarm.post("operator", PostKind::Note, "fixture", None);
    }
    let state = lock(&swarm.state);
    assert!(state.finished && swarm.cancelled());
    assert_eq!(state.posts.len(), MAX_POSTS + 1);
    assert_eq!(state.posts.last().unwrap().text, "Swarm stopped: the board reached its post limit");
}

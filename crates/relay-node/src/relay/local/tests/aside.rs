//! A process under Aside's daemon is no one chat, never the person, and
//! never a session whose tag it inherited.
use super::*;

const DAEMON: i32 = 700;

fn aside_world() -> World {
    let world = world();
    world.table.insert(
        DAEMON,
        FakeProcess {
            executable: Some("/Users/me/Library/x/aside-daemon".into()),
            ..process(1, 200)
        },
    );
    world.table.insert(710, process(DAEMON, 210));
    world.table.insert(720, process(710, 220));
    world
}

#[test]
fn a_process_under_asides_daemon_is_unattributed_not_the_person() {
    let world = aside_world();
    for pid in [DAEMON, 710, 720] {
        assert!(
            matches!(world.sessions.caller(pid), Err(CallerMiss::Unattributed)),
            "{pid}"
        );
    }
    // Aside opened from inside a Claude Code session is still not it.
    world.table.insert(
        DAEMON,
        FakeProcess {
            executable: Some("/Users/me/Library/x/aside-daemon".into()),
            ..process(310, 200)
        },
    );
    assert!(matches!(
        world.sessions.caller(720),
        Err(CallerMiss::Unattributed)
    ));
}

#[test]
fn a_tag_inherited_through_aside_names_nobody() {
    let world = aside_world();
    for (name, value) in [
        ("CODEX_THREAD_ID", THREAD),
        ("AGENT_RELAY_OPENCODE_SESSION", "ses_exact"),
        ("GROK_SESSION_ID", THREAD),
    ] {
        world.table.insert(
            720,
            FakeProcess {
                environment: HashMap::from([(name.to_string(), value.to_string())]),
                ..process(710, 220)
            },
        );
        assert!(
            matches!(world.sessions.caller(720), Err(CallerMiss::Unattributed)),
            "{name}"
        );
    }
}

#[test]
fn an_aside_chat_is_never_activated_by_itself() {
    let world = world();
    let row = DiscoveredSession {
        target: Target::new(SessionKind::Aside, "yowN_0123-abcdeF"),
        title: "Plan a trip".into(),
        directory: Some("/code/relay".into()),
        updated_at_ms: None,
        holder: None,
        host: None,
        live: true,
    };
    assert!(!world.sessions.auto_activates(&row));
}

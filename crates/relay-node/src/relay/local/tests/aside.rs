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

/// A session the daemon itself started is that session, whatever it claims.
#[test]
fn a_session_asides_daemon_started_cannot_claim_a_chat() {
    const CHAT: &str = "yowN_0123-abcdeF";
    let mut world = world();
    let aside = &mut world.sessions.config.aside;
    aside.platform = crate::relay::aside::Platform::MacOs;
    let executable = aside.daemons.join("x/aside-daemon");
    let account = aside.state.join("u/0");
    std::fs::create_dir_all(&account).unwrap();
    let db = rusqlite::Connection::open(account.join("state.db")).unwrap();
    db.execute_batch(crate::relay::aside::program_tests::SCHEMA)
        .unwrap();
    db.execute(
        "INSERT INTO sessions (id, title, trigger, status) VALUES \
         (?1, 'Plan a trip', '{\"type\":\"user\",\"source\":\"new-tab\"}', 'running')",
        [CHAT],
    )
    .unwrap();
    db.execute(
        "INSERT INTO session_turns (session_id, user_message, started_at) VALUES (?1, '[]', 1)",
        [CHAT],
    )
    .unwrap();
    world
        .table
        .trusted_aside
        .lock()
        .unwrap()
        .insert(executable.clone());
    world.table.insert(
        DAEMON,
        FakeProcess {
            executable: Some(executable),
            ..process(1, 200)
        },
    );
    // Aside's own bridge is nobody else, so its claim is checked and holds.
    world.table.insert(710, process(DAEMON, 210));
    assert!(world.sessions.aside_bridge_session(710, CHAT).is_some());
    // Claude Code, started by the daemon just as directly.
    world.table.insert(300, process(DAEMON, 100));
    assert_eq!(world.sessions.caller(300).unwrap().target.id, CLAUDE);
    assert!(world.sessions.aside_bridge_session(300, CHAT).is_none());
}

//! Agent Relay's Codex hook in every shared Codex home: installed into a
//! shared `~/.codex-2`, taken out again once it is unshared, and never
//! written into a home that is not shared.

use super::*;
use crate::relay::agents::SettingsExtension;
use crate::relay::codex::stop_hook::{SandboxRules, EVENTS, RULES_HEADER, SETTING, SUBCOMMAND};
use serde_json::{json, Value};

/// What trusting the hook adds to a home's `config.toml` in these tests,
/// as Codex's app-server would.
const TRUST_TABLE: &str = "\n[hooks.state.\"hooks.json:stop:0:0\"]\ntrusted_hash = \"sha256:1\"\n";

fn ours() -> String {
    CodexStopHookSettings::command_for(Path::new("/Apps/Agent Relay.app/probe"), false)
}

/// A person's folder with the default home `.codex` and the `.codex-2` and
/// `.codex-3` homes beside it, each signed in.
struct World {
    _temp: tempfile::TempDir,
    default: PathBuf,
    second: PathBuf,
    third: PathBuf,
    app_data: PathBuf,
    homes: CodexHomes,
    hooks: Arc<HomeHooks>,
    /// Each home the hook was trusted in.
    trusted: Arc<Mutex<Vec<PathBuf>>>,
}

fn world() -> World {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let [default, second, third] = [".codex", ".codex-2", ".codex-3"].map(|name| {
        let home = root.join(name);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("auth.json"), "{}").unwrap();
        home
    });
    let homes = CodexHomes::at(Some(root.join("relay/codex-homes.json")), Vec::new());
    let app_data = root.join("app-data");
    let hooks = Arc::new(HomeHooks::new(
        default.clone(),
        Arc::new(StopHookInbox::default()),
        Some(app_data.clone()),
    ));
    World {
        _temp: temp,
        default,
        second,
        third,
        app_data,
        homes,
        hooks,
        trusted: Arc::default(),
    }
}

/// The default home's settings, bringing the hook to every other shared
/// home; trust and untrust edit each home's `config.toml` as Codex's
/// app-server does.
fn settings(world: &World) -> CodexStopHookSettings {
    let trusted = world.trusted.clone();
    CodexStopHookSettings::new(
        world.default.clone(),
        ours(),
        None,
        world.hooks.default_inbox().clone(),
    )
    .with_sandbox_rules(SandboxRules {
        probe: PathBuf::from("/Apps/Agent Relay.app/probe"),
        socket: PathBuf::from("/Users/me/Library/Application Support/x/run/relay.sock"),
    })
    .with_state_dir(world.app_data.clone())
    .with_trust(move |home, _| {
        trusted.lock().unwrap().push(home.to_path_buf());
        let config = home.join("config.toml");
        let mut text = std::fs::read_to_string(&config).unwrap_or_default();
        if !text.contains(TRUST_TABLE) {
            text.push_str(TRUST_TABLE);
            std::fs::write(&config, text).unwrap();
        }
        Ok(())
    })
    .with_untrust(|home, _, edit| {
        edit()?;
        let config = home.join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, text.replace(TRUST_TABLE, "")).unwrap();
        Ok(())
    })
    .with_other_homes(world.homes.clone(), world.hooks.clone())
}

/// Every file under `dir`, relative, with its bytes.
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).unwrap().flatten() {
            let path = entry.path();
            let name = path.strip_prefix(dir).unwrap().display().to_string();
            if path.is_dir() {
                files.push((format!("{name}/"), Vec::new()));
                stack.push(path);
            } else {
                files.push((name, std::fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

/// Whether `home`'s `hooks.json` runs this build's hook for every event,
/// with its sandbox rules and trust beside it.
fn has_hook(home: &Path) -> bool {
    let Ok(bytes) = std::fs::read(home.join("hooks.json")) else {
        return false;
    };
    let hooks: Value = serde_json::from_slice(&bytes).unwrap();
    EVENTS
        .iter()
        .all(|event| hooks["hooks"][*event][0]["hooks"][0]["command"] == json!(ours()))
        && std::fs::read_to_string(home.join("rules/agent-relay.rules"))
            .is_ok_and(|rules| rules.starts_with(RULES_HEADER))
        && std::fs::read_to_string(home.join("config.toml"))
            .is_ok_and(|config| config.contains(TRUST_TABLE))
}

fn unshare(world: &World, home: &Path) {
    world
        .homes
        .set_shared(home.to_str().unwrap(), false, &world.default)
        .unwrap();
}

/// A profile build's join hook matches that profile's own MCP entry in
/// every shared home, as in the default one.
#[test]
fn every_shared_home_gets_the_join_matcher_for_this_builds_mcp_entry() {
    let world = world();
    let settings = settings(&world).with_mcp_server("agent-relay-alpha".into());
    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    for home in [&world.default, &world.second, &world.third] {
        let hooks: Value =
            serde_json::from_slice(&std::fs::read(home.join("hooks.json")).unwrap()).unwrap();
        assert_eq!(
            hooks["hooks"][super::super::QUESTION_EVENT][0]["matcher"],
            "^(request_user_input(_async)?|mcp__agent[-_]relay[-_]alpha__join_relay)$",
            "{}",
            home.display()
        );
    }
}

#[test]
fn the_hook_is_installed_in_a_shared_home_and_removed_when_it_is_unshared() {
    let world = world();
    let before = tree(&world.second);
    let settings = settings(&world);

    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    assert!(has_hook(&world.default));
    assert!(has_hook(&world.second));
    assert!(world.trusted.lock().unwrap().contains(&world.second));
    // Each home its own inbox, each ready on its own.
    let second = world.hooks.inbox(&world.second);
    assert!(world.hooks.default_inbox().is_ready());
    assert!(second.is_ready());
    assert!(second.ready_for(Some(&world.second)));
    assert!(!second.ready_for(None));
    assert!(!world.hooks.default_inbox().ready_for(Some(&world.second)));
    assert!(Arc::ptr_eq(
        &world.hooks.for_claim(Some(&world.second)).unwrap(),
        &second
    ));
    // Codex's own `config.toml` did not exist: it is noted per home.
    assert!(home_dir(&world.app_data, &world.second)
        .join(super::super::CONFIG_CREATED)
        .exists());

    // A pass with nothing changed trusts nothing again.
    let trusted = world.trusted.lock().unwrap().len();
    settings.reclaim();
    assert_eq!(world.trusted.lock().unwrap().len(), trusted);

    unshare(&world, &world.second);
    settings.reclaim();
    assert_eq!(tree(&world.second), before, "left as it was");
    assert!(!second.is_ready());
    assert!(world.hooks.for_claim(Some(&world.second)).is_none());
    assert!(installed_homes(&world.app_data)
        .iter()
        .all(|(_, home)| *home != world.second));
    // The default home keeps its hook.
    assert!(has_hook(&world.default));
    assert!(world.hooks.default_inbox().is_ready());

    // Shared again: the hook comes back.
    world
        .homes
        .set_shared(world.second.to_str().unwrap(), true, &world.default)
        .unwrap();
    settings.reclaim();
    assert!(has_hook(&world.second));
    assert!(second.is_ready());
}

#[test]
fn an_unshared_home_is_untouched() {
    let world = world();
    unshare(&world, &world.third);
    // A copy of a home can carry a hook of Agent Relay's: it stays as it is.
    std::fs::write(
        world.third.join("hooks.json"),
        serde_json::to_vec(&json!({"hooks": {"Stop": [{"hooks": [{"type": "command",
            "command": ours(), "timeout": 10}]}]}}))
        .unwrap(),
    )
    .unwrap();
    let before = tree(&world.third);
    let settings = settings(&world);

    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    settings.refresh();
    settings.reclaim();
    assert_eq!(tree(&world.third), before);
    assert!(!world.trusted.lock().unwrap().contains(&world.third));
    assert!(world.hooks.for_claim(Some(&world.third)).is_none());
    assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
    assert_eq!(tree(&world.third), before);
    assert!(world.third.join("hooks.json").exists());
}

#[test]
fn turning_the_hook_off_takes_it_out_of_every_home() {
    let world = world();
    let before = tree(&world.second);
    let settings = settings(&world);
    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    assert!(has_hook(&world.second) && has_hook(&world.third));

    assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
    assert_eq!(tree(&world.second), before);
    assert!(!has_hook(&world.third));
    assert!(!world.hooks.inbox(&world.second).is_ready());
    // Off stays off: a pass puts nothing back.
    settings.refresh();
    settings.reclaim();
    assert_eq!(tree(&world.second), before);
}

#[test]
fn a_hook_call_naming_an_unknown_or_relative_home_gets_no_inbox() {
    let world = world();
    let settings = settings(&world);
    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    let default = world.hooks.default_inbox();
    assert!(Arc::ptr_eq(&world.hooks.for_claim(None).unwrap(), default));
    assert!(Arc::ptr_eq(
        &world.hooks.for_claim(Some(&world.default)).unwrap(),
        default
    ));
    assert!(world
        .hooks
        .for_claim(Some(&world.default.with_file_name(".codex-work")))
        .is_none());
    assert!(world.hooks.for_claim(Some(Path::new(".codex-2"))).is_none());
    // The same home by another path to it.
    let link = world.default.with_file_name("second-link");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&world.second, &link).unwrap();
        assert!(Arc::ptr_eq(
            &world.hooks.for_claim(Some(&link)).unwrap(),
            &world.hooks.inbox(&world.second)
        ));
    }
}

#[test]
fn the_default_home_alone_is_unchanged() {
    let world = world();
    for home in [&world.second, &world.third] {
        unshare(&world, home);
    }
    let settings = settings(&world);
    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    assert!(has_hook(&world.default));
    assert_eq!(*world.trusted.lock().unwrap(), vec![world.default.clone()]);
    assert!(!world.app_data.join(HOMES_DIR).exists());
    assert!(std::fs::read_to_string(world.default.join("hooks.json"))
        .unwrap()
        .contains(SUBCOMMAND));
}

#[test]
fn with_no_default_home_a_shared_home_still_gets_the_hook() {
    let world = world();
    std::fs::remove_dir_all(&world.default).unwrap();
    unshare(&world, &world.third);
    let settings = settings(&world);
    assert_eq!(settings.default_on(), vec![SETTING]);
    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    assert!(has_hook(&world.second));
    assert!(world.hooks.inbox(&world.second).is_ready());
    assert!(!world.default.exists(), "no default home is made");
    assert!(!world.hooks.default_inbox().is_ready());
    assert_eq!(settings.get()[SETTING], json!(true));
    assert!(settings.default_on().is_empty());
    assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
    assert!(!has_hook(&world.second));
    assert_eq!(settings.get()[SETTING], json!(false));
}

#[test]
fn a_home_the_hook_was_put_in_that_is_now_the_default_keeps_it() {
    let world = world();
    unshare(&world, &world.third);
    assert_eq!(settings(&world).set(SETTING, &json!(true)), Some(Ok(())));
    assert!(has_hook(&world.second));
    // The core now runs with `CODEX_HOME=~/.codex-2`, the same app data.
    let trusted = world.trusted.clone();
    let settings = CodexStopHookSettings::new(
        world.second.clone(),
        ours(),
        None,
        Arc::new(StopHookInbox::default()),
    )
    .with_sandbox_rules(SandboxRules {
        probe: PathBuf::from("/Apps/Agent Relay.app/probe"),
        socket: PathBuf::from("/Users/me/Library/Application Support/x/run/relay.sock"),
    })
    .with_state_dir(world.app_data.clone())
    .with_trust(move |home, _| {
        trusted.lock().unwrap().push(home.to_path_buf());
        Ok(())
    })
    .with_untrust(|_, _, _| panic!("the default home's hook is never taken out"))
    .with_other_homes(
        world.homes.clone(),
        Arc::new(HomeHooks::new(
            world.second.clone(),
            Arc::new(StopHookInbox::default()),
            Some(world.app_data.clone()),
        )),
    );
    unshare(&world, &world.default);
    settings.refresh();
    settings.reclaim();
    assert!(has_hook(&world.second));
    assert!(installed_homes(&world.app_data)
        .iter()
        .all(|(_, home)| *home != world.second));
}

#[test]
fn unreadable_sharing_choices_write_no_home() {
    let world = world();
    unshare(&world, &world.second);
    let before = tree(&world.second);
    // The saved choices (`.codex-2` unshared) cannot be decoded: that is
    // not every home shared by default.
    let choices = world
        .default
        .parent()
        .unwrap()
        .join("relay/codex-homes.json");
    std::fs::write(&choices, "{ not json").unwrap();
    let settings = settings(&world);
    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    settings.reclaim();
    assert_eq!(tree(&world.second), before);
    assert!(!has_hook(&world.third));
    assert!(installed_homes(&world.app_data).is_empty());
}

#[cfg(unix)]
#[test]
fn a_home_sharing_another_homes_hook_file_is_cleaned_once_that_file_is_free() {
    let world = world();
    // `.codex-3`'s `hooks.json` is `.codex-2`'s, by a link.
    std::fs::write(world.second.join("hooks.json"), "{}").unwrap();
    std::os::unix::fs::symlink(
        world.second.join("hooks.json"),
        world.third.join("hooks.json"),
    )
    .unwrap();
    let settings = settings(&world);
    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    assert!(has_hook(&world.second) && has_hook(&world.third));
    // Unshared, `.codex-3` keeps its record and `.codex-2` its hook.
    unshare(&world, &world.third);
    settings.reclaim();
    assert!(has_hook(&world.second));
    assert!(installed_homes(&world.app_data)
        .iter()
        .any(|(_, home)| *home == world.third));
    // Off: both are taken out, `.codex-3`'s own rules included. (Its trust
    // is cleared only while the shared file still holds the hook, as
    // `remove` does in any home; with the entries gone it runs nothing.)
    assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
    for home in [&world.second, &world.third] {
        assert!(!home.join("rules/agent-relay.rules").exists(), "{home:?}");
    }
    assert!(!std::fs::read_to_string(world.second.join("config.toml"))
        .unwrap_or_default()
        .contains(TRUST_TABLE));
    assert!(installed_homes(&world.app_data).is_empty());
}

#[test]
fn turning_the_hook_off_applies_even_with_unreadable_choices() {
    let world = world();
    let settings = settings(&world);
    assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
    for home in [&world.second, &world.third] {
        assert!(has_hook(home));
        assert!(world.hooks.inbox(home).is_ready());
    }
    let choices = world
        .default
        .parent()
        .unwrap()
        .join("relay/codex-homes.json");
    std::fs::create_dir_all(choices.parent().unwrap()).unwrap();
    std::fs::write(&choices, "{ not json").unwrap();
    assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
    for home in [&world.second, &world.third] {
        assert!(!has_hook(home), "{home:?}");
        assert!(!home.join("rules/agent-relay.rules").exists(), "{home:?}");
        assert!(!world.hooks.inbox(home).is_ready(), "{home:?}");
        assert!(world.hooks.for_claim(Some(home)).is_none(), "{home:?}");
    }
    assert!(installed_homes(&world.app_data).is_empty());
}

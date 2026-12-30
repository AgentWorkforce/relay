use super::provider_hook::{provider_hook_target_at, ProviderHookTarget};
use super::*;
use std::collections::HashMap;

const PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>
	<string>Agent Relay</string>
	<key>CFBundleIdentifier</key>
	<string>com.example.desktop</string>
</dict>
</plist>
"#;

struct Fixture {
    root: tempfile::TempDir,
    env: HashMap<String, String>,
}

impl Fixture {
    fn new() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        // A default socket too long for its data directory falls back
        // under `$TMPDIR`, kept inside the fixture.
        let mut env = HashMap::new();
        env.insert(
            "XDG_DATA_HOME".to_string(),
            root.path().join("data").display().to_string(),
        );
        env.insert("TMPDIR".to_string(), root.path().display().to_string());
        Fixture { root, env }
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("h")
    }

    fn lookup<T>(&self, executable: Option<PathBuf>, run: impl FnOnce(&Lookup) -> T) -> T {
        let home = self.home();
        let env = |key: &str| self.env.get(key).cloned();
        run(&Lookup {
            home: &home,
            env: &env,
            executable,
            uid: 501,
        })
    }

    fn data_base(&self) -> PathBuf {
        let env = |key: &str| self.env.get(key).cloned();
        app_store::default_data_dir(&env, &self.home())
            .parent()
            .unwrap()
            .to_path_buf()
    }

    /// The default socket of the build whose data directory is
    /// `name` under the fixture's data folder.
    fn default_socket(&self, name: &str) -> PathBuf {
        let env = |key: &str| self.env.get(key).cloned();
        default_socket(&env, &self.data_base().join(name), 501)
    }

    /// The hook target of `probe`, in the fixture's environment.
    fn hook(&self, probe: Option<&Path>, legacy_dev: bool) -> Option<ProviderHookTarget> {
        let env = |key: &str| self.env.get(key).cloned();
        provider_hook_target_at(&self.home(), probe, legacy_dev, &env)
    }

    /// `default_socket` as a hook finds it: for this process's user.
    fn hook_default_socket(&self, name: &str) -> PathBuf {
        let env = |key: &str| self.env.get(key).cloned();
        default_socket(
            &env,
            &self.data_base().join(name),
            crate::relay::peer::current_uid(),
        )
    }

    fn pointer(&self, name: &str, socket: &Path) {
        let directory = pointer_directory(&self.home());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(name), format!("{}\n", socket.display())).unwrap();
    }

    fn file(&self, path: &Path, text: &str) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        path.to_path_buf()
    }

    /// A bare probe outside any bundle, with no sidecar.
    fn loose_probe(&self) -> PathBuf {
        self.file(&self.root.path().join("bin/agent-relay-probe"), "")
    }

    /// A probe inside `<App>.app` whose bundle id is `identifier`.
    fn bundled_probe(&self, identifier: &str) -> PathBuf {
        let app = self.root.path().join("Applications/Some App.app");
        self.file(
            &app.join("Contents/Info.plist"),
            &PLIST.replace("com.example.desktop", identifier),
        );
        self.file(&app.join("Contents/Helpers/Some App Helper"), "")
    }

    fn socket(&self, executable: Option<PathBuf>) -> Result<PathBuf, String> {
        self.lookup(executable, |lookup| {
            lookup.socket().map_err(|error| error.to_string())
        })
    }
}

#[test]
fn a_managed_provider_hook_uses_its_private_home_and_dev_pointer() {
    let fixture = Fixture::new();
    let home = fixture.home();
    let stock = fixture.root.path().join("stock.sock");
    let dev = fixture.root.path().join("dev.sock");
    fixture.pointer("relay-socket", &stock);
    fixture.pointer("relay-socket.dev", &dev);
    let data = fixture.root.path().join("com.agentrelay.desktop.dev");
    let clients = data.join("mcp/clients");
    std::fs::create_dir_all(&clients).unwrap();
    let probe = fixture.file(&data.join("mcp/bin").join(DEVELOPMENT_PROBE_STEM), "");
    fixture.file(
        &install_record(&probe).unwrap(),
        &serde_json::json!({"app_data_dir": data, "provider_home": clients}).to_string(),
    );
    let target = fixture.hook(Some(&probe), false).unwrap();
    assert_eq!(target.home, clients);
    assert_eq!(target.socket.as_deref(), Some(dev.as_path()));
    #[cfg(unix)]
    {
        let alias = fixture.root.path().join("alias");
        std::os::unix::fs::symlink(&data, &alias).unwrap();
        let invoked = alias.join(probe.strip_prefix(&data).unwrap());
        let target = fixture.hook(Some(&invoked), false).unwrap();
        assert_eq!(target.home, clients);
        assert_eq!(target.socket.as_deref(), Some(dev.as_path()));
    }
    let production = fixture.hook(Some(&fixture.loose_probe()), false).unwrap();
    assert_eq!(production.home, home);
    assert_eq!(production.socket.as_deref(), Some(stock.as_path()));
    let legacy = fixture.hook(None, true).unwrap();
    assert_eq!(legacy.home, home);
    assert_eq!(legacy.socket.as_deref(), Some(dev.as_path()));
}

#[test]
fn a_hook_with_unreadable_bundle_metadata_never_asks_production() {
    let fixture = Fixture::new();
    let stock = fixture.hook_default_socket("com.agentrelay.desktop");
    fixture.file(&stock, "");
    fixture.pointer("relay-socket", &stock);
    let probe = fixture.bundled_probe("com.agentrelay.desktop.acme");
    let plist = probe.parent().unwrap().parent().unwrap().join("Info.plist");
    let link = fixture.root.path().join("agent-relay-probe");
    std::os::unix::fs::symlink(&probe, &link).unwrap();

    std::fs::remove_file(&plist).unwrap();
    assert!(fixture.hook(Some(&probe), false).is_none());
    assert!(fixture.hook(Some(&link), false).is_none());
    fixture.file(&plist, "<plist><dict/></plist>");
    assert!(fixture.hook(Some(&probe), false).is_none());
    std::fs::write(&plist, [0xff]).unwrap();
    assert!(fixture.hook(Some(&probe), false).is_none());

    // A loose helper still uses production, and a valid install record
    // still takes precedence over bundle discovery.
    let loose = fixture.hook(Some(&fixture.loose_probe()), false).unwrap();
    assert_eq!(loose.socket.as_deref(), Some(stock.as_path()));
    let profile = fixture.root.path().join("acme.sock");
    fixture.pointer("relay-socket.acme", &profile);
    let data = fixture.data_base().join("com.agentrelay.desktop.acme");
    fixture.file(
        &install_record(&probe).unwrap(),
        &serde_json::json!({"app_data_dir": data}).to_string(),
    );
    let target = fixture.hook(Some(&link), false).unwrap();
    assert_eq!(target.socket.as_deref(), Some(profile.as_path()));
}

#[test]
fn a_bundled_profile_hook_uses_only_its_profile_pointer() {
    let fixture = Fixture::new();
    let home = fixture.home();
    let stock = fixture.root.path().join("stock.sock");
    let profile = fixture.root.path().join("aae2e.sock");
    fixture.pointer("relay-socket", &stock);
    let probe = fixture.bundled_probe("com.agentrelay.desktop.aae2e");

    let missing = fixture.hook(Some(&probe), false).unwrap();
    assert!(missing.socket.is_none(), "profile must not use production");

    fixture.pointer("relay-socket.aae2e", &profile);
    let target = fixture.hook(Some(&probe), false).unwrap();
    assert_eq!(target.home, home);
    assert_eq!(target.socket.as_deref(), Some(profile.as_path()));

    let production = fixture.bundled_probe("com.agentrelay.desktop");
    let target = fixture.hook(Some(&production), false).unwrap();
    assert_eq!(target.socket.as_deref(), Some(stock.as_path()));
}

#[test]
fn a_hook_without_a_pointer_asks_only_its_own_builds_default_socket() {
    let fixture = Fixture::new();
    // Agent Relay is running, pointer and socket both.
    let stock = fixture.hook_default_socket("com.agentrelay.desktop");
    fixture.file(&stock, "");
    fixture.pointer("relay-socket", &stock);
    let socket_of = |probe: &Path| fixture.hook(Some(probe), false).unwrap().socket;

    // A bundled profile build with neither: nothing, never Agent Relay's.
    let bundled = fixture.bundled_probe("com.agentrelay.desktop.aae2e");
    assert_eq!(socket_of(&bundled), None);
    // Its own default socket answers when its pointer is missing.
    let own = fixture.hook_default_socket("com.agentrelay.desktop.aae2e");
    fixture.file(&own, "");
    assert_eq!(socket_of(&bundled), Some(own));
    // Its pointer still comes first.
    fixture.pointer("relay-socket.aae2e", Path::new("/aae2e/relay.sock"));
    assert_eq!(
        socket_of(&bundled).as_deref(),
        Some(Path::new("/aae2e/relay.sock"))
    );

    // A profile named only by its alias keeps its data beside Agent
    // Relay's.
    let bin = fixture.root.path().join("bin");
    let alias = fixture.file(&bin.join("agent-relay-probe-acme"), "");
    assert_eq!(socket_of(&alias), None);
    let acme = fixture.hook_default_socket("com.agentrelay.desktop.acme");
    fixture.file(&acme, "");
    assert_eq!(socket_of(&alias), Some(acme));
    // A hashed id does not name its directory: its pointer only.
    let hashed = fixture.file(&bin.join("agent-relay-probe-_0123456789ab"), "");
    assert_eq!(
        fixture.hook(Some(&hashed), false).unwrap().build,
        Build::Profile("_0123456789ab".into())
    );
    assert_eq!(socket_of(&hashed), None);

    // Agent Relay's own hook does the same with its own socket.
    std::fs::remove_file(pointer_directory(&fixture.home()).join("relay-socket")).unwrap();
    assert_eq!(socket_of(&fixture.loose_probe()), Some(stock));
}

#[test]
fn a_dev_provider_hook_never_falls_back_to_production() {
    let fixture = Fixture::new();
    let home = fixture.home();
    fixture.pointer("relay-socket", &fixture.root.path().join("stock.sock"));
    let data = fixture.root.path().join("com.agentrelay.desktop.dev");
    let probe = fixture.file(&data.join("mcp/bin").join(DEVELOPMENT_PROBE_STEM), "");
    let record = install_record(&probe).unwrap();
    assert!(fixture.hook(Some(&probe), false).is_none());
    fixture.file(
        &record,
        &serde_json::json!({"app_data_dir": data, "provider_home": home}).to_string(),
    );
    assert!(fixture.hook(Some(&probe), false).is_none());
    let clients = data.join("mcp/clients");
    std::fs::create_dir_all(&clients).unwrap();
    fixture.file(
        &record,
        &serde_json::json!({"app_data_dir": data, "provider_home": clients}).to_string(),
    );
    let target = fixture.hook(Some(&probe), false).unwrap();
    assert_eq!(target.home, clients);
    assert!(target.socket.is_none());
}

#[test]
fn an_explicit_socket_wins_over_every_default() {
    let socket = resolve(Some(Path::new("/s/relay.sock")), Some(&Build::Development));
    assert_eq!(socket.unwrap(), Path::new("/s/relay.sock"));
}

#[test]
fn the_environment_names_the_socket_before_the_install() {
    let mut fixture = Fixture::new();
    let probe = fixture.bundled_probe("com.example.desktop");
    fixture.pointer("relay-socket", Path::new("/stock/relay.sock"));
    fixture
        .env
        .insert(SOCKET_ENV.into(), " /env/relay.sock \n".into());
    assert_eq!(
        fixture.socket(Some(probe.clone())).unwrap(),
        Path::new("/env/relay.sock")
    );
    fixture
        .env
        .insert(SOCKET_ENV.into(), "relative.sock".into());
    assert_eq!(
        fixture.socket(Some(probe.clone())).unwrap_err(),
        "AGENT_RELAY_SOCKET must be an absolute path to a session socket, got relative.sock."
    );
    // An empty value is not set.
    fixture.env.insert(SOCKET_ENV.into(), " ".into());
    assert_ne!(
        fixture.socket(Some(probe)).ok().as_deref(),
        Some(Path::new(" "))
    );
}

#[test]
fn a_sidecar_names_the_build_that_installed_a_shared_copy() {
    let fixture = Fixture::new();
    let probe = fixture.loose_probe();
    let data = fixture.data_base().join("com.example.desktop");
    let profile = Build::of(&data);
    fixture.file(
        &probe.with_file_name("agent-relay-probe.install.json"),
        &serde_json::json!({ "app_data_dir": data }).to_string(),
    );
    fixture.pointer("relay-socket", Path::new("/stock/relay.sock"));
    // Its pointer answers; the stock one is never used in its place.
    fixture.pointer(&profile.pointer_name(), Path::new("/profile/relay.sock"));
    assert_eq!(
        fixture.socket(Some(probe.clone())).unwrap(),
        Path::new("/profile/relay.sock")
    );
    // Without a pointer, its default socket when it exists.
    std::fs::remove_file(pointer_directory(&fixture.home()).join(profile.pointer_name())).unwrap();
    let socket = fixture.default_socket("com.example.desktop");
    fixture.file(&socket, "");
    assert_eq!(fixture.socket(Some(probe.clone())).unwrap(), socket);
    // A relative directory is not a sidecar.
    fixture.file(
        &probe.with_file_name("agent-relay-probe.install.json"),
        r#"{"app_data_dir": "com.example.desktop"}"#,
    );
    assert_eq!(
        fixture.socket(Some(probe)).unwrap(),
        Path::new("/stock/relay.sock")
    );
}

#[test]
fn a_sidecar_beside_the_resolved_probe_is_read_through_a_link() {
    let fixture = Fixture::new();
    let probe = fixture.loose_probe();
    let data = fixture.data_base().join("com.agentrelay.desktop.acme");
    fixture.file(
        &probe.with_file_name("agent-relay-probe.install.json"),
        &serde_json::json!({ "app_data_dir": data }).to_string(),
    );
    let link = fixture.root.path().join("links/probe");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&probe, &link).unwrap();
    let installed = fixture.lookup(Some(link), |lookup| lookup.installed().unwrap());
    assert_eq!(installed.build, Build::Profile("acme".into()));
}

#[test]
fn a_bundled_probe_belongs_to_its_bundle_id() {
    let fixture = Fixture::new();
    let probe = fixture.bundled_probe("com.agentrelay.desktop.acme");
    fixture.pointer("relay-socket", Path::new("/stock/relay.sock"));
    fixture.pointer("relay-socket.acme", Path::new("/acme/relay.sock"));
    assert_eq!(
        fixture.socket(Some(probe.clone())).unwrap(),
        Path::new("/acme/relay.sock")
    );
    // Reached through the alias link, it is still the bundle's.
    let alias = fixture
        .home()
        .join(".agentworkforce/desktop/bin/agent-relay-probe");
    std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&probe, &alias).unwrap();
    assert_eq!(
        fixture.socket(Some(alias)).unwrap(),
        Path::new("/acme/relay.sock")
    );
    // The stock app's bundle is Agent Relay.
    let stock = Fixture::new();
    let probe = stock.bundled_probe("com.agentrelay.desktop");
    stock.pointer("relay-socket", Path::new("/stock/relay.sock"));
    stock.pointer("relay-socket.acme", Path::new("/acme/relay.sock"));
    assert_eq!(
        stock.socket(Some(probe)).unwrap(),
        Path::new("/stock/relay.sock")
    );
}

#[test]
fn a_profile_alias_name_names_its_build() {
    let fixture = Fixture::new();
    let bin = fixture.root.path().join("bin");
    let acme = fixture.file(&bin.join("agent-relay-probe-acme"), "");
    let dev = fixture.file(&bin.join("agent-relay-probe-dev"), "");
    let installed = |path: PathBuf| fixture.lookup(Some(path), |lookup| lookup.installed());
    assert_eq!(
        installed(acme).unwrap().build,
        Build::Profile("acme".into())
    );
    assert_eq!(installed(dev).unwrap().build, Build::Development);
    // Agent Relay's alias name is also the shared copy's: it says nothing.
    assert_eq!(installed(fixture.loose_probe()), None);
    let odd = fixture.file(&bin.join("agent-relay-probe-Not_An_Id"), "");
    assert_eq!(installed(odd), None);
}

#[test]
fn a_probe_that_names_no_build_asks_agent_relay() {
    let fixture = Fixture::new();
    let probe = fixture.loose_probe();
    fixture.pointer("relay-socket", Path::new("/stock/relay.sock"));
    assert_eq!(
        fixture.socket(Some(probe.clone())).unwrap(),
        Path::new("/stock/relay.sock")
    );
    // No pointer: the stock default socket, when it exists.
    std::fs::remove_file(pointer_directory(&fixture.home()).join("relay-socket")).unwrap();
    let socket = fixture.default_socket("com.agentrelay.desktop");
    fixture.file(&socket, "");
    assert_eq!(fixture.socket(Some(probe)).unwrap(), socket);
    // Nor without knowing where this probe is.
    assert_eq!(fixture.socket(None).unwrap(), socket);
}

#[test]
fn nothing_found_names_every_path_looked_at() {
    let fixture = Fixture::new();
    let pointers = pointer_directory(&fixture.home());
    let stock_socket = fixture.default_socket("com.agentrelay.desktop");
    assert_eq!(
        fixture.socket(Some(fixture.loose_probe())).unwrap_err(),
        format!(
            "No Agent Relay session socket was found at {} or {}. Start the app, or pass --socket <path> or set AGENT_RELAY_SOCKET.",
            pointers.join("relay-socket").display(),
            stock_socket.display()
        )
    );
    // A profile build's bundle: its own paths, never the stock pointer,
    // which is named as another running build.
    let probe = fixture.bundled_probe("com.agentrelay.desktop.acme");
    fixture.pointer("relay-socket", Path::new("/stock/relay.sock"));
    let app = fixture.root.path().join("Applications/Some App.app");
    assert_eq!(
        fixture.socket(Some(probe)).unwrap_err(),
        format!(
            "the acme profile build of Agent Relay is not running: this probe belongs to it (installed from {} (com.agentrelay.desktop.acme)), and it has no session socket at {} or {}. Another build has a pointer: Agent Relay (neither --dev nor --profile). Pass that build's flag to go through it. Start the app, or pass --socket <path> or set AGENT_RELAY_SOCKET.",
            app.display(),
            pointers.join("relay-socket.acme").display(),
            fixture
                .default_socket("com.agentrelay.desktop.acme")
                .display()
        )
    );
    // An alias name knows no data directory: only the pointer.
    let alias = fixture.file(&fixture.root.path().join("bin/agent-relay-probe-dev"), "");
    assert_eq!(
        fixture.socket(Some(alias)).unwrap_err(),
        format!(
            "Agent Relay Dev is not running: this probe belongs to it (run as agent-relay-probe-dev), and it has no session socket at {}. Another build has a pointer: Agent Relay (neither --dev nor --profile). Pass that build's flag to go through it. Start the app, or pass --socket <path> or set AGENT_RELAY_SOCKET.",
            pointers.join("relay-socket.dev").display()
        )
    );
}

#[test]
fn argv_zero_is_found_where_it_was_run_from() {
    let fixture = Fixture::new();
    let bin = fixture.root.path().join("bin");
    let probe = fixture.file(&bin.join("agent-relay-probe-acme"), "");
    let path = std::env::join_paths([fixture.root.path().join("none"), bin.clone()]).ok();
    assert_eq!(
        invoked_path(Path::new("agent-relay-probe-acme"), path.clone()),
        Some(probe.clone())
    );
    assert_eq!(invoked_path(Path::new("missing"), path), None);
    assert_eq!(invoked_path(&probe, None), Some(probe));
    assert_eq!(
        invoked_path(Path::new("./x/probe"), None),
        Some(std::env::current_dir().unwrap().join("./x/probe"))
    );
    assert_eq!(invoked_path(Path::new(""), None), None);
}

#[test]
fn reads_only_a_reverse_dns_bundle_identifier() {
    assert_eq!(
        bundle_identifier(PLIST).as_deref(),
        Some("com.example.desktop")
    );
    for bad in ["..", "com..x", "com/x.y", "single", ""] {
        assert_eq!(
            bundle_identifier(&PLIST.replace("com.example.desktop", bad)),
            None,
            "{bad}"
        );
    }
    assert_eq!(bundle_identifier("bplist00"), None);
}

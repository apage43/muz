use super::*;
use std::fs;

fn paths(vars: &[(&str, &str)]) -> Vec<PathBuf> {
    config_paths_from(|name| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.into())
    })
}

#[test]
fn search_order_follows_the_environment() {
    assert_eq!(
        paths(&[(PLUGIN_CONFIG_ENV, "/elsewhere/p.json"), ("HOME", "/h")]),
        [PathBuf::from("/elsewhere/p.json")]
    );
    assert_eq!(
        paths(&[(PLUGIN_CONFIG_ENV, ""), ("HOME", "/h")]),
        [
            PathBuf::from("/h/.config/mz/plugins.json"),
            "/h/.config/muz/plugins.json".into(),
        ]
    );
    assert_eq!(
        paths(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")]),
        [
            PathBuf::from("/x/mz/plugins.json"),
            "/x/muz/plugins.json".into(),
            "/h/.config/muz/plugins.json".into(),
        ]
    );
    // Relative XDG values are ignored; identical bases are listed once.
    assert_eq!(
        paths(&[("XDG_CONFIG_HOME", "relative"), ("HOME", "/h")]).len(),
        2
    );
    assert_eq!(
        paths(&[("XDG_CONFIG_HOME", "/h/.config"), ("HOME", "/h")]).len(),
        2
    );
    assert!(paths(&[]).is_empty());
}

struct Fixture {
    dir: tempfile::TempDir,
    configs: Vec<PathBuf>,
}

fn fixture(current: &str, legacy: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let configs: Vec<_> = [("mz", current), ("muz", legacy)]
        .iter()
        .map(|(folder, body)| {
            let folder = dir.path().join(folder);
            fs::create_dir(&folder).unwrap();
            let path = folder.join("plugins.json");
            if !body.is_empty() {
                fs::write(&path, body).unwrap();
            }
            path
        })
        .collect();
    Fixture { dir, configs }
}

impl Fixture {
    fn resolve(&self, name: &str) -> Result<ResolvedPlugin, PluginError> {
        resolve_plugin_in(name, &self.configs)
    }
}

#[test]
fn aliases_resolve_with_every_field() {
    let fixture = fixture(
        r#"{
          "synth": {
            "path": "bundles/Synth.clap",
            "plugin_id": "org.example.synth",
            "default_state_path": "states/init.state",
            "params": {"p42": 0.25, "Cutoff": 1200, "bypass": false},
            "extra_args": ["--quality", "high"],
            "bend_range": 12,
            "keyswitch_mode": "latched"
          },
          "cab": {"path": "/opt/plugins/cab.bin", "format": "CLAP"},
          "grand": {
            "path": "/opt/plugins/Grand.vst3",
            "class": "0102030405060708090A0B0C0D0E0F10",
            "state": "/opt/states/grand.vstpreset",
            "bend_range": {"up": 2, "down": 24},
            "version": "ignored"
          }
        }"#,
        "",
    );
    let base = fixture.dir.path().join("mz");
    let synth = fixture.resolve("synth").unwrap();
    assert_eq!(synth.reference, "synth");
    assert_eq!(synth.path, base.join("bundles/Synth.clap"));
    assert_eq!(synth.format, PluginFormat::Clap);
    assert_eq!(synth.plugin_id.as_deref(), Some("org.example.synth"));
    assert_eq!(
        synth.default_state_path,
        Some(base.join("states/init.state"))
    );
    let mut params = synth.params.clone();
    params.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        params,
        [
            ("Cutoff".to_owned(), 1200.0),
            ("bypass".to_owned(), 0.0),
            ("p42".to_owned(), 0.25),
        ]
    );
    assert_eq!(synth.extra_args, ["--quality", "high"]);
    assert_eq!(synth.bend_range, Some(BendRange::symmetric(12.0)));
    assert_eq!(synth.keyswitch_mode, Some(KeyswitchMode::Latched));

    let cab = fixture.resolve("cab").unwrap();
    assert_eq!(cab.format, PluginFormat::Clap);
    assert_eq!((cab.plugin_id, cab.default_state_path), (None, None));

    let grand = fixture.resolve("grand").unwrap();
    assert_eq!(grand.format, PluginFormat::Vst3);
    assert_eq!(
        grand.plugin_id.as_deref(),
        Some("0102030405060708090A0B0C0D0E0F10")
    );
    assert_eq!(
        grand.default_state_path,
        Some("/opt/states/grand.vstpreset".into())
    );
    assert_eq!(
        grand.bend_range,
        Some(BendRange {
            up: 2.0,
            down: 24.0
        })
    );
}

#[test]
fn earlier_installations_fill_gaps_only() {
    let fixture = fixture(
        r#"{"shared": {"path": "/new/Shared.clap"}}"#,
        r#"{"shared": {"path": "/old/Shared.clap"}, "older": {"path": "Older.vst3"}}"#,
    );
    assert_eq!(
        fixture.resolve("shared").unwrap().path,
        PathBuf::from("/new/Shared.clap")
    );
    assert_eq!(
        fixture.resolve("older").unwrap().path,
        fixture.dir.path().join("muz/Older.vst3")
    );
    assert_eq!(
        fixture.resolve("absent"),
        Err(PluginError::UnknownAlias {
            reference: "absent".into(),
            searched: fixture.configs.clone(),
        })
    );
}

#[test]
fn paths_bypass_the_alias_files() {
    let fixture = fixture("not json", "");
    let direct = fixture.resolve("/usr/lib/clap/Thing.clap").unwrap();
    assert_eq!(direct.format, PluginFormat::Clap);
    assert_eq!(direct.path, PathBuf::from("/usr/lib/clap/Thing.clap"));
    assert_eq!(direct.plugin_id, None);
    assert_eq!(
        fixture.resolve("./local/Thing.VST3").unwrap().format,
        PluginFormat::Vst3
    );
    // A broken file is reported rather than skipped.
    assert!(matches!(
        fixture.resolve("name"),
        Err(PluginError::ConfigParse { .. })
    ));
    assert_eq!(
        fixture.resolve(""),
        Err(PluginError::MissingPluginReference)
    );
    // A bare file name is an alias first, then a file.
    assert_eq!(
        resolve_plugin_in("Bare.clap", &[]).unwrap().path,
        PathBuf::from("Bare.clap")
    );
}

#[test]
fn invalid_entries_are_typed_and_isolated() {
    let fixture = fixture(
        r#"{
          "text": "not an object",
          "nopath": {"format": "clap"},
          "noformat": {"path": "/x/thing.so"},
          "badformat": {"path": "/x/a.clap", "format": "au"},
          "badparams": {"path": "/x/a.clap", "params": {"a": "high"}},
          "badargs": {"path": "/x/a.clap", "extra_args": [1]},
          "badbend": {"path": "/x/a.clap", "bend_range": -1},
          "badmode": {"path": "/x/a.clap", "keyswitch_mode": "hold"},
          "badid": {"path": "/x/a.clap", "plugin_id": 7},
          "good": {"path": "/x/a.clap"}
        }"#,
        "",
    );
    let issue = |name| match fixture.resolve(name) {
        Err(PluginError::InvalidAlias { issue, .. }) => issue,
        other => panic!("{name}: {other:?}"),
    };
    assert_eq!(issue("text"), AliasIssue::NotAnObject);
    assert_eq!(issue("nopath"), AliasIssue::MissingPath);
    assert_eq!(issue("noformat"), AliasIssue::UnknownFormat);
    for (name, field) in [
        ("badformat", "format"),
        ("badparams", "params"),
        ("badargs", "extra_args"),
        ("badbend", "bend_range"),
        ("badmode", "keyswitch_mode"),
        ("badid", "plugin_id"),
    ] {
        assert_eq!(issue(name), AliasIssue::InvalidField(field));
    }
    assert!(fixture.resolve("good").is_ok());
}

/// Setting this also loads each installed plugin of the local alias files.
const SMOKE_ENV: &str = "MZ_PLUGIN_SMOKE";

/// Reads this machine's alias files, so it runs only when asked for:
/// `cargo test -p muz-plugins local_alias_files_resolve -- --ignored`. At least one alias
/// must be configured.
#[test]
#[ignore = "machine-dependent: resolves the plugin aliases configured on this machine"]
fn local_alias_files_resolve() {
    let configs = plugin_config_paths();
    let load = std::env::var_os(SMOKE_ENV).is_some();
    let mut seen = std::collections::BTreeSet::new();
    for config in &configs {
        let Some(entries) = read_aliases(config).unwrap() else {
            continue;
        };
        for name in entries.keys().filter(|name| seen.insert((*name).clone())) {
            let resolved = resolve_plugin_in(name, &configs).unwrap();
            assert!(resolved.path.is_absolute(), "{name}");
            if load && resolved.path.exists() {
                let params =
                    crate::inspect_plugin_params(name).unwrap_or_else(|e| panic!("{name}: {e}"));
                println!("{name}: {} parameters", params.len());
                assert!(params.iter().all(|p| p.min <= p.max), "{name}");
            }
        }
    }
    assert!(
        !seen.is_empty(),
        "no plugin alias is configured in {configs:?}"
    );
}

//! `scripts/package_muz2_clap.py` lays the `muz-clap` cdylib out as CLAP
//! hosts load it, and the packaged plugin exposes a working `clap_entry`.

use clap_sys::{
    entry::clap_plugin_entry,
    factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory},
    version::clap_version_is_compatible,
};
use std::{
    env::consts::{DLL_PREFIX, DLL_SUFFIX},
    ffi::{CStr, CString},
    path::{Path, PathBuf},
    process::Command,
};

/// The cdylib Cargo built next to this test.
fn cdylib() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let deps = exe.parent().unwrap();
    let name = format!("{DLL_PREFIX}muz_clap{DLL_SUFFIX}");
    [deps.join(&name), deps.parent().unwrap().join(&name)]
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("no {name} beside {}", exe.display()))
}

/// Runs the packaging script without building; returns the `.clap` path.
fn package(out: &Path, platform: &str) -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/package_muz2_clap.py");
    let output = Command::new("python3")
        .arg(&script)
        .args(["--no-build", "--platform", platform, "--cdylib"])
        .arg(cdylib())
        .arg("--out")
        .arg(out)
        .output()
        .expect("python3 runs the packaging script");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    assert_eq!(printed, out.join("Muz2.clap"));
    printed
}

fn host_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    }
}

/// The library a host opens inside the packaged plugin.
fn binary(plugin: &Path, platform: &str) -> PathBuf {
    match platform {
        "macos" => plugin.join("Contents/MacOS/Muz2"),
        _ => plugin.to_path_buf(),
    }
}

#[test]
fn bundle_layout_matches_what_clap_hosts_scan_for() {
    let dir = tempfile::tempdir().unwrap();
    let library = std::fs::read(cdylib()).unwrap();
    for platform in ["linux", "windows"] {
        let plugin = package(&dir.path().join(platform), platform);
        assert!(plugin.is_file(), "{platform}: a single library file");
        assert_eq!(std::fs::read(&plugin).unwrap(), library);
    }
    let plugin = package(&dir.path().join("macos"), "macos");
    let contents = plugin.join("Contents");
    assert_eq!(std::fs::read(contents.join("MacOS/Muz2")).unwrap(), library);
    assert_eq!(
        std::fs::read(contents.join("PkgInfo")).unwrap(),
        b"BNDL????"
    );
    let plist = std::fs::read_to_string(contents.join("Info.plist")).unwrap();
    for (key, value) in [
        ("CFBundleExecutable", "Muz2"),
        ("CFBundlePackageType", "BNDL"),
        ("CFBundleIdentifier", "com.plausiblyreliable.muz2"),
        ("CFBundleVersion", env!("CARGO_PKG_VERSION")),
    ] {
        let entry = format!("<key>{key}</key>\n\t<string>{value}</string>");
        assert!(plist.contains(&entry), "Info.plist lacks {entry}:\n{plist}");
    }
    // Packaging again replaces the previous plugin.
    package(&dir.path().join("macos"), "macos");
}

/// Without `--cdylib` and `--out` the script finds the build where Cargo
/// put it: a relative CARGO_TARGET_DIR is relative to the workspace, as for
/// Cargo, whatever directory the script runs from.
#[test]
fn the_default_cdylib_is_found_in_cargos_target_directory() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let relative = Path::new("target/tmp/W_clap_bundle_target");
    let target = workspace.join(relative);
    let _ = std::fs::remove_dir_all(&target);
    let release = target.join("release");
    std::fs::create_dir_all(&release).unwrap();
    let name = format!("{DLL_PREFIX}muz_clap{DLL_SUFFIX}");
    std::fs::copy(cdylib(), release.join(&name)).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let script = workspace.join("scripts/package_muz2_clap.py");
    let output = Command::new("python3")
        .arg(&script)
        .args(["--no-build", "--platform", host_platform()])
        .current_dir(elsewhere.path())
        .env("CARGO_TARGET_DIR", relative)
        .output()
        .expect("python3 runs the packaging script");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    assert_eq!(
        printed.canonicalize().unwrap(),
        release.join("bundle/Muz2.clap").canonicalize().unwrap()
    );
    std::fs::remove_dir_all(&target).unwrap();
}

#[test]
fn packaged_plugin_loads_and_lists_both_plugins() {
    let dir = tempfile::tempdir().unwrap();
    let platform = host_platform();
    let plugin = package(dir.path(), platform);
    let path = CString::new(plugin.to_str().unwrap()).unwrap();
    // SAFETY: loads the plugin and drives its entry point as a CLAP host
    // does: init with the plugin path, query the factory, deinit.
    unsafe {
        let library = libloading::Library::new(binary(&plugin, platform)).unwrap();
        let entry: libloading::Symbol<*const clap_plugin_entry> =
            library.get(b"clap_entry\0").unwrap();
        let entry = &**entry;
        assert!(clap_version_is_compatible(entry.clap_version));
        assert!(entry.init.unwrap()(path.as_ptr()));
        let factory = entry.get_factory.unwrap()(CLAP_PLUGIN_FACTORY_ID.as_ptr())
            .cast::<clap_plugin_factory>();
        assert!(!factory.is_null());
        let count = (*factory).get_plugin_count.unwrap()(factory);
        let ids: Vec<_> = (0..count)
            .map(|i| {
                let descriptor = (*factory).get_plugin_descriptor.unwrap()(factory, i);
                CStr::from_ptr((*descriptor).id)
                    .to_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            ids,
            [muz_clap::MUZ2_CLAP_INSTRUMENT_ID, muz_clap::MUZ2_CLAP_FX_ID]
        );
        entry.deinit.unwrap()();
    }
}

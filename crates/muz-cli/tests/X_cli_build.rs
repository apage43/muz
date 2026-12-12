//! Run under both CLI feature selections. Keep all audio work offline.
#![allow(non_snake_case)]
mod W_cli_common;
use W_cli_common::Project;

#[test]
fn help_and_offline_commands_reflect_the_selected_features() {
    let project = Project::new();
    let help = project.mz(&["--help"]);
    assert!(help.ok, "{}", help.all());
    let listed = help
        .stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .any(|word| word == "desk");
    assert_eq!(listed, cfg!(feature = "desk"));
    let desk = project.mz(&["desk", "--help"]);
    assert_eq!(desk.ok, cfg!(feature = "desk"), "{}", desk.all());
    let path = project.write(
        "test.mz",
        r#"piece build_probe
use "std/arrange.mz" as arr
form a:1
part keys in a : Poly = arr.place([[1beats, note(C4, 1beats)]], 4beats)
track keys_trk = keys -> synth.studio() -> master
check keys_trk: range(C3..C5)
"#,
    );
    for args in [
        &["check", "test.mz", "--no-daemon"][..],
        &["render", "test.mz", "--no-daemon", "-o", "test.wav"],
        &["dawproject", "test.mz", "-o", "test.mid"],
    ] {
        let result = project.mz(args);
        assert!(result.ok, "{args:?} {}", result.all());
    }
    let wav = std::fs::read(path.with_extension("wav")).unwrap();
    assert!(wav.starts_with(b"RIFF") && wav.len() > 44);
    let midi = std::fs::read(path.with_extension("mid")).unwrap();
    assert!(midi.starts_with(b"MThd") && midi.len() > 14);
}

//! `mz devices state` takes the arguments `scripts/pianoteq_state.py` passes it.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::Project;

#[test]
fn X_cli_devices_state_takes_the_capture_scripts_arguments() {
    let p = Project::new();
    p.write("staged.state", "component");
    // The argument list `device_state()` in scripts/pianoteq_state.py builds.
    let run = p.mz(&[
        "devices",
        "state",
        "absent.vst3",
        "--class",
        "0123456789ABCDEF0123456789ABCDEF",
        "--load",
        "staged.state",
        "-o",
        "out.state",
    ]);
    assert!(!run.ok);
    assert!(
        run.stderr
            .contains("external plugin `absent.vst3` path does not exist: absent.vst3"),
        "{}",
        run.all()
    );
    assert!(!p.path("out.state").exists());
}

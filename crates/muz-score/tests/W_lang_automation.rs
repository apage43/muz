//! Automation target validation reads `ParamSpec::automatable`: a parameter
//! fixed when its device is built cannot be automated or modulated.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::EvalErrorKind;

fn drive_piece(automate: &str) -> String {
    format!(
        "{PART}track t = p -> synth.studio() -> [fx.drive(id = \"dr\")] -> master\n{automate}\n"
    )
}

#[test]
fn automating_a_fixed_parameter_is_an_error_at_the_target() {
    let body = drive_piece("automate t.dr.oversample in a: 1 -> 4 linear");
    let src = format!("{HEAD}{body}");
    let errors = compile_errors(&body);
    let d = errors
        .iter()
        .find(|d| d.code == "E0244")
        .unwrap_or_else(|| panic!("{}", messages(&errors)));
    assert!(d.message.contains("`oversample`"), "{d:?}");
    assert_eq!(
        &src[d.span.start as usize..d.span.end as usize],
        "t.dr.oversample"
    );
    // A curve too.
    let errors = compile_errors(&drive_piece(
        "automate t.dr.oversample = curve([[0, 1], [4, 2]])",
    ));
    assert!(messages(&errors).contains("E0244"), "{}", messages(&errors));
    // An automatable parameter of the same device still works.
    let ws = compile_ok(&drive_piece("automate t.dr.drive in a: 2 -> 4 linear"));
    assert_eq!(ws.topology.automations.len(), 1);
}

#[test]
fn a_sampler_release_override_cannot_be_automated() {
    let errors = compile_errors(&format!(
        "{PART}track t = p -> sampler.sfz(\"x.sfz\", release_s = 0.3) -> master\nautomate t.release_s in a: 0.1 -> 0.5 linear\n"
    ));
    assert!(messages(&errors).contains("E0244"), "{}", messages(&errors));
}

#[test]
fn woodwind_pressure_can_move_but_the_instrument_and_seed_are_fixed() {
    let track = format!("{PART}track t = p -> synth.woodwind(profile = \"oboe\") -> master\n");
    for key in ["profile", "seed"] {
        let errors = compile_errors(&format!(
            "{track}automate t.instrument.{key} in a: 0 -> 1 linear\n"
        ));
        assert!(
            errors
                .iter()
                .any(|d| d.code == "E0244" && d.message.contains(key)),
            "{}",
            messages(&errors)
        );
    }
    let ws = compile_ok(&format!(
        "{track}automate t.instrument.breath in a: 75% -> 0% linear\n"
    ));
    let breath = &ws.topology.automations[0];
    assert_eq!((breath.from_value, breath.to_value), (0.75, 0.));
}

/// Value a device declared as `decl` gives the parameter `id`, and the end
/// value of `automate t.x.<written> in a: .. -> <to> linear` on it.
fn declared_and_automated(decl: &str, id: &str, written: &str, to: &str) -> (f32, f32) {
    let declared = param(&format!("let d = {decl}"), id);
    let ws = compile_ok(&format!(
        "{PART}track t = p -> synth.studio() -> [{}] -> master\nautomate t.x.{written} in a: {to} -> {to} linear\n",
        with_id(decl)
    ));
    (declared, ws.topology.automations[0].to_value)
}

fn with_id(decl: &str) -> String {
    let open = decl.find('(').expect("call");
    format!("{}(id = \"x\", {}", &decl[..open], &decl[open + 1..])
}

#[test]
fn every_unit_bearing_declaration_option_is_automatable_under_its_name() {
    for (decl, id, written, to) in [
        ("fx.drive(drive_db = 12dB)", "drive", "drive_db", "12dB"),
        ("fx.reverb(decay = 2.5s)", "feedback", "decay", "2.5s"),
        (
            "fx.reverb(decay_s = 2500ms)",
            "feedback",
            "decay_s",
            "2500ms",
        ),
        (
            "fx.reverb(damping_hz = 3kHz)",
            "damping",
            "damping_hz",
            "3kHz",
        ),
    ] {
        let (declared, automated) = declared_and_automated(decl, id, written, to);
        assert!(
            (declared - automated).abs() < 1e-6,
            "{decl}: declared {declared}, automated {automated}"
        );
    }
    // The sampler's release in milliseconds.
    let ws = compile_ok(&format!(
        "{PART}track t = p -> sampler.zones([{{ path: \"a.wav\" }}], release_ms = 80ms) -> master\nautomate t.release_ms in a: 40ms -> 80ms linear\n"
    ));
    let seg = &ws.topology.automations[0];
    assert!(
        (seg.from_value - 0.04).abs() < 1e-6 && (seg.to_value - 0.08).abs() < 1e-6,
        "{seg:?}"
    );
    // A value in the wrong unit for the alias is an error.
    let errors = compile_errors(&format!(
        "{PART}track t = p -> synth.studio() -> [fx.reverb(id = \"x\")] -> master\nautomate t.x.decay in a: 1Hz -> 2Hz linear\n"
    ));
    assert!(messages(&errors).contains("E0346"), "{}", messages(&errors));
}

#[test]
fn a_rack_modulation_cannot_target_a_fixed_parameter() {
    let EvalErrorKind::ParameterValue { name, valid, .. } = kind(
        "let r = rack([[fx.drive()]], mods = [{ source: \"lfo_sine\", target: \"0.0.oversample\" }])",
    ) else {
        panic!("expected a bad target");
    };
    assert_eq!(name, "target");
    assert!(valid.contains(&"0.0.drive".to_owned()), "{valid:?}");
    assert!(!valid.contains(&"0.0.oversample".to_owned()), "{valid:?}");
}

#[test]
fn automating_a_name_two_devices_share_is_an_error() {
    let kit = "part d : Drums = drums({ kick: \"x...\" })\n\
               track k = d -> kit({ kick: { source: synth.studio(), midi_note: 36, \
               fx: [fx.gain(), fx.gain()] } }) -> master\n";
    for (routing, target) in [
        (
            format!(
                "{PART}track t = p -> synth.studio() -> sub\n\
                 bus sub = [fx.gain().id(\"box\"), fx.limiter().id(\"box\")] -> master\n"
            ),
            "sub.box.gain_db",
        ),
        (
            format!(
                "{PART}track t = p -> synth.studio() -> master\nbus master = [fx.gain(), fx.gain()]\n"
            ),
            "master.gain.gain_db",
        ),
        (
            format!("{PART}track t = p -> synth.studio() -> [fx.gain(), fx.gain()] -> master\n"),
            "t.gain.gain_db",
        ),
        (
            format!(
                "{PART}track t = p -> synth.studio().id(\"box\") -> [fx.gain().id(\"box\")] -> master\n"
            ),
            "t.box.gain_db",
        ),
        (kit.to_owned(), "k.kick.gain.gain_db"),
    ] {
        // Harmless until something names it.
        compile_ok(&routing);
        let errors = compile_errors(&format!("{routing}automate {target} in a: 0dB -> -6dB\n"));
        let text = messages(&errors);
        assert!(
            text.contains("E0305") && text.contains("2 devices"),
            "{text}"
        );
    }
    // An insert called `out` does not take the track's own fader.
    let ws = compile_ok(&format!(
        "{PART}track t = p -> synth.studio() -> [fx.gain().id(\"out\")] -> master\n\
         automate t.gain_db in a: 0dB -> -6dB\n"
    ));
    let fader = *ws.topology.tracks[0].insert_nodes.last().unwrap();
    assert_eq!(ws.topology.automations[0].target_node, fader);
}

//! Fader levels and pans written as expressions (DESIGN 40): a plain reference to a literal is
//! edited at that literal, any other computed level is refused with `ParamNotLiteral`.

use crate::lens::*;
use crate::{CompiledWorkspace, compile_source_str};
use muz_proto::ParamOverrideOp;
use muz_types::ParamIdx;

fn ws(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}\n{src}"))
}

fn param(node: &str, id: &str, from: f32, to: f32) -> ParamOverrideOp {
    ParamOverrideOp {
        scope: None,
        node_path: node.into(),
        param: ParamIdx(0),
        param_id: id.into(),
        from_value: from,
        to_value: to,
    }
}

fn put(src: &str, op: &ParamOverrideOp) -> Result<String, LensEditError> {
    let w = ws(src);
    put_param_checked(src, op, Some(&w.topology), &[]).map(|r| r.updated_source)
}

const HEAD: &str = "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:w | } }\n";

#[test]
fn X_desk_a_fader_naming_a_record_field_is_edited_at_the_field() {
    let src = format!(
        "{HEAD}let levels = {{ lead: -6dB, bed: -9dB }}\n\
track lead_trk = lead -> synth.studio() -> master @ levels.lead\n"
    );
    let op = param("lead_trk", "gain_db", -6.0, -7.0);
    let out = put(&src, &op).unwrap();
    assert_eq!(out, src.replace("lead: -6dB", "lead: -7dB"));
    verify_param_written(&ws(&out), &out, &op).unwrap();
}

#[test]
fn X_desk_a_fader_or_pan_naming_a_let_is_edited_at_the_let_in_its_own_unit() {
    let src = format!(
        "{HEAD}let lead_level = -6\nlet pans = {{ mix: {{ lead: 25% }} }}\n\
track lead_trk = lead -> synth.studio() -> master @ lead_level, pan = pans.mix.lead\n"
    );
    let gain = param("lead_trk", "gain_db", -6.0, -4.5);
    let out = put(&src, &gain).unwrap();
    assert_eq!(
        out,
        src.replace("let lead_level = -6\n", "let lead_level = -4.5\n")
    );
    verify_param_written(&ws(&out), &out, &gain).unwrap();
    let pan = param("lead_trk", "pan", 0.25, -0.5);
    let out = put(&src, &pan).unwrap();
    assert_eq!(out, src.replace("lead: 25%", "lead: -50%"));
    verify_param_written(&ws(&out), &out, &pan).unwrap();
    // The staged value is still checked against the literal's compiled value.
    assert!(matches!(
        put(&src, &param("lead_trk", "gain_db", -5.0, -4.5)),
        Err(LensEditError::StaleFromValue { .. })
    ));
}

#[test]
fn X_desk_a_computed_level_is_refused_at_its_span_and_never_replaced() {
    let lets = "let trim = -4dB\nlet derived = trim - 1dB\nfn deeper() = trim - 8dB\n";
    for (level, compiled) in [
        ("trim - 1dB", -5.0),
        ("deeper()", -12.0),
        ("-trim", 4.0),
        ("trim * 0.5", -2.0),
        ("derived", -5.0),
    ] {
        let src =
            format!("{HEAD}{lets}track lead_trk = lead -> synth.studio() -> master @ {level}\n");
        let err = put(&src, &param("lead_trk", "gain_db", compiled, -1.0)).unwrap_err();
        let LensEditError::ParamNotLiteral { span, .. } = err else {
            panic!("{level}: {err:?}");
        };
        assert_eq!(&src[span.start as usize..span.end as usize], level);
    }
    // Without a compiled workspace the refusal is the same. A record with a spread or a field
    // written twice does not name one literal.
    let lets = format!(
        "{lets}let spread = {{ ...{{ lead: -2dB }}, bed: -3dB }}\nlet twice = {{ lead: -2dB, lead: -3dB }}\n"
    );
    for level in ["spread.bed", "twice.lead", "elsewhere.lead", "trim - 1dB"] {
        let src = format!(
            "{HEAD}{lets}track lead_trk = lead -> synth.studio() -> master @ {level}, pan = trim\n"
        );
        let err = put_param_checked(&src, &param("lead_trk", "gain_db", -3.0, -1.0), None, &[])
            .unwrap_err();
        assert!(
            matches!(err, LensEditError::ParamNotLiteral { .. }),
            "{level}: {err:?}"
        );
    }
}

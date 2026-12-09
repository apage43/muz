//! `automate x: a -> b <shape>` parses `linear`, `smooth` and `step`.
#![allow(non_snake_case)]

use muz_syntax::{AutomateBody, Item, RampShape, parse};

fn shapes(src: &str) -> Vec<RampShape> {
    let out = parse("shape.mz", src);
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    out.file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Automate(a) => match &a.body {
                AutomateBody::Ramp { shape, .. } => Some(*shape),
                AutomateBody::Curve(_) => None,
            },
            _ => None,
        })
        .collect()
}

#[test]
fn ramp_shape_words_are_read_and_default_to_linear() {
    let src = "piece p\nautomate t.g.gain_db: -40 -> 0 linear\nautomate t.g.gain_db: -40 -> 0 smooth\nautomate t.g.gain_db: -40 -> 0 step\nautomate t.g.gain_db: -40 -> 0 smooth_step\nautomate t.g.gain_db: -40 -> 0\n";
    assert_eq!(
        shapes(src),
        [
            RampShape::Linear,
            RampShape::Smooth,
            RampShape::Step,
            RampShape::SmoothStep,
            RampShape::Linear
        ]
    );
}

#[test]
fn step_remains_an_ordinary_name_elsewhere() {
    let src = "piece p\nlet step = 0.25\nlet smooth_step = 0.5\nfn spread(pattern, step = 0.02) = pattern\nautomate t.g.gain_db: -40 -> step\nautomate t.g.gain_db: step -> 0 step\nautomate t.g.gain_db: smooth_step -> 0 smooth_step\n";
    assert_eq!(
        shapes(src),
        [RampShape::Linear, RampShape::Step, RampShape::SmoothStep]
    );
}

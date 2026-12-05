//! The daemon worker's static checks judge the parts as performed, `with` modifiers
//! included, as `mz check` does.

use super::*;

const PIECE: &str = r#"piece worker_rules
meter 4/4
tempo 120bpm
form a:1

part lead : MonoLegato {
  score { | c4:q d4:q e4:q f4:q | }
  with gate(100%), releases(24, 0.5, 400ms)
}

check lead: monophonic(1/32beats), range(C4..C5)
"#;

#[test]
fn X_perform_worker_static_checks_judge_performed_tones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.mz");
    std::fs::write(&path, PIECE).unwrap();
    let response = execute(
        dir.path(),
        DaemonRequest::CheckTarget {
            path: path.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    let DaemonResponse::GateReport { metrics, .. } = response else {
        panic!("{response:?}");
    };
    let find = |id: &str| {
        metrics
            .iter()
            .find(|m| m.gate_id == id)
            .unwrap_or_else(|| panic!("no {id}: {metrics:#?}"))
    };
    // The written notes are within C4..C5 and do not overlap; the release tones, two
    // octaves up and 400 ms long from each note-off, do both.
    let range = find("range");
    assert_eq!(range.severity, muz_types::GateSeverity::Fail, "{range:?}");
    assert_eq!(range.value, 89.0);
    let mono = find("monophonic");
    assert_eq!(mono.severity, muz_types::GateSeverity::Fail, "{mono:?}");
    assert!((mono.value - 0.4).abs() < 1e-9, "{mono:?}");
}

#[test]
fn X_perform_a_part_the_worker_cannot_perform_names_the_modifier() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.mz");
    let piece = PIECE.replace("gate(100%), releases(24, 0.5, 400ms)", "displace(1e308)");
    std::fs::write(&path, &piece).unwrap();
    let error = execute(
        dir.path(),
        DaemonRequest::CheckTarget {
            path: path.to_string_lossy().into_owned(),
        },
    )
    .unwrap_err()
    .to_string();
    let start = piece.find("displace(1e308)").unwrap();
    let span = format!("{}..{}", start, start + "displace(1e308)".len());
    assert!(error.starts_with("error[E0519]: part `lead`:"), "{error}");
    assert!(error.ends_with(&format!("rules.mz:{span})")), "{error}");
}

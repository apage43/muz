//! The `std/strings.mz` articulation helpers select their articulation through the note
//! field the score reads (`ks`), so each helper's notes carry its keyswitch.
#![allow(non_snake_case)]

use muz_score::compile_target;

#[test]
fn W_kernels_string_articulation_helpers_set_each_notes_keyswitch() {
    for (helper, key) in [
        ("legato", 24),
        ("spiccato", 25),
        ("marcato", 26),
        ("tremolo", 27),
        ("pizz", 28),
        ("detache", 29),
    ] {
        let src = format!(
            "piece strings_helpers\nuse \"std/strings.mz\"\nmeter 4/4\ntempo 120bpm\nform a:1\n\
             let line = score {{ | c4:q d4:q e4:q f4:q | }}\n\
             part lead = {helper}(line)\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let piece = dir.path().join("strings_helpers.mz");
        std::fs::write(&piece, &src).unwrap();
        let ws = compile_target(&piece).unwrap_or_else(|d| panic!("{helper}: {d:#?}"));
        let metas = &ws.part_performance["lead"].tone_meta;
        assert_eq!(metas.len(), 4, "{helper}: every note has performance data");
        assert!(
            metas.values().all(|m| m.keyswitch == Some(key)),
            "{helper}: {:?}",
            metas.values().map(|m| m.keyswitch).collect::<Vec<_>>()
        );
    }
}

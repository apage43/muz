//! The `std/strings.mz` articulation helpers emit typed articulation tokens
//! without mandatory MIDI keyswitches (`ks:`), and `with_keyswitches` attaches
//! explicit keyswitches on demand for external SFZ/CLAP string libraries.
#![allow(non_snake_case)]

use muz_score::compile_target;

#[test]
fn W_kernels_string_articulation_helpers_emit_typed_tokens_and_opt_in_keyswitches() {
    for (helper, expected_tok, key) in [
        ("legato", "legato", 24),
        ("spiccato", "spiccato", 25),
        ("marcato", "marcato", 26),
        ("tremolo", "tremolo", 27),
        ("pizz", "pizz", 28),
        ("detache", "detache", 29),
    ] {
        let src = format!(
            "piece strings_helpers\nuse \"std/strings.mz\"\nmeter 4/4\ntempo 120bpm\nform a:1\n\
             let line = score {{ | c4:q d4:q e4:q f4:q | }}\n\
             part lead = {helper}(line)\n\
             part sfz_lead = with_keyswitches({helper}(line))\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let piece = dir.path().join("strings_helpers.mz");
        std::fs::write(&piece, &src).unwrap();
        let ws = compile_target(&piece).unwrap_or_else(|d| panic!("{helper}: {d:#?}"));

        let metas = &ws.parts["lead"].performance.tone_meta;
        assert_eq!(metas.len(), 4, "{helper}: every note has performance data");
        assert!(
            metas
                .values()
                .all(|m| m.articulation.as_deref() == Some(expected_tok) && m.keyswitch.is_none()),
            "{helper} native: {:?}",
            metas
                .values()
                .map(|m| (&m.articulation, m.keyswitch))
                .collect::<Vec<_>>()
        );

        let sfz_metas = &ws.parts["sfz_lead"].performance.tone_meta;
        assert_eq!(sfz_metas.len(), 4);
        assert!(
            sfz_metas.values().all(|m| m.keyswitch == Some(key)),
            "{helper} with_keyswitches: {:?}",
            sfz_metas.values().map(|m| m.keyswitch).collect::<Vec<_>>()
        );
    }
}

#![allow(non_snake_case)]
//! E0132 suggests a replacement name that is itself a valid binding name.

use muz_syntax::parse;

#[test]
fn X_syntax_the_name_e0132_suggests_is_valid() {
    for spelling in ["F#1", "G#2", "C#4", "A#0", "C##4"] {
        let out = parse("t.mz", &format!("let {spelling} = [1]\n"));
        assert_eq!(
            out.diagnostics.len(),
            1,
            "{spelling}: {:?}",
            out.diagnostics
        );
        let d = &out.diagnostics[0];
        assert_eq!(d.code, "E0132");
        let suggestion = d
            .message
            .rsplit('`')
            .nth(1)
            .expect("a suggestion in backticks");
        assert!(!suggestion.contains('#'), "{suggestion}");
        let again = parse(
            "t.mz",
            &format!("let {suggestion} = [1]\nlet y = {suggestion}\n"),
        );
        assert!(
            again.diagnostics.is_empty(),
            "{spelling} -> {suggestion}: {:?}",
            again.diagnostics
        );
    }
}

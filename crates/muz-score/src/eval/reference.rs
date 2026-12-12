//! Language help derived from the evaluator's accepted arguments and records.
use super::{NOTE_FIELDS, NOTE_INPUTS, lower_fn, modifiers, signatures};
use std::fmt::Write;

fn function(out: &mut String, receiver: &str, sig: &signatures::Sig) {
    let mut args = vec![];
    for (i, p) in sig.params.iter().enumerate() {
        let arg = *p;
        args.push(if i < sig.required {
            arg.into()
        } else {
            format!("[{arg}]")
        });
    }
    if let Some(kind) = sig.rest {
        args.push(format!("...{kind}"));
    }
    if !sig.named_only.is_empty() || sig.open_named {
        args.push("*".into());
        args.extend(sig.named_only.iter().map(|p| format!("[{p}]")));
        if sig.open_named {
            args.push("...fields".into());
        }
    }
    writeln!(out, "- `{receiver}{}({})`", sig.name, args.join(", ")).unwrap();
}

/// Show the distinct record, performance and signal namespaces in one place.
pub fn field_reference() -> String {
    let mut out = String::from(
        "# Fields and signatures\n\nBrackets mark optional arguments. A vertical bar separates alternate spellings. Pass arguments starting with `_` by position and those after `*` by name.\n\n## Score construction\n\nRead `n.velocity` in `p.map_notes(fn(n) => { velocity: n.velocity * 0.8 })`. Note positions and lengths use score time.\n\n",
    );
    writeln!(out, "Read and write `{}`.\n", NOTE_FIELDS.join("`, `")).unwrap();
    writeln!(
        out,
        "Write only `{}`. Read back `glide_s`, `tags` and `velocity` respectively.\n",
        NOTE_INPUTS.join("`, `")
    )
    .unwrap();
    for name in [
        "note",
        "chord",
        "notes",
        "from_notes",
        "rest",
        "seq",
        "stack",
    ] {
        if let Some(sig) = signatures::builtin(name) {
            function(&mut out, "", sig);
        }
    }
    for sig in signatures::PATTERN_METHODS {
        function(&mut out, "pattern.", sig);
    }
    out.push_str("\n## Performance modifiers\n\nIn `with`, a pure function takes `n`, optionally its index, then the note table. Use fixed neighbour offsets. Return a record of changes. The written position stays in ticks while onset and release use seconds.\n\n");
    for (field, dim, writable) in lower_fn::field_info() {
        let access = if writable {
            "read and write"
        } else {
            "read only"
        };
        writeln!(out, "- `n.{field}` ({dim}, {access})").unwrap();
    }
    out.push('\n');
    for name in modifiers::MODIFIER_NAMES {
        function(
            &mut out,
            "",
            signatures::builtin(name).expect("modifier signature"),
        );
    }
    out.push('\n');
    out.push_str(&muz_sema::patch::signal_reference());
    out
}

#[test]
fn note_help_matches_the_actual_record() {
    use super::{PatternNote, Value};
    let note = PatternNote::from_record(&Default::default(), None, "from_notes", None).unwrap();
    let Value::Record(fields) = note.to_record_in_key(None) else {
        unreachable!()
    };
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        NOTE_FIELDS
    );
    assert!(NOTE_INPUTS.iter().all(|field| !fields.contains_key(*field)));
    assert!(field_reference().contains("n.velocity"));
}

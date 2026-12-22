//! A misspelled name is an error where it is written: in a function that nothing calls,
//! and in a send to a bus that nothing declares.
#![allow(non_snake_case)]

use muz_score::compile_source_str;

fn errors(src: &str) -> Vec<(String, String, String)> {
    let src = format!("piece p\nmeter 4/4\nform a:1\n{src}");
    match compile_source_str("piece.mz", &src) {
        Ok(_) => Vec::new(),
        Err(found) => found
            .into_iter()
            .map(|d| {
                let at = src[d.span.start as usize..d.span.end as usize].to_owned();
                (d.code.as_str().to_owned(), at, d.message)
            })
            .collect(),
    }
}

#[test]
fn an_uncalled_function_reports_names_nothing_binds() {
    let found = errors("fn louder(gain) = gan * 2\nfn up(p) = trnspose(p, 12)\n");
    assert_eq!(found.len(), 2, "{found:#?}");
    assert_eq!((found[0].0.as_str(), found[0].1.as_str()), ("E0320", "gan"));
    assert!(found[0].2.contains("`gain`"), "{}", found[0].2);
    assert_eq!(
        (found[1].0.as_str(), found[1].1.as_str()),
        ("E0321", "trnspose")
    );
    assert!(found[1].2.contains("`transpose`"), "{}", found[1].2);
}

#[test]
fn an_uncalled_function_may_use_everything_a_called_one_can() {
    let found = errors(
        "let base = 60\n\
         fn later(x, y = x) { let z = helper(x) + y\n z * base * pi }\n\
         fn helper(n) = if n > 0 { helper(n - 1) } else { null }\n\
         fn tone(p) = [c4, p.pitch, lead.pitch]\n\
         fn mapped(xs) = map(xs, fn(v, i) => v + i)\n\
         fn route() = [fx.comp(sidechain = lead_trk), reverb(), fx.gain()]\n\
         fn feel(p) = p.with(strum(up 4ms))\n\
         fn mode() = { voice_mode: PolyLegato, name: tracks.lead_trk }\n\
         part lead : Poly { score { | c4:w | } }\n\
         track lead_trk = lead -> synth.studio() -> master\n",
    );
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn a_send_names_a_declared_bus() {
    let piece = |sends: &str| {
        errors(&format!(
            "part lead : Poly {{ score {{ | c4:w | }} }}\n\
             bus room = [reverb()] -> master\n\
             track t = lead -> synth.studio() -> master, sends = {sends}\n"
        ))
    };
    assert!(piece("{ room: -6dB, master: -12dB }").is_empty());
    let found = piece("{ rooom: -6dB }");
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(
        (found[0].0.as_str(), found[0].1.as_str()),
        ("E0320", "{ rooom: -6dB }")
    );
    assert!(found[0].2.contains("`room`"), "{}", found[0].2);
}

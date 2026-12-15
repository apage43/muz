//! Lossless syntax spans for highlighting buffers, including incomplete edits.
use anyhow::Result;
use muz_syntax::SyntaxKind;
use serde::Serialize;
use std::io::{self, Write};

#[derive(Serialize)]
struct TokenSpan {
    kind: SyntaxKind,
    start: u32,
    end: u32,
}

fn spans(source: &str) -> Vec<TokenSpan> {
    muz_syntax::parse("stdin.mz", source)
        .cst
        .tokens()
        .into_iter()
        .filter(|token| token.span.start < token.span.end)
        .map(|token| TokenSpan {
            kind: token.kind,
            start: token.span.start,
            end: token.span.end,
        })
        .collect()
}

pub fn run() -> Result<()> {
    let source = io::read_to_string(io::stdin().lock())?;
    let tokens = spans(&source);
    crate::cli_output::write_stdout(|out| {
        let mut stdout = io::BufWriter::new(out);
        serde_json::to_writer(&mut stdout, &tokens)?;
        writeln!(stdout)?;
        stdout.flush()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_partition_an_incomplete_utf8_buffer_in_its_original_modes() {
        let text = "/* ♪ */\npart a : Poly { score { | C#4:16. [e4 g4]:q r:q |";
        let tokens = spans(text);
        let mut offset = 0;
        let mut classified = Vec::new();
        for span in tokens {
            assert_eq!(span.start, offset);
            assert!(span.end > span.start);
            classified.push((span.kind, &text[span.start as usize..span.end as usize]));
            offset = span.end;
        }
        assert_eq!(offset as usize, text.len());
        assert!(classified.contains(&(SyntaxKind::BlockComment, "/* ♪ */")));
        assert!(classified.contains(&(SyntaxKind::PitchLit, "C#4")));
        assert!(classified.contains(&(SyntaxKind::DurationLit, ":16.")));
        assert!(classified.contains(&(SyntaxKind::PitchLit, "g4")));
        assert!(spans("").is_empty());
    }
}

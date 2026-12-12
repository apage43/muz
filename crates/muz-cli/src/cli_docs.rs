//! `mz docs`: the bundled documentation topics.

use crate::errors::usage;
use anyhow::Result;

pub fn run_docs(topic: Option<&str>) -> Result<String> {
    const INDEX: &str = include_str!("../../../docs/README.md");
    const ARCH: &str = include_str!("../../../docs/architecture.md");
    const LANG: &str = include_str!("../../../docs/language-reference.md");
    const GATES: &str = include_str!("../../../docs/cli-and-gates.md");
    const DESK: &str = include_str!("../../../docs/desk-and-collaboration.md");
    const FRICTION: &str = include_str!("../../../docs/composer-friction.md");
    const STD: &str = include_str!("../../../std/README.md");
    const PACKS: &str = include_str!("../../../packs/README.md");
    const TOPICS: &str = "index, lang, check, desk, architecture, friction, fields, std, packs";

    let key = topic.unwrap_or("index").trim().to_ascii_lowercase();
    match key.as_str() {
        "" | "index" | "readme" => Ok(format!(
            "{INDEX}\n\nAvailable `mz docs <topic>` topics: {TOPICS}"
        )),
        "fields" => Ok(muz_score::eval::field_reference()),
        "std" | "stdlib" | "library" => Ok(STD.to_owned()),
        "packs" | "pack" => Ok(PACKS.to_owned()),
        "lang" | "language" | "language-reference" | "syntax" => Ok(LANG.to_owned()),
        "check" | "checks" | "gates" | "cli" | "cli-and-gates" => Ok(GATES.to_owned()),
        "desk" | "collab" | "desk-and-collaboration" => Ok(DESK.to_owned()),
        "arch" | "architecture" => Ok(ARCH.to_owned()),
        "friction" | "composer-friction" => Ok(FRICTION.to_owned()),
        other => Err(usage(format!(
            "unknown docs topic `{other}`; expected one of: {TOPICS}"
        ))),
    }
}

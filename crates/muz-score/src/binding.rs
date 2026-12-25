//! Name binding for the compiler: typed binding diagnostics, free-variable
//! collection, per-module scopes and the `let`/`part` dependency order.

use crate::eval::Value;
use muz_syntax::*;
use muz_types::DiagCode;
use muz_types::{ByteSpan, CANONICAL_PPQ, Diagnostic, DiagnosticSeverity, Meter};
use std::collections::{BTreeMap, BTreeSet};

/// Where a part name was expected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartRole {
    OverrideTarget,
    TrackSource,
}

/// The ignored fields of an imported clock. A value is present if it
/// is statically fixed across every section of the imported declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ImportedTiming {
    Tempo(Option<f64>),
    Meter(Option<Meter>),
    Both(Option<f64>, Option<Meter>),
}

impl ImportedTiming {
    fn message(self, provider: &str) -> String {
        let tempo = |bpm: Option<f64>| match bpm {
            Some(bpm) => format!("{bpm} BPM"),
            None => "varying tempo".to_owned(),
        };
        let meter = |signature: Option<Meter>| match signature {
            Some(m) => format!("{}/{}", m.beats, m.unit),
            None => "changing meter".to_owned(),
        };
        match self {
            Self::Tempo(t) => format!(
                "File uses default 120 BPM. Timing declared by `{provider}` ({tempo}) is ignored. Declare `tempo` in this file.",
                tempo = tempo(t),
            ),
            Self::Meter(m) => format!(
                "File uses default 4/4. Timing declared by `{provider}` ({meter}) is ignored. Declare `meter` in this file.",
                meter = meter(m),
            ),
            Self::Both(t, m) => format!(
                "File uses default 120 BPM and 4/4. Timing declared by `{provider}` ({tempo}, {meter}) is ignored. Declare `tempo` and `meter` in this file.",
                tempo = tempo(t),
                meter = meter(m),
            ),
        }
    }
}

/// A binding or spine problem found while compiling, before it is rendered
/// as a [`Diagnostic`].
#[derive(Clone, Debug, PartialEq)]
pub enum BindIssue {
    /// A part or override names a section the form does not have.
    UnknownSection {
        name: String,
        candidates: Vec<String>,
    },
    /// The section exists but not that many times.
    UnknownOccurrence {
        name: String,
        occurrence: u32,
        count: u32,
    },
    /// An override or track names a part that is not declared. A warning when
    /// only part of the project is loaded, since a sibling file may declare it.
    UnknownPart {
        name: String,
        role: PartRole,
        candidates: Vec<String>,
        partial_project: bool,
    },
    /// `[bars a..b]` is reversed, empty, starts before bar 1 or ends past the section.
    BadBarRange {
        start_bar: u32,
        end_bar: u32,
        section: String,
        section_bars: u32,
    },
    /// Two overrides of the same part cover the same bars of one section occurrence.
    OverlappingOverrides { part: String, section: String },
    /// A `score` or `drums` block holds more bars than its section. A warning
    /// when the bars that do not fit hold no notes.
    MusicPastSection {
        part: String,
        /// Where the block was lowered, as a phrase: "section `a#1`", "the form".
        place: String,
        /// The bars written: the bars of the notation when they are known.
        written_bars: u32,
        place_bars: u32,
        notes_lost: bool,
    },
    /// A pattern value written in bars of one meter, placed where the bars
    /// have another, after its notes changed too much to lay it out again.
    PatternBarsMisaligned {
        part: String,
        place: String,
        /// The first bar (from 1) that no longer starts on a bar of the place.
        bar: u32,
        /// The meter the value's bars were laid out in.
        written_in: Meter,
    },
    /// A bar of a pattern value that fitted the meter it was written in but
    /// is longer than the bar of the place it lands on.
    PatternBarOverfull {
        part: String,
        place: String,
        bar: crate::eval::OverfullBar,
    },
    /// One part is declared with two different voice modes.
    ConflictingVoiceModes {
        part: String,
        first: String,
        second: String,
    },
    /// Two declarations in reach of each other share a name.
    DuplicateName {
        name: String,
        first_kind: &'static str,
        second_kind: &'static str,
        /// The file of the first declaration when it is not this one.
        first_file: Option<String>,
    },
    /// A used name is supplied by more than one import, or by an import and a part.
    AmbiguousName { name: String, origins: Vec<String> },
    /// Modules import each other.
    ImportCycle { chain: Vec<String> },
    /// A project file sits where a `std/` or `packs/` import would resolve.
    ShadowsStd {
        import: String,
        project_file: String,
    },
    /// `pub` is not part of the language.
    PubRemoved,
    /// `let` bindings and parts that need each other.
    DependencyCycle { names: Vec<String> },
    /// `part x = <expr>` did not evaluate to a pattern.
    NotAPattern { part: String, found: &'static str },
    /// A track or bus stage that is not a device, where one belongs.
    NotADevice {
        /// "an instrument" or "an effect".
        expected: &'static str,
        found: &'static str,
    },
    /// Two tracks or two buses share a name.
    DuplicateRoute { kind: &'static str, name: String },
    /// `#{...}` inside `score` is not a pattern, pitch or list of pitches.
    SpliceType { found: &'static str },
    /// A note annotation argument has the wrong type.
    AnnotationType {
        annotation: &'static str,
        expected: &'static str,
        found: &'static str,
    },
    /// A part no track plays.
    UnroutedPart { part: String },
    /// One drum group lists the same lane twice, so both land in one bar.
    DuplicateDrumLane { lane: String },
    /// A `use` whose module was not loaded; `reason` says why a module this binary carries
    /// could not be loaded from its built-in copy.
    ModuleNotLoaded {
        import: String,
        reason: Option<String>,
    },
    /// An expression in a spine declaration failed to evaluate.
    SpineEval { item: &'static str, message: String },
    /// An expression in a spine declaration has the wrong type.
    SpineType {
        item: &'static str,
        expected: &'static str,
        found: &'static str,
    },
    /// A chord symbol produced by a `harmony` splice does not parse.
    BadChord { text: String },
    /// `@name` on a note is not an articulation the score knows.
    UnknownAnnotation {
        name: String,
        candidates: Vec<String>,
    },
    /// `@vel(...)` outside 0..1 (or 0%..100%).
    VelocityOutOfRange { found: f64 },
    /// A `drums` lane name that maps to no drum sound.
    UnknownDrumLane {
        lane: String,
        candidates: Vec<String>,
    },
    /// A drum lane whose step count does not divide its bar evenly.
    UnevenDrumSteps {
        lane: String,
        steps: u32,
        meter: Meter,
    },
    /// A `^n` degree note where the part has no chord.
    DegreeWithoutChord {
        part: String,
        section: String,
        bar: u32,
    },
    /// A spine declaration, or one section's entry in it, is written twice.
    DuplicateSpine {
        /// What is repeated, as a phrase: "`meter`", "the `tempo` of `b`".
        item: String,
        /// The file of the first declaration when it is not this one.
        first_file: Option<String>,
    },
    /// A mid-section meter change names a bar the section does not have.
    MeterChangePastSection {
        section: String,
        bar: u32,
        section_bars: u32,
    },
    /// A meter change written as an offset falls inside a bar.
    MeterChangeInsideBar {
        section: String,
        offset_beats: f64,
        bar: u32,
    },
    /// `pickup` is negative or longer than a bar.
    BadPickup { pickup_beats: f64, bar_beats: f64 },
    /// The form has a section named `pickup` and the piece declares a pickup.
    PickupSectionClash,
    /// A lyric word has letters the English pronunciation cannot read.
    LyricNotEnglish {
        word: String,
        /// What is sung instead: the letters that are kept, or nothing.
        kept: String,
    },
    /// Two declarations of one part at the same level (both `in verse`, or
    /// both without `in`) cover the same section occurrence, so both sound.
    DuplicatePartPlacement { part: String, section: String },
    /// The right-hand side of an `automate` is not what it needs to be: a
    /// ramp endpoint that is not a number, or a curve that is not a curve or
    /// has no points.
    AutomationValue {
        expected: &'static str,
        found: &'static str,
    },
    /// A sibling `.mz` file next to `spine.mz` declares no piece items and is
    /// not imported by any file in the directory compile.
    UnreferencedSiblingFile { file_name: String },
    /// A file beside `spine.mz` explicitly imports `spine.mz` even though
    /// implicit spine binding is already active.
    RedundantSpineImport {
        import: String,
        alias: Option<String>,
    },
    IgnoredImportedTiming {
        provider: String,
        timing: ImportedTiming,
    },
    /// A `spine.mz` declaration shares a name with a core builtin, shadowing
    /// it in every file of the piece.
    SpineShadowsBuiltin { name: String, kind: &'static str },
    /// Automating `<target>.gain` when `<target>` also has a `gain` insert.
    AmbiguousTrackGainTarget { target: String, kind: &'static str },
}

impl BindIssue {
    pub fn code(&self) -> DiagCode {
        match self {
            Self::UnknownSection { .. } => DiagCode::E0360,
            Self::UnknownOccurrence { .. } => DiagCode::E0361,
            Self::UnknownPart {
                partial_project, ..
            } => {
                if *partial_project {
                    DiagCode::W0310
                } else {
                    DiagCode::E0362
                }
            }
            Self::BadBarRange { .. } => DiagCode::E0363,
            Self::OverlappingOverrides { .. } => DiagCode::E0364,
            Self::MusicPastSection { notes_lost, .. } => {
                if *notes_lost {
                    DiagCode::E0365
                } else {
                    DiagCode::W0311
                }
            }
            Self::ConflictingVoiceModes { .. } => DiagCode::E0366,
            Self::DuplicateName { .. } => DiagCode::E0367,
            Self::AmbiguousName { .. } => DiagCode::E0368,
            Self::ImportCycle { .. } => DiagCode::E0369,
            Self::ShadowsStd { .. } => DiagCode::E0370,
            Self::PubRemoved => DiagCode::E0371,
            Self::DependencyCycle { .. } => DiagCode::E0372,
            Self::NotAPattern { .. } => DiagCode::E0373,
            Self::NotADevice { .. } => DiagCode::E0351,
            Self::DuplicateRoute { .. } => DiagCode::E0374,
            Self::SpliceType { .. } => DiagCode::E0375,
            Self::AnnotationType { .. } => DiagCode::E0376,
            Self::UnroutedPart { .. } => DiagCode::W0312,
            Self::DuplicateDrumLane { .. } => DiagCode::W0313,
            Self::ModuleNotLoaded { .. } => DiagCode::E0301,
            Self::SpineEval { .. } => DiagCode::E0380,
            Self::SpineType { .. } => DiagCode::E0381,
            Self::BadChord { .. } => DiagCode::E0382,
            Self::UnknownAnnotation { .. } => DiagCode::E0377,
            Self::VelocityOutOfRange { .. } => DiagCode::E0378,
            Self::UnknownDrumLane { .. } => DiagCode::E0379,
            Self::UnevenDrumSteps { .. } => DiagCode::W0314,
            Self::DegreeWithoutChord { .. } => DiagCode::E0383,
            Self::DuplicateSpine { .. } => DiagCode::E0384,
            Self::MeterChangePastSection { .. } | Self::MeterChangeInsideBar { .. } => {
                DiagCode::E0385
            }
            Self::BadPickup { .. } => DiagCode::E0386,
            Self::PickupSectionClash => DiagCode::E0387,
            Self::LyricNotEnglish { .. } => DiagCode::W0315,
            Self::AutomationValue { .. } => DiagCode::E0388,
            Self::DuplicatePartPlacement { .. } => DiagCode::W0316,
            Self::PatternBarsMisaligned { .. } => DiagCode::W0317,
            Self::PatternBarOverfull { .. } => DiagCode::W0301,
            Self::UnreferencedSiblingFile { .. } => DiagCode::W0318,
            Self::RedundantSpineImport { .. } => DiagCode::W0319,
            Self::IgnoredImportedTiming { .. } => DiagCode::W0322,
            Self::SpineShadowsBuiltin { .. } => DiagCode::W0320,
            Self::AmbiguousTrackGainTarget { .. } => DiagCode::W0321,
        }
    }

    pub fn severity(&self) -> DiagnosticSeverity {
        self.code().severity()
    }

    pub fn message(&self) -> String {
        let list = |xs: &[String]| {
            xs.iter()
                .map(|x| format!("`{x}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let hint = |xs: &[String]| {
            if xs.is_empty() {
                String::new()
            } else {
                format!("; did you mean {}?", list(xs))
            }
        };
        match self {
            Self::UnknownSection { name, candidates } => {
                format!("unknown section `{name}`{}", hint(candidates))
            }
            Self::UnknownOccurrence {
                name,
                occurrence,
                count,
            } => format!(
                "section `{name}` has no occurrence #{occurrence}; it appears {count} time(s) in the form"
            ),
            Self::UnknownPart {
                name,
                role,
                candidates,
                partial_project,
            } => {
                let what = match role {
                    PartRole::OverrideTarget => "override of",
                    PartRole::TrackSource => "track plays",
                };
                let scope = if *partial_project {
                    " in the loaded files"
                } else {
                    ""
                };
                format!("{what} unknown part `{name}`{scope}{}", hint(candidates))
            }
            Self::BadBarRange {
                start_bar,
                end_bar,
                section,
                section_bars,
            } => format!(
                "`[bars {start_bar}..{end_bar}]` is not a valid bar range in section `{section}`, which has {section_bars} bars; the end bar is exclusive, so the full range is `[bars 1..{}]`",
                section_bars + 1
            ),
            Self::OverlappingOverrides { part, section } => format!(
                "override of part `{part}` overlaps an earlier override in section `{section}`"
            ),
            Self::MusicPastSection {
                part,
                place,
                written_bars,
                place_bars,
                notes_lost,
            } => {
                let effect = if *notes_lost {
                    "the notes past the end are dropped"
                } else {
                    "the extra bars hold no notes"
                };
                if written_bars > place_bars {
                    format!(
                        "part `{part}` writes {written_bars} bars into {place}, which holds {place_bars}; {effect}"
                    )
                } else {
                    format!(
                        "part `{part}` writes {written_bars} bars into {place}, which holds {place_bars}, but some bars exceed their meter and run past the end; {effect}"
                    )
                }
            }
            Self::PatternBarsMisaligned {
                part,
                place,
                bar,
                written_in,
            } => format!(
                "part `{part}`: pattern written in {}/{} no longer aligns at bar {bar} with {place}, which has a different meter; place the pattern before changing its timing, or write it for that meter",
                written_in.beats, written_in.unit
            ),
            Self::PatternBarOverfull { part, place, bar } => {
                let beats = |ticks: i64| beats_text(ticks as f64 / CANONICAL_PPQ as f64);
                format!(
                    "part `{part}`: bar {} of the pattern lasts {} quarter-note beats, but the {}/{} bar of {place} holds {}; everything after it starts late",
                    bar.bar,
                    beats(bar.length),
                    bar.meter.beats,
                    bar.meter.unit,
                    beats(bar.holds),
                )
            }
            Self::ConflictingVoiceModes {
                part,
                first,
                second,
            } => format!(
                "part `{part}` is declared `{second}` here and `{first}` elsewhere; a part has one voice mode"
            ),
            Self::DuplicateName {
                name,
                first_kind,
                second_kind,
                first_file,
            } => {
                // A part may be declared before or after the clashing value.
                let place = match first_file {
                    Some(file) => format!("in `{file}`"),
                    None => "elsewhere in this file".to_owned(),
                };
                format!(
                    "`{name}` is declared as a {second_kind} here and as a {first_kind} {place}"
                )
            }
            Self::AmbiguousName { name, origins } => format!(
                "`{name}` is ambiguous: it comes from {}; import with `as` and qualify it",
                list(origins)
            ),
            Self::ImportCycle { chain } => {
                format!("import cycle: {}", chain.join(" -> "))
            }
            Self::ShadowsStd {
                import,
                project_file,
            } => format!(
                "project file `{project_file}` shadows the library module `{import}`; rename or move it"
            ),
            Self::PubRemoved => {
                "`pub` is not part of the language: every top-level declaration is visible to importers"
                    .to_owned()
            }
            Self::DependencyCycle { names } => {
                format!("{} depend on each other", list(names))
            }
            Self::NotAPattern { part, found } => {
                format!("part `{part}` must be a pattern, found {found}")
            }
            Self::NotADevice { expected, found } => format!(
                "this stage must be {expected}, found {found}; a track is `<part or pattern> -> <instrument> -> <effects> -> <bus>`, a bus `<effects> -> <bus>`"
            ),
            Self::DuplicateRoute { kind, name } => {
                format!("{kind} `{name}` is declared more than once")
            }
            Self::SpliceType { found } => format!(
                "a `#{{...}}` splice in `score` must be a pattern, a pitch or a list of pitches, found {found}"
            ),
            Self::AnnotationType {
                annotation,
                expected,
                found,
            } => format!("`@{annotation}` takes {expected}, found {found}"),
            Self::UnroutedPart { part } => format!("part `{part}` is not played by any track"),
            Self::DuplicateDrumLane { lane } => format!(
                "drum lane `{lane}` appears twice in one group, so both rows land in the same bar; end each bar's rows with `* 1`"
            ),
            Self::ModuleNotLoaded {
                import,
                reason: None,
            } => format!("could not resolve imported `.mz` module `{import}`"),
            Self::ModuleNotLoaded {
                import,
                reason: Some(reason),
            } => format!("could not load imported `.mz` module `{import}`: {reason}"),
            Self::SpineEval { item, message } => format!("{item}: {message}"),
            Self::SpineType {
                item,
                expected,
                found,
            } => format!("{item} must be {expected}, found {found}"),
            Self::BadChord { text } => format!("`{text}` is not a chord symbol"),
            Self::UnknownAnnotation { name, candidates } => {
                format!("unknown note annotation `@{name}`{}", hint(candidates))
            }
            Self::VelocityOutOfRange { found } => {
                format!("`@vel` takes 0..1 or 0%..100%, found {found}")
            }
            Self::UnknownDrumLane { lane, candidates } => {
                format!("unknown drum lane `{lane}`{}", hint(candidates))
            }
            Self::UnevenDrumSteps { lane, steps, meter } => {
                let step_beats = meter.bar_ticks().0 as f64 / *steps as f64 / CANONICAL_PPQ as f64;
                let text = format!("{step_beats:.3}");
                let beats = text.trim_end_matches('0').trim_end_matches('.');
                format!(
                    "drum lane `{lane}` divides a {}/{} bar into {steps} steps of {beats} beats; check for a missing or extra step",
                    meter.beats, meter.unit
                )
            }
            Self::DegreeWithoutChord { part, section, bar } => format!(
                "part `{part}` uses `^` degree notes in bar {bar} of section `{section}`, where no chord is active; add `harmony` there or write pitches"
            ),
            Self::DuplicateSpine { item, first_file } => {
                let place = match first_file {
                    Some(file) => format!("in `{file}`"),
                    None => "earlier in this file".to_owned(),
                };
                format!("{item} is declared more than once; the first is {place}")
            }
            Self::MeterChangePastSection {
                section,
                bar,
                section_bars,
            } => format!(
                "meter change at bar {bar} is outside section `{section}`, which has {section_bars} bars"
            ),
            Self::MeterChangeInsideBar {
                section,
                offset_beats,
                bar,
            } => format!(
                "meter change {} beats into section `{section}` falls inside bar {bar}; meter changes must fall on a barline",
                beats_text(*offset_beats)
            ),
            Self::BadPickup {
                pickup_beats,
                bar_beats,
            } => format!(
                "pickup of {} beats must be longer than 0 and no longer than a bar ({} beats)",
                beats_text(*pickup_beats),
                beats_text(*bar_beats)
            ),
            Self::PickupSectionClash => format!(
                "section name `{}` is reserved for the pickup bar; rename it in `form`",
                muz_types::PICKUP_SECTION
            ),
            Self::LyricNotEnglish { word, kept } => {
                if kept.is_empty() {
                    format!(
                        "lyric word `{word}` has no English letters, so it is sung as a neutral vowel; spell it in English letters or ARPAbet"
                    )
                } else {
                    format!(
                        "lyric word `{word}` has letters outside English spelling, so it is sung as `{kept}`; spell it in English letters or ARPAbet"
                    )
                }
            }
            Self::DuplicatePartPlacement { part, section } => format!(
                "part `{part}` is declared again for section `{section}`, so both declarations sound there; merge them, or `stack([...])` two voices in one"
            ),
            Self::AutomationValue { expected, found } => {
                format!("`automate` takes {expected}, found {found}")
            }
            Self::UnreferencedSiblingFile { file_name } => format!(
                "sibling file `{file_name}` declares no parts or routing and is not imported by any file in this directory; import it with `use` or move it out of the piece directory"
            ),
            Self::RedundantSpineImport { import, alias } => match alias {
                Some(alias) => format!(
                    "redundant `use \"{import}\" as {alias}`: files beside `spine.mz` already receive its declarations implicitly"
                ),
                None => format!(
                    "redundant `use \"{import}\"`: files beside `spine.mz` already receive its declarations implicitly"
                ),
            },
            Self::IgnoredImportedTiming { provider, timing } => timing.message(provider),
            Self::SpineShadowsBuiltin { name, kind } => format!(
                "`spine.mz` declares `{name}` as a {kind}, which shadows the core builtin `{name}` in every file of this piece; rename it to avoid shadowing the builtin"
            ),
            Self::AmbiguousTrackGainTarget { target, kind } => format!(
                "`{target}.gain` targets the {kind} fader, but {kind} `{target}` also has a `gain` insert; write `{target}.gain_db` for the fader or `{target}.gain.gain_db` for the insert"
            ),
        }
    }

    pub fn diagnostic(&self, file: &str, span: ByteSpan) -> Diagnostic {
        Diagnostic {
            code: self.code().to_owned(),
            severity: self.severity(),
            file: file.to_owned(),
            span,
            message: self.message(),
        }
    }
}

/// A beat count with at most three decimals and no trailing zeros.
fn beats_text(beats: f64) -> String {
    let text = format!("{beats:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Short noun for a value's type, for diagnostics.
pub(crate) fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Num { .. } => "a number",
        Value::Str(_) => "a string",
        Value::List(_) => "a list",
        Value::Record(_) => "a record",
        Value::Range { .. } => "a range",
        Value::SendAt { .. } => "a send",
        Value::Closure(_) => "a function",
        Value::Module(_) => "a module",
        Value::Pattern(_) => "a pattern",
        Value::Device(_) => "a device",
        Value::Curve(_) => "a curve",
        Value::Ir(_) => "an impulse response",
        Value::Modifier(_) => "a modifier",
        Value::PatchRef { .. } => "a patch",
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let subst = prev[j] + usize::from(ca != cb);
            cur.push(subst.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Up to three names closest to `name`, nearest first.
pub(crate) fn nearest<'a>(name: &str, pool: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let limit = (name.chars().count() / 2).max(2);
    let mut scored: Vec<(usize, &str)> = pool
        .into_iter()
        .filter(|c| *c != name)
        .map(|c| (edit_distance(name, c), c))
        .filter(|(d, _)| *d <= limit)
        .collect();
    scored.sort();
    scored.dedup();
    scored
        .into_iter()
        .take(3)
        .map(|(_, c)| c.to_owned())
        .collect()
}

// ============================================================================
// Free variables
// ============================================================================

/// Identifiers an expression reads that it does not bind itself, each with
/// the span of its first use.
#[derive(Clone, Debug, Default)]
pub(crate) struct FreeVars {
    pub names: BTreeMap<String, ByteSpan>,
    /// Qualified `<ident>.<field>` reads where `<ident>` is not locally bound.
    pub qualified: Vec<(String, String, ByteSpan)>,
    /// The part of `names` looked up as values: not a called name, nor a word its
    /// position reads as a symbol (`strum(up)`).
    pub values: BTreeMap<String, ByteSpan>,
    /// The part of `names` called as functions.
    pub calls: BTreeMap<String, ByteSpan>,
    bound: Vec<String>,
}

impl FreeVars {
    pub fn of_expr(expr: &Expr) -> Self {
        let mut fv = Self::default();
        fv.expr(expr);
        fv
    }

    pub fn expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Number { .. }
            | ExprKind::Bool(_)
            | ExprKind::StringLit(_)
            | ExprKind::PitchLit { .. } => {}
            ExprKind::Drums(drums) => self.drums(drums),
            ExprKind::Ident(name) => {
                if !self.bound.iter().any(|b| b == name) {
                    self.names.entry(name.clone()).or_insert(expr.span);
                    self.values.entry(name.clone()).or_insert(expr.span);
                }
            }
            ExprKind::Field { base, field } => {
                if let ExprKind::Ident(name) = &base.kind
                    && !self.bound.iter().any(|b| b == name)
                {
                    self.qualified
                        .push((name.clone(), field.name.clone(), expr.span));
                }
                self.expr(base);
            }
            ExprKind::Index { base, index } => {
                self.expr(base);
                self.expr(index);
            }
            ExprKind::Unary { expr, .. } | ExprKind::Spread(expr) => self.expr(expr),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            ExprKind::Call { callee, args } => {
                match &callee.kind {
                    ExprKind::Ident(name) => {
                        if !self.bound.iter().any(|b| b == name) {
                            self.names.entry(name.clone()).or_insert(callee.span);
                            self.calls.entry(name.clone()).or_insert(callee.span);
                        }
                    }
                    _ => self.expr(callee),
                }
                let called = muz_sema::expr_dotted_name(callee);
                for (i, a) in args.iter().enumerate() {
                    let position = args[..i].iter().filter(|a| a.name.is_none()).count();
                    let name = a.name.as_ref().map(|n| n.name.as_str());
                    self.argument(called.as_deref(), name, position, &a.value);
                }
            }
            ExprKind::List(items) => {
                for i in items {
                    self.expr(i);
                }
            }
            ExprKind::Record(entries) => {
                for e in entries {
                    match e {
                        RecordEntry::Field { key, value, .. } => {
                            self.argument(None, Some(key), 0, value)
                        }
                        RecordEntry::Spread { expr, .. } => self.expr(expr),
                    }
                }
            }
            ExprKind::Lambda { params, body } => {
                let depth = self.bound.len();
                self.params(params);
                self.expr(body);
                self.bound.truncate(depth);
            }
            ExprKind::Score(score) => self.score(score),
            ExprKind::PrefixCmp { rhs, .. } => self.expr(rhs),
            ExprKind::Block { stmts, tail } => self.block(stmts, tail.as_deref()),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond);
                self.expr(then_branch);
                if let Some(e) = else_branch {
                    self.expr(e);
                }
            }
        }
    }

    fn argument(&mut self, callee: Option<&str>, name: Option<&str>, at: usize, value: &Expr) {
        match &value.kind {
            ExprKind::Ident(word) if crate::eval::symbol_word_for(callee, name, at, word) => {
                if !self.bound.iter().any(|b| b == word) {
                    self.names.entry(word.clone()).or_insert(value.span);
                }
            }
            _ => self.expr(value),
        }
    }

    /// A default may read the parameters before it.
    fn params(&mut self, params: &[ParamDecl]) {
        for p in params {
            if let Some(d) = &p.default {
                self.expr(d);
            }
            self.bound.push(p.name.name.clone());
        }
    }

    fn block(&mut self, stmts: &[Stmt], tail: Option<&Expr>) {
        let depth = self.bound.len();
        for s in stmts {
            match s {
                Stmt::Let(ld) => {
                    self.expr(&ld.value);
                    self.bound.push(ld.name.name.clone());
                }
                Stmt::Node(ns) => {
                    self.expr(&ns.value);
                    self.bound.push(ns.name.name.clone());
                }
                Stmt::Out(e, _) | Stmt::Expr(e) | Stmt::Return(Some(e), _) => self.expr(e),
                Stmt::Return(None, _) => {}
            }
        }
        if let Some(t) = tail {
            self.expr(t);
        }
        self.bound.truncate(depth);
    }

    pub fn fn_decl(&mut self, fd: &FnDecl) {
        let depth = self.bound.len();
        self.params(&fd.params);
        self.block(&fd.body, fd.tail.as_deref());
        self.bound.truncate(depth);
    }

    pub fn score(&mut self, score: &ScoreBlock) {
        for seg in &score.segments {
            for bar in &seg.bars {
                for item in &bar.items {
                    match item {
                        ScoreItem::Note { annotations, .. } => self.annotations(annotations),
                        ScoreItem::Chord {
                            pitches,
                            annotations,
                            ..
                        } => {
                            for gp in pitches {
                                self.annotations(&gp.annotations);
                            }
                            self.annotations(annotations);
                        }
                        ScoreItem::Rest { .. } => {}
                        ScoreItem::Interpolation { expr, .. } => self.expr(expr),
                    }
                }
            }
        }
    }

    fn annotations(&mut self, annotations: &[NoteAnnotation]) {
        for ann in annotations {
            match ann {
                NoteAnnotation::Dynamic { .. } | NoteAnnotation::Hairpin { .. } => {}
                NoteAnnotation::Velocity { expr, .. } | NoteAnnotation::Glide { expr, .. } => {
                    self.expr(expr)
                }
                NoteAnnotation::Articulation { args, .. } => {
                    for a in args {
                        self.expr(&a.value);
                    }
                }
            }
        }
    }

    /// The expressions in the step annotations of a `drums` block (`x@vel(v)`).
    pub fn drums(&mut self, drums: &muz_syntax::DrumsBlock) {
        for group in &drums.groups {
            for lane in &group.lanes {
                for (_, anns) in &lane.step_annotations {
                    self.annotations(anns);
                }
            }
        }
    }

    fn harmony_bars(&mut self, bars: &[HarmonyBar]) {
        for bar in bars {
            for atom in &bar.atoms {
                if let HarmonyAtom::Interpolation(e) = atom {
                    self.expr(e);
                }
            }
        }
    }

    pub fn part_body(&mut self, body: &PartBody) {
        if let Some((bars, _)) = &body.local_harmony {
            self.harmony_bars(bars);
        }
        if let Some(score) = &body.score {
            self.score(score);
        }
        if let Some(drums) = &body.drums {
            self.drums(drums);
        }
        if let Some(lyrics_expr) = &body.lyrics_expr {
            self.expr(lyrics_expr);
        }
        for m in &body.modifiers {
            self.expr(m);
        }
    }

    pub fn part_decl(&mut self, p: &PartDecl) {
        if let Some(e) = &p.pattern_expr {
            self.expr(e);
        }
        self.part_body(&p.body);
    }

    fn tempo_spec(&mut self, spec: &TempoSpec) {
        if let TempoSpec::Curve(e) = spec {
            self.expr(e);
        }
    }

    /// Everything a top-level item evaluates. Patch bodies are compiled
    /// separately and are not walked.
    pub fn item(&mut self, item: &Item) {
        match item {
            Item::Piece(_)
            | Item::Use(_)
            | Item::Asset(_)
            | Item::Key(_)
            | Item::Form(_)
            | Item::Patch(_) => {}
            Item::Let(ld) => self.expr(&ld.value),
            Item::Fn(fd) => self.fn_decl(fd),
            Item::Pickup(p) => self.expr(&p.duration),
            Item::Tail(t) => self.expr(&t.duration),
            Item::Meter(m) => {
                for ov in &m.overrides {
                    if let Some(e) = &ov.at_offset {
                        self.expr(e);
                    }
                }
            }
            Item::Tempo(t) => {
                self.tempo_spec(&t.default);
                for ov in &t.overrides {
                    self.tempo_spec(&ov.tempo);
                }
            }
            Item::Harmony(h) => self.harmony_bars(&h.bars),
            Item::Part(p) => self.part_decl(p),
            Item::Override(o) => self.part_body(&o.body),
            Item::Track(t) => {
                self.expr(&t.device);
                for e in &t.inserts {
                    self.expr(e);
                }
                for e in [&t.gain_db, &t.pan, &t.sends].into_iter().flatten() {
                    self.expr(e);
                }
            }
            Item::Bus(b) => {
                for e in &b.inserts {
                    self.expr(e);
                }
                for e in [&b.gain_db, &b.pan, &b.sends].into_iter().flatten() {
                    self.expr(e);
                }
            }
            Item::Automate(a) => match &a.body {
                AutomateBody::Ramp { from, to, .. } => {
                    self.expr(from);
                    self.expr(to);
                }
                AutomateBody::Curve(e) => self.expr(e),
            },
            Item::Mute(m) => self.expr(&m.window),
            Item::Check(c) => match &c.kind {
                CheckKind::Rules { rules, .. } => {
                    for r in rules {
                        for a in &r.args {
                            self.expr(&a.value);
                        }
                    }
                }
                CheckKind::Assert { expr, message } => {
                    self.expr(expr);
                    if let Some(m) = message {
                        self.expr(m);
                    }
                }
            },
        }
    }
}

// ============================================================================
// Module scopes
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeclKind {
    Let,
    Fn,
    Patch,
    Asset,
    Alias,
}

impl DeclKind {
    pub fn noun(self) -> &'static str {
        match self {
            Self::Let => "`let`",
            Self::Fn => "`fn`",
            Self::Patch => "`patch`",
            Self::Asset => "`asset`",
            Self::Alias => "module alias",
        }
    }
}

/// What a name means inside one module.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Binding {
    /// Declared in this module. `target` is the imported module of an alias.
    Own {
        kind: DeclKind,
        span: ByteSpan,
        target: Option<String>,
    },
    /// Declared in `origin` and brought in by a bare `use` or by the spine.
    Import { origin: String },
    /// Supplied by more than one import; not bound.
    Ambiguous { origins: Vec<String> },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ModuleScope {
    /// Part of the piece's shared top-level namespace, as opposed to a `std/`
    /// or `packs/` library module, an aliased helper module, or an external
    /// spine provider.
    pub is_project: bool,
    pub names: BTreeMap<String, Binding>,
    /// Track and bus names, readable through a module alias as routing symbols.
    pub routing: BTreeSet<String>,
    /// Track names declared in this module (exposed via `<alias>.tracks`).
    pub tracks: BTreeSet<String>,
    /// Bus names declared in this module (exposed via `<alias>.buses`).
    pub buses: BTreeSet<String>,
    /// Parts declared in this module (exposed via `<alias>.<part>`).
    pub own_parts: BTreeSet<String>,
}

impl ModuleScope {
    /// Names a `use` of this module brings into the importer.
    pub fn exports(&self) -> impl Iterator<Item = (&String, DeclKind)> {
        self.names.iter().filter_map(|(n, b)| match b {
            Binding::Own { kind, .. } if *kind != DeclKind::Alias => Some((n, *kind)),
            _ => None,
        })
    }
}

/// One resolved `use` of a module, in source order.
#[derive(Clone, Debug)]
pub(crate) struct UseEdge {
    pub alias: Option<Ident>,
    pub target: String,
}

/// Input to scope building for one loaded module, in load order.
pub(crate) struct ModuleInput<'a> {
    pub key: String,
    pub items: &'a [Item],
    pub uses: Vec<UseEdge>,
    /// Shares the piece's top-level namespace (as opposed to `std/`/`packs/`,
    /// aliased-only helper modules, or external spine providers).
    pub is_project: bool,
    /// True when this module is the piece's `spine.mz`.
    pub is_spine: bool,
    /// The spine module this one sees implicitly, if any.
    pub implicit_spine: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Scopes {
    pub modules: BTreeMap<String, ModuleScope>,
    /// Every declared part with the module and span of its first declaration.
    pub parts: BTreeMap<String, (String, ByteSpan)>,
    /// Core builtin names shadowed by `spine.mz` declarations (`name -> spine key`).
    pub spine_shadowed_builtins: BTreeMap<String, String>,
}

/// True when `name` is a core builtin function, bare device constructor, or
/// function-form pattern builtin.
pub(crate) fn is_core_builtin(name: &str) -> bool {
    crate::eval::signatures::builtin(name).is_some()
        || crate::eval::signatures::DEVICE_CONSTRUCTORS.contains(&name)
        || crate::eval::signatures::PATTERN_FUNCTION_FORMS.contains(&name)
}

fn import_into(scope: &mut ModuleScope, target_key: &str, target: &ModuleScope) {
    for (name, _) in target.exports() {
        match scope.names.get_mut(name) {
            Some(Binding::Own { .. }) => {}
            Some(Binding::Import { origin }) => {
                if origin != target_key {
                    let origins = vec![origin.clone(), target_key.to_owned()];
                    scope
                        .names
                        .insert(name.clone(), Binding::Ambiguous { origins });
                }
            }
            Some(Binding::Ambiguous { origins }) => {
                if !origins.iter().any(|o| o == target_key) {
                    origins.push(target_key.to_owned());
                }
            }
            None => {
                scope.names.insert(
                    name.clone(),
                    Binding::Import {
                        origin: target_key.to_owned(),
                    },
                );
            }
        }
    }
}

impl Scopes {
    /// Builds every module's scope. `inputs` are in load order, so an imported
    /// module is always built before its importers.
    pub fn build(
        inputs: &[ModuleInput<'_>],
        issues: &mut Vec<Diagnostic>,
        warnings: &mut Vec<Diagnostic>,
    ) -> Self {
        let mut out = Scopes::default();
        for input in inputs {
            for item in input.items {
                if let Item::Part(p) = item
                    && input.is_project
                {
                    out.parts
                        .entry(p.name.name.clone())
                        .or_insert_with(|| (input.key.clone(), p.name.span));
                }
            }
        }
        for input in inputs {
            let mut scope = ModuleScope {
                is_project: input.is_project,
                ..ModuleScope::default()
            };
            let mut declare =
                |scope: &mut ModuleScope, name: &Ident, kind: DeclKind, target: Option<String>| {
                    if let Some(Binding::Own {
                        kind: first_kind, ..
                    }) = scope.names.get(&name.name)
                    {
                        issues.push(
                            BindIssue::DuplicateName {
                                name: name.name.clone(),
                                first_kind: first_kind.noun(),
                                second_kind: kind.noun(),
                                first_file: None,
                            }
                            .diagnostic(&input.key, name.span),
                        );
                        return;
                    }
                    scope.names.insert(
                        name.name.clone(),
                        Binding::Own {
                            kind,
                            span: name.span,
                            target,
                        },
                    );
                };
            for edge in &input.uses {
                if let Some(alias) = &edge.alias {
                    declare(
                        &mut scope,
                        alias,
                        DeclKind::Alias,
                        Some(edge.target.clone()),
                    );
                }
            }
            for item in input.items {
                match item {
                    Item::Asset(a) => declare(&mut scope, &a.name, DeclKind::Asset, None),
                    Item::Let(l) => declare(&mut scope, &l.name, DeclKind::Let, None),
                    Item::Fn(f) => declare(&mut scope, &f.name, DeclKind::Fn, None),
                    Item::Patch(p) => declare(&mut scope, &p.name, DeclKind::Patch, None),
                    Item::Part(p) => {
                        scope.own_parts.insert(p.name.name.clone());
                    }
                    Item::Track(t) => {
                        scope.routing.insert(t.name.name.clone());
                        scope.tracks.insert(t.name.name.clone());
                    }
                    Item::Bus(b) => {
                        scope.routing.insert(b.name.name.clone());
                        scope.buses.insert(b.name.name.clone());
                    }
                    _ => {}
                }
            }
            if input.is_spine {
                for (name, binding) in &scope.names {
                    if let Binding::Own { kind, span, .. } = binding
                        && *kind != DeclKind::Alias
                        && is_core_builtin(name)
                    {
                        out.spine_shadowed_builtins
                            .insert(name.clone(), input.key.clone());
                        warnings.push(
                            BindIssue::SpineShadowsBuiltin {
                                name: name.clone(),
                                kind: kind.noun(),
                            }
                            .diagnostic(&input.key, *span),
                        );
                    }
                }
            }
            for edge in &input.uses {
                if edge.alias.is_none()
                    && let Some(target) = out.modules.get(&edge.target)
                {
                    import_into(&mut scope, &edge.target, target);
                }
            }
            if let Some(spine_key) = &input.implicit_spine
                && let Some(target) = out.modules.get(spine_key)
            {
                // The spine's declarations are part of every project piece file,
                // so a piece file cannot quietly declare the same name again.
                // Aliased helper modules keep their own namespace.
                if input.is_project {
                    for (name, spine_kind) in target.exports() {
                        if let Some(Binding::Own { kind, span, .. }) = scope.names.get(name) {
                            issues.push(
                                BindIssue::DuplicateName {
                                    name: name.clone(),
                                    first_kind: spine_kind.noun(),
                                    second_kind: kind.noun(),
                                    first_file: Some(spine_key.clone()),
                                }
                                .diagnostic(&input.key, *span),
                            );
                        }
                    }
                }
                import_into(&mut scope, spine_key, target);
            }
            // A part shares the project's namespace with the values of every
            // project module, so the same name cannot be both. Aliased helper
            // modules live in their own namespace (`!input.is_project`).
            if input.is_project {
                for (name, binding) in &scope.names {
                    if let Binding::Own { kind, span, .. } = binding
                        && let Some((part_file, _)) = out.parts.get(name)
                    {
                        issues.push(
                            BindIssue::DuplicateName {
                                name: name.clone(),
                                first_kind: "`part`",
                                second_kind: kind.noun(),
                                first_file: Some(part_file.clone()).filter(|f| *f != input.key),
                            }
                            .diagnostic(&input.key, *span),
                        );
                    }
                }
            }
            out.modules.insert(input.key.clone(), scope);
        }
        out
    }

    /// Whether `name` read in `module` means the part of that name.
    pub fn reads_part(&self, module: &str, name: &str) -> bool {
        self.parts.contains_key(name)
            && self.modules.get(module).is_some_and(|s| {
                s.is_project && !matches!(s.names.get(name), Some(Binding::Own { .. }))
            })
    }

    /// Parts read via qualified `<alias>.<part>` accesses in `module`.
    pub fn qualified_parts_read<'a>(
        &'a self,
        module: &str,
        free: &'a FreeVars,
    ) -> impl Iterator<Item = String> + 'a {
        let scope = self.modules.get(module);
        free.qualified.iter().filter_map(move |(alias, field, _)| {
            let scope = scope?;
            let Some(Binding::Own {
                kind: DeclKind::Alias,
                target: Some(target),
                ..
            }) = scope.names.get(alias)
            else {
                return None;
            };
            let target_scope = self.modules.get(target)?;
            target_scope
                .own_parts
                .contains(field)
                .then(|| field.clone())
        })
    }

    /// Reports names a function of `module` reads or calls that nothing binds, so a
    /// typo shows before the function is ever called. `is_routing` tells the ids of
    /// tracks, buses and parts, which read as their own name everywhere.
    pub fn check_unbound(
        &self,
        module: &str,
        function: &FnDecl,
        is_routing: impl Fn(&str) -> bool,
        issues: &mut Vec<Diagnostic>,
    ) {
        use crate::eval::EvalErrorKind;
        let Some(scope) = self.modules.get(module) else {
            return;
        };
        let mut free = FreeVars::default();
        free.fn_decl(function);
        let locals = function.params.iter().map(|p| p.name.name.as_str());
        let bound = |name: &str| scope.names.contains_key(name) || is_routing(name);
        let mut known: Vec<&str> = locals
            .chain(scope.names.keys().map(String::as_str))
            .collect();
        let readable = known.len();
        use crate::eval::signatures::{DEVICE_CONSTRUCTORS, PATTERN_FUNCTION_FORMS, builtin_names};
        for builtin in builtin_names() {
            known.push(builtin);
        }
        known.extend(DEVICE_CONSTRUCTORS.iter().copied());
        known.extend(PATTERN_FUNCTION_FORMS.iter().copied());
        let near =
            |name: &str, pool: &[&str]| crate::eval::nearest_names(name, pool.iter().copied());
        let values = (free.values.iter())
            .filter(|(name, _)| !bound(name) && !crate::eval::is_constant_name(name))
            .map(|(name, span)| {
                let kind = EvalErrorKind::UndefinedName {
                    name: name.clone(),
                    candidates: near(name, &known[..readable]),
                };
                (kind, *span)
            });
        let calls = (free.calls.iter())
            .filter(|(name, _)| !bound(name) && !crate::eval::is_builtin_function(name))
            .map(|(name, span)| {
                let kind = EvalErrorKind::UnknownFunction {
                    name: name.clone(),
                    candidates: near(name, &known),
                };
                (kind, *span)
            });
        for (kind, span) in values.chain(calls) {
            // A name that a sibling file defines is already reported with its import.
            if issues.iter().any(|d| d.file == module && d.span == span) {
                continue;
            }
            let code = kind.code().unwrap_or(DiagCode::E0320);
            issues.push(Diagnostic::new(code, module, span, kind.message()));
        }
    }

    /// Reports uses in `module` of names that have more than one meaning.
    pub fn check_uses(&self, module: &str, free: &FreeVars, issues: &mut Vec<Diagnostic>) {
        let Some(scope) = self.modules.get(module) else {
            return;
        };
        for (name, span) in &free.names {
            let origins = match scope.names.get(name) {
                Some(Binding::Ambiguous { origins }) => origins.clone(),
                Some(Binding::Import { origin }) if self.reads_part(module, name) => {
                    let part_file = self.parts.get(name).map(|(f, _)| f.clone());
                    let mut o = vec![origin.clone()];
                    o.extend(part_file.map(|f| format!("part in {f}")));
                    o
                }
                _ => continue,
            };
            let issue = BindIssue::AmbiguousName {
                name: name.clone(),
                origins,
            };
            let diag = issue.diagnostic(module, *span);
            if !issues
                .iter()
                .any(|d| d.code == diag.code && d.file == diag.file && d.message == diag.message)
            {
                issues.push(diag);
            }
        }
    }
}

// ============================================================================
// Dependency order between `let` bindings and parts
// ============================================================================

/// A top-level `let` or `fn`: (module key, name).
pub(crate) type NodeKey = (String, String);

/// What a set of expressions needs before it can be evaluated.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Needs {
    /// Parts that must be lowered first.
    pub parts: BTreeSet<String>,
    /// `let` bindings that themselves wait for a part.
    pub lets: BTreeSet<NodeKey>,
}

impl Needs {
    fn absorb(&mut self, other: &Needs) -> bool {
        let before = (self.parts.len(), self.lets.len());
        self.parts.extend(other.parts.iter().cloned());
        self.lets.extend(other.lets.iter().cloned());
        before != (self.parts.len(), self.lets.len())
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DepGraph {
    is_let: BTreeSet<NodeKey>,
    needs: BTreeMap<NodeKey, Needs>,
    /// The `let` bindings each node reads, directly or through functions.
    reads: BTreeMap<NodeKey, BTreeSet<NodeKey>>,
}

impl DepGraph {
    pub fn build(scopes: &Scopes, inputs: &[ModuleInput<'_>]) -> Self {
        let mut graph = DepGraph::default();
        let mut edges: BTreeMap<NodeKey, BTreeSet<NodeKey>> = BTreeMap::new();
        for input in inputs {
            for item in input.items {
                let (name, free) = match item {
                    Item::Let(ld) => (&ld.name.name, FreeVars::of_expr(&ld.value)),
                    Item::Fn(fd) => {
                        let mut fv = FreeVars::default();
                        fv.fn_decl(fd);
                        (&fd.name.name, fv)
                    }
                    _ => continue,
                };
                let key = (input.key.clone(), name.clone());
                if matches!(item, Item::Let(_)) {
                    graph.is_let.insert(key.clone());
                }
                let mut direct = Needs::default();
                let mut out_edges = BTreeSet::new();
                for free_name in free.names.keys() {
                    scopes.resolve(&input.key, free_name, &mut direct.parts, &mut out_edges);
                }
                direct
                    .parts
                    .extend(scopes.qualified_parts_read(&input.key, &free));
                out_edges.remove(&key);
                graph.needs.insert(key.clone(), direct);
                edges.insert(key, out_edges);
            }
        }
        // Propagate to a fixed point; the graphs are small.
        loop {
            let mut changed = false;
            for (key, outs) in &edges {
                let mut acc = graph.needs.get(key).cloned().unwrap_or_default();
                for dep in outs {
                    if let Some(n) = graph.needs.get(dep) {
                        changed |= acc.absorb(n);
                    }
                }
                graph.needs.insert(key.clone(), acc);
            }
            // A `let` that waits for a part is itself something to wait for.
            for (key, outs) in &edges {
                let waiting: Vec<NodeKey> = outs
                    .iter()
                    .filter(|d| graph.is_deferred_let(d))
                    .cloned()
                    .collect();
                let entry = graph.needs.entry(key.clone()).or_default();
                for w in waiting {
                    changed |= entry.lets.insert(w);
                }
            }
            if !changed {
                break;
            }
        }
        // A function's value does not exist until it is called, so reading a
        // function means reading every `let` its body reads.
        let mut reads: BTreeMap<NodeKey, BTreeSet<NodeKey>> = edges
            .iter()
            .map(|(k, outs)| {
                let lets = outs.iter().filter(|d| graph.is_let.contains(*d));
                (k.clone(), lets.cloned().collect())
            })
            .collect();
        loop {
            let mut changed = false;
            for (key, outs) in &edges {
                for dep in outs.iter().filter(|d| !graph.is_let.contains(*d)) {
                    let through: Vec<NodeKey> = reads
                        .get(dep)
                        .into_iter()
                        .flatten()
                        .filter(|r| *r != key)
                        .cloned()
                        .collect();
                    let entry = reads.entry(key.clone()).or_default();
                    for r in through {
                        changed |= entry.insert(r);
                    }
                }
            }
            if !changed {
                break;
            }
        }
        graph.reads = reads;
        graph
    }

    /// The `let` bindings whose values `key` needs when it is evaluated.
    pub fn lets_read_by(&self, key: &NodeKey) -> impl Iterator<Item = &NodeKey> {
        self.reads.get(key).into_iter().flatten()
    }

    /// A `let` whose value reads a part, directly or through other bindings.
    pub fn is_deferred_let(&self, key: &NodeKey) -> bool {
        self.is_let.contains(key) && self.needs.get(key).is_some_and(|n| !n.parts.is_empty())
    }

    pub fn needs_of_let(&self, key: &NodeKey) -> Needs {
        let mut n = self.needs.get(key).cloned().unwrap_or_default();
        n.lets.remove(key);
        n
    }

    /// Whether the free names of some expressions in `module` read a `let` in
    /// `failed` (directly or through functions) or a part in `missing`: such
    /// expressions are not evaluated, since the failure is reported already.
    pub fn blocked(
        &self,
        scopes: &Scopes,
        module: &str,
        free: &FreeVars,
        failed: &BTreeSet<NodeKey>,
        missing: &BTreeSet<String>,
    ) -> bool {
        let mut parts = BTreeSet::new();
        let mut nodes = BTreeSet::new();
        for name in free.names.keys() {
            scopes.resolve(module, name, &mut parts, &mut nodes);
        }
        parts.extend(scopes.qualified_parts_read(module, free));
        parts.iter().any(|p| missing.contains(p))
            || nodes.iter().any(|n| {
                failed.contains(n)
                    || self.lets_read_by(n).any(|d| failed.contains(d))
                    || self
                        .needs
                        .get(n)
                        .is_some_and(|needs| needs.parts.iter().any(|p| missing.contains(p)))
            })
    }

    /// What the free names of some expressions in `module` wait for.
    pub fn needs_of(&self, scopes: &Scopes, module: &str, free: &FreeVars) -> Needs {
        let mut out = Needs::default();
        let mut nodes = BTreeSet::new();
        for name in free.names.keys() {
            scopes.resolve(module, name, &mut out.parts, &mut nodes);
        }
        out.parts.extend(scopes.qualified_parts_read(module, free));
        for node in nodes {
            if let Some(n) = self.needs.get(&node) {
                out.absorb(n);
            }
            if self.is_deferred_let(&node) {
                out.lets.insert(node);
            }
        }
        out
    }
}

impl Scopes {
    /// Resolves a free `name` read in `module` to the part or the `let`/`fn`
    /// declarations it can reach.
    fn resolve(
        &self,
        module: &str,
        name: &str,
        parts: &mut BTreeSet<String>,
        nodes: &mut BTreeSet<NodeKey>,
    ) {
        let Some(scope) = self.modules.get(module) else {
            return;
        };
        if self.reads_part(module, name) {
            parts.insert(name.to_owned());
        }
        match scope.names.get(name) {
            Some(Binding::Own {
                kind: DeclKind::Let | DeclKind::Fn,
                ..
            }) => {
                nodes.insert((module.to_owned(), name.to_owned()));
            }
            Some(Binding::Own {
                kind: DeclKind::Alias,
                target: Some(target),
                ..
            }) => {
                if let Some(t) = self.modules.get(target) {
                    for (n, kind) in t.exports() {
                        if matches!(kind, DeclKind::Let | DeclKind::Fn) {
                            nodes.insert((target.clone(), n.clone()));
                        }
                    }
                }
            }
            Some(Binding::Import { origin }) => {
                if let Some(Binding::Own {
                    kind: DeclKind::Let | DeclKind::Fn,
                    ..
                }) = self.modules.get(origin).and_then(|t| t.names.get(name))
                {
                    nodes.insert((origin.clone(), name.to_owned()));
                }
            }
            _ => {}
        }
    }
}

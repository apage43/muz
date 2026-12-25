//! Memoisation across compiles, and the long-lived [`CompileSession`].
//!
//! A [`CompileMemo`] is what one compile reads and fills: the [`QueryDb`] (per-declaration
//! semantic analysis) and the memo of pure per-declaration evaluation results. Two pure
//! results are memoised here:
//! - the lowering of each `patch` against the module values it reads
//!   (`compile_patch_instance`, after the evaluator has computed its tables);
//! - the lowering of each part block body (`score`, `drums`, `lyrics`, `with`) into one
//!   place, when every name the body reads is unbound in its module (so it can only mean a
//!   built-in) or bound to plain data (numbers, modifiers, lists and records of them), no
//!   string can reach a call or an access in it (a string naming a part reads that part's
//!   pattern), and the lowering reported nothing. Its key is the declaration's semantic
//!   hash, the place, the form spine and meters, and the values of the names it reads; a
//!   body that reads a function, a pattern, a part, a string or a routing id is lowered
//!   afresh. Every note takes the evaluator's next voicing-group id, so a body is replayed
//!   with its group ids moved to where the counter now stands; a body with `#{...}`
//!   interpolations or pattern literals, whose ids need not move that way, also keys on
//!   the counter.
//!
//! Everything else the evaluator does (bindings, pattern-valued parts, routing, checks) is
//! evaluated afresh on every compile, because the evaluator carries state across
//! declarations.
//!
//! The one-shot entry points (`compile_target`, `compile_source_str`) use a fresh memo, so
//! nothing outlives the call. A daemon, the desk or a watcher keeps a [`CompileSession`]
//! per project instead and calls it again after each edit; its results equal a cold
//! compile of the same sources.

use crate::binding::FreeVars;
use crate::compiler::{
    BodyLowering, CompiledWorkspace, compile_snapshot_with, compile_source_str_with,
    compile_target_with,
};
use crate::eval::{Evaluator, Value};
use muz_sema::{
    CompiledPatch, DimType, ModuleAnalysis, PatchExternData, PatchInstance, QueryDb,
    RecomputedDecl, RelocatableDiagnostics, compile_patch_instance, fingerprint_of,
    semantic_hash_of,
};
use muz_syntax::{
    Expr, ExprKind, HarmonyAtom, Item, NoteAnnotation, PartBody, PatchDecl, RecordEntry, ScoreItem,
};
use muz_types::{ByteSpan, Diagnostic, FormSpine, Meter, ScoreTick, SemanticHash};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Wall times for a successful compile. The loader reads
/// sources and resolves membership. Its syntax scans and the query
/// database's parses both count towards parsing. Repeated passes add up.
#[derive(Debug, Default, Clone, Copy)]
pub struct CompileCosts {
    pub source_bytes: u64,
    pub load: Duration,
    pub parse: Duration,
    pub analysis: Duration,
    /// Includes binding, part lowering and checks.
    pub evaluation: Duration,
    /// Subset of evaluation spent on module bindings and the spine.
    pub bindings: Duration,
    /// Subset of evaluation spent lowering parts including deferred bindings.
    pub parts: Duration,
    pub routing: Duration,
}

/// The memo one compile reads and fills.
#[derive(Debug, Default)]
pub(crate) struct CompileMemo {
    pub(crate) costs: CompileCosts,
    pub(crate) query_db: QueryDb,
    pub(crate) patches: PatchMemo,
    pub(crate) bodies: BodyMemo,
}

/// A patch lowering memoised against the values it read.
#[derive(Debug)]
struct MemoPatch {
    compiled: CompiledPatch,
    diagnostics: RelocatableDiagnostics,
}

impl MemoPatch {
    /// The memoised program and diagnostics for the declaration now at `span` with layout
    /// `layout`, or `None` when its instructions' source spans would not land exactly.
    fn replay(&self, span: ByteSpan, layout: u64) -> Option<(CompiledPatch, Vec<Diagnostic>)> {
        if !self.diagnostics.same_layout(layout) {
            return None;
        }
        let diagnostics = self.diagnostics.replay(span, layout)?;
        let mut compiled = self.compiled.clone();
        compiled.relocate_to(span.start);
        Some((compiled, diagnostics))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PatchKey {
    file: String,
    semantic_hash: SemanticHash,
    /// Hash of the asset names, module constants, extern and computed tables and
    /// call-site values the patch can read.
    reads: u64,
}

/// A `patch` whose lowering was computed rather than taken from the memo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecomputedPatch {
    pub file: String,
    pub name: String,
}

/// Memo of `compile_patch_instance` results. Entries used by the latest compile are
/// kept, and those of the compile before it, so the memo stays bounded by the project.
#[derive(Debug, Default)]
pub(crate) struct PatchMemo {
    current: HashMap<PatchKey, MemoPatch>,
    previous: HashMap<PatchKey, MemoPatch>,
    recomputed: Vec<RecomputedPatch>,
}

impl PatchMemo {
    fn start_compile(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }

    /// Same contract as [`compile_patch_instance`]: lowers `patch` of module `file`,
    /// pushing its diagnostics, and returns the program. A memoised result is returned
    /// when the patch and every value it can read are unchanged.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compile(
        &mut self,
        file: &str,
        patch: &PatchDecl,
        asset_names: &BTreeSet<String>,
        global_consts: &BTreeMap<String, (f64, DimType)>,
        extern_data: &PatchExternData,
        instance: &PatchInstance,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> CompiledPatch {
        let fp = fingerprint_of("patch", patch, patch.span.start);
        let key = PatchKey {
            file: file.to_owned(),
            semantic_hash: fp.semantic_hash,
            reads: patch_reads_hash(
                &fp.reads,
                asset_names,
                global_consts,
                extern_data,
                instance,
                patch.span,
            ),
        };
        if let Some((compiled, diags)) = self
            .current
            .get(&key)
            .and_then(|hit| hit.replay(patch.span, fp.layout))
        {
            diagnostics.extend(diags);
            return compiled;
        }
        if let Some(hit) = self.previous.remove(&key)
            && let Some((compiled, diags)) = hit.replay(patch.span, fp.layout)
        {
            diagnostics.extend(diags);
            self.current.insert(key, hit);
            return compiled;
        }
        self.recomputed.push(RecomputedPatch {
            file: file.to_owned(),
            name: patch.name.name.clone(),
        });
        let mut fresh = Vec::new();
        let compiled = compile_patch_instance(
            file,
            patch,
            asset_names,
            global_consts,
            extern_data,
            instance,
            &mut fresh,
        );
        if let Some(relocatable) = RelocatableDiagnostics::capture(&fresh, patch.span, fp.layout) {
            self.current.insert(
                key,
                MemoPatch {
                    compiled: compiled.clone(),
                    diagnostics: relocatable,
                },
            );
        }
        diagnostics.extend(fresh);
        compiled
    }
}

/// Hash of every value a patch reading `reads` can look up: asset-name membership, and
/// each constant and extern table named `r` or `r.<field>` (module aliases); then the
/// computed tables (keyed by their span relative to the declaration at `span`), whether
/// the tables are complete, and the call-site values.
fn patch_reads_hash(
    reads: &BTreeSet<String>,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    extern_data: &PatchExternData,
    instance: &PatchInstance,
    span: ByteSpan,
) -> u64 {
    fn named<'a, V>(
        map: &'a BTreeMap<String, V>,
        name: &str,
    ) -> impl Iterator<Item = (&'a String, &'a V)> {
        map.get_key_value(name)
            .into_iter()
            .chain(map.range(format!("{name}.")..format!("{name}/")))
    }
    let mut h = DefaultHasher::new();
    for name in reads {
        name.hash(&mut h);
        asset_names.contains(name).hash(&mut h);
        for (k, (v, d)) in named(global_consts, name) {
            (1u8, k, v.to_bits(), d).hash(&mut h);
        }
        for (k, v) in named(&extern_data.shape_tables, name) {
            (2u8, k, semantic_hash_of("shape", v)).hash(&mut h);
        }
        for (k, v) in named(&extern_data.wavetables, name) {
            (3u8, k, semantic_hash_of("wavetable", v)).hash(&mut h);
        }
        for (k, v) in named(&extern_data.sample_zones, name) {
            (4u8, k, semantic_hash_of("zones", v)).hash(&mut h);
        }
        for (k, v) in named(&extern_data.number_lists, name) {
            (5u8, k).hash(&mut h);
            for (x, d) in v {
                (x.to_bits(), d).hash(&mut h);
            }
        }
        0xFFu8.hash(&mut h);
    }
    extern_data.helpers.fingerprint().hash(&mut h);
    extern_data.complete.hash(&mut h);
    for ((start, end), table) in &extern_data.computed_tables {
        (start.wrapping_sub(span.start), end.wrapping_sub(span.start)).hash(&mut h);
        table
            .shape
            .as_ref()
            .map(|v| semantic_hash_of("shape", v))
            .hash(&mut h);
        table
            .frames
            .as_ref()
            .map(|v| semantic_hash_of("wavetable", v))
            .hash(&mut h);
        table
            .zones
            .as_ref()
            .map(|v| semantic_hash_of("zones", v))
            .hash(&mut h);
    }
    for (name, v) in &instance.values {
        (
            name,
            v.value.to_bits(),
            v.dim,
            &v.file,
            v.span.start,
            v.span.end,
        )
            .hash(&mut h);
    }
    h.finish()
}

/// A part block body whose lowering was computed rather than taken from the memo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecomputedBody {
    pub file: String,
    pub part: String,
    /// The place it was lowered into, as diagnostics name it (``section `verse` ``).
    pub place: String,
}

/// Where one part block body is lowered: everything `lower_part_body` reads besides the
/// evaluator.
pub(crate) struct BodySite<'a> {
    pub file: &'a str,
    pub part: &'a str,
    pub body: &'a PartBody,
    /// The lyrics text, already resolved.
    pub lyrics: Option<&'a str>,
    pub start: ScoreTick,
    pub end: ScoreTick,
    pub meter: Meter,
    pub scope: &'a str,
    pub place: &'a str,
    pub voicing: Option<crate::score_lower::DegreeVoicing>,
}

/// Hash of everything a body lowering reads (see [`BodyMemo::key`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BodyKey(u64);

#[derive(Debug)]
struct MemoBody {
    lowered: BodyLowering,
    written_out: ScoreTick,
    /// The voicing-group counter the lowering started from, and how many ids it took.
    group_start: u64,
    note_spans: Arc<[ByteSpan]>,
    groups: u64,
}

impl MemoBody {
    /// The lowering as it comes out when the voicing-group counter stands at `start`: the
    /// ids it took are moved by the same amount.
    fn replay(&self, start: u64, file: &str, note_spans: &[ByteSpan]) -> BodyLowering {
        let mut out = self.lowered.clone();
        if self.note_spans.as_ref() != note_spans {
            // A compound marking can join annotations on a chord with
            // those on one of its notes. Rebase both endpoints separately.
            let mut starts = HashMap::new();
            let mut ends = HashMap::new();
            for (old, new) in self.note_spans.iter().zip(note_spans) {
                starts.insert(old.start, new.start);
                ends.insert(old.end, new.end);
            }
            let rebase = |span: &mut ByteSpan| {
                if let (Some(&start), Some(&end)) = (starts.get(&span.start), ends.get(&span.end)) {
                    *span = ByteSpan { start, end };
                }
            };
            for (tone, source) in &mut out.perf.tone_sources {
                if source.file == file {
                    rebase(&mut source.span);
                    if let Some(span) = out
                        .perf
                        .tone_meta
                        .get_mut(tone)
                        .and_then(|m| m.articulation_span.as_mut())
                    {
                        rebase(span);
                    }
                }
            }
            for loc in out
                .perf
                .tone_calls
                .values_mut()
                .flatten()
                .chain(out.perf.tone_pitch_sources.values_mut())
            {
                if loc.file == file {
                    rebase(&mut loc.span);
                }
            }
            for loc in out.pattern.notes.iter_mut().flat_map(|note| {
                note.calls
                    .sites
                    .iter_mut()
                    .chain(&mut note.calls.pitch_source)
            }) {
                if *loc.file == *file {
                    rebase(&mut loc.span);
                }
            }
            for note in &mut out.pattern.notes {
                if let Some(source) = &mut note.source
                    && *source.file == *file
                {
                    rebase(&mut source.span);
                    if let Some(span) = &mut note.articulation_span {
                        rebase(span);
                    }
                }
            }
        }
        if start != self.group_start {
            let taken = self.group_start..self.group_start.wrapping_add(self.groups);
            for n in &mut out.pattern.notes {
                if taken.contains(&n.voicing_group) {
                    n.voicing_group = n
                        .voicing_group
                        .wrapping_sub(self.group_start)
                        .wrapping_add(start);
                }
            }
        }
        out
    }
}

/// What the memo knows about one part or override declaration of this pass.
#[derive(Debug)]
struct BodyDecl {
    hash: SemanticHash,
    body_end: u32,
    /// What the body reads, filled on first use.
    reads: Option<BodyReads>,
}

/// What one part block body reads, from its syntax.
#[derive(Debug)]
struct BodyReads {
    /// The free names of its expressions.
    names: Vec<String>,
    /// Voicing groups are taken only by its own notes: no interpolation and no score or
    /// drums literal in an expression, so a replay may move them uniformly.
    plain: bool,
    /// No string can reach a call or a field access (see [`InertWalk`]), so it cannot
    /// read a part's pattern through a string naming it.
    keyable: bool,
    note_spans: Arc<[ByteSpan]>,
}

impl BodyReads {
    fn of(body: &PartBody) -> Self {
        let mut free = FreeVars::default();
        free.part_body(body);
        let mut walk = InertWalk::new();
        if let Some((bars, _)) = &body.local_harmony {
            for bar in bars {
                for atom in &bar.atoms {
                    if let HarmonyAtom::Interpolation(e) = atom {
                        walk.expr(e, false);
                    }
                }
            }
        }
        if let Some(score) = &body.score {
            walk.score(score);
        }
        if let Some(drums) = &body.drums {
            walk.drums(drums);
        }
        for m in &body.modifiers {
            walk.expr(m, false);
        }
        let interpolates = body.score.iter().any(|score| {
            score.segments.iter().any(|seg| {
                seg.bars.iter().any(|bar| {
                    bar.items
                        .iter()
                        .any(|i| matches!(i, ScoreItem::Interpolation { .. }))
                })
            })
        });
        Self {
            names: free.names.into_keys().collect(),
            plain: !interpolates && !walk.pattern_literal,
            keyable: walk.inert,
            note_spans: walk.note_spans.into(),
        }
    }
}

/// Walks the expressions of a part body to decide whether [`strings_stay_inert`] holds.
///
/// The evaluator reads a lowered part's pattern through a string naming it, wherever a
/// pattern is expected (`transpose("lead", 12st)`, `notes(name)`, `name.notes`). Such a
/// read is not a name the memo key sees, so a body is memoised only when no string can
/// reach a call argument, a method receiver, a field or an index base: it has no string
/// literal, no call result flows into another call or access, and it has no block or
/// lambda. Strings read through names are refused separately (they are not plain values).
struct InertWalk {
    inert: bool,
    pattern_literal: bool,
    note_spans: Vec<ByteSpan>,
}

impl InertWalk {
    fn new() -> Self {
        Self {
            inert: true,
            pattern_literal: false,
            note_spans: Vec::new(),
        }
    }

    fn score(&mut self, score: &muz_syntax::ScoreBlock) {
        for seg in &score.segments {
            for bar in &seg.bars {
                for item in &bar.items {
                    match item {
                        ScoreItem::Note {
                            pitch, annotations, ..
                        } => {
                            self.note_spans.push(pitch.span);
                            self.annotations(annotations);
                        }
                        ScoreItem::Chord {
                            pitches,
                            annotations,
                            ..
                        } => {
                            for gp in pitches {
                                self.note_spans.push(gp.span);
                                self.annotations(&gp.annotations);
                            }
                            self.annotations(annotations);
                        }
                        ScoreItem::Rest { .. } => {}
                        ScoreItem::Interpolation { expr, .. } => {
                            self.note_spans.push(expr.span);
                            self.expr(expr, false);
                        }
                    }
                }
            }
        }
    }

    /// The step annotations of a `drums` block (`x@vel(v)`).
    fn drums(&mut self, drums: &muz_syntax::DrumsBlock) {
        for group in &drums.groups {
            for lane in &group.lanes {
                self.note_spans
                    .extend(lane.steps.iter().map(|(_, span)| *span));
                for (_, anns) in &lane.step_annotations {
                    self.annotations(anns);
                }
            }
        }
    }

    fn annotations(&mut self, annotations: &[NoteAnnotation]) {
        for ann in annotations {
            match ann {
                NoteAnnotation::Dynamic { .. } | NoteAnnotation::Hairpin { .. } => {}
                NoteAnnotation::Velocity { expr, .. } | NoteAnnotation::Glide { expr, .. } => {
                    self.expr(expr, false)
                }
                NoteAnnotation::Articulation { args, span, .. } => {
                    self.note_spans.push(*span);
                    for a in args {
                        self.expr(&a.value, false);
                    }
                }
            }
        }
    }

    /// `flows`: the value of `e` is passed on to a call, a method, a field or an index.
    fn expr(&mut self, e: &Expr, flows: bool) {
        // A nested pitch argument can become a note source, including a
        // list element or a computed pitch inside an interpolation.
        self.note_spans.push(e.span);
        match &e.kind {
            ExprKind::Number { .. }
            | ExprKind::Bool(_)
            | ExprKind::PitchLit { .. }
            | ExprKind::Ident(_) => {}
            ExprKind::StringLit(_) | ExprKind::Lambda { .. } | ExprKind::Block { .. } => {
                self.inert = false
            }
            ExprKind::Drums(drums) => {
                self.pattern_literal = true;
                self.drums(drums);
            }
            ExprKind::Score(score) => {
                self.pattern_literal = true;
                self.score(score);
            }
            ExprKind::Field { base, .. } => self.expr(base, true),
            ExprKind::Index { base, index } => {
                self.expr(base, true);
                self.expr(index, true);
            }
            ExprKind::Unary { expr, .. } | ExprKind::Spread(expr) => self.expr(expr, flows),
            ExprKind::PrefixCmp { rhs, .. } => self.expr(rhs, flows),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs, flows);
                self.expr(rhs, flows);
            }
            ExprKind::Call { callee, args } => {
                if flows {
                    self.inert = false;
                }
                match &callee.kind {
                    ExprKind::Ident(_) => {}
                    ExprKind::Field { base, .. } => self.expr(base, true),
                    _ => self.inert = false,
                }
                for a in args {
                    self.expr(&a.value, true);
                }
            }
            ExprKind::List(items) => {
                for i in items {
                    self.expr(i, flows);
                }
            }
            ExprKind::Record(entries) => {
                for entry in entries {
                    match entry {
                        RecordEntry::Field { value, .. } => self.expr(value, flows),
                        RecordEntry::Spread { expr, .. } => self.expr(expr, flows),
                    }
                }
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond, false);
                self.expr(then_branch, flows);
                if let Some(e) = else_branch {
                    self.expr(e, flows);
                }
            }
        }
    }
}

/// Memo of part block body lowerings (see the module docs). Off unless a
/// [`CompileSession`] turns it on: a one-shot compile would only pay for the copies.
#[derive(Debug, Default)]
pub(crate) struct BodyMemo {
    enabled: bool,
    current: HashMap<BodyKey, MemoBody>,
    previous: HashMap<BodyKey, MemoBody>,
    /// This pass's part and override declarations by file and body start.
    decls: HashMap<String, HashMap<u32, BodyDecl>>,
    env: u64,
    recomputed: Vec<RecomputedBody>,
}

impl BodyMemo {
    fn start_compile(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }

    /// Records the part and override declarations of the modules one pass compiles.
    pub(crate) fn start_pass(&mut self, analyses: &[(PathBuf, &ModuleAnalysis)]) {
        self.decls.clear();
        self.env = 0;
        if !self.enabled {
            return;
        }
        for (path, analysis) in analyses {
            let file = path.to_string_lossy();
            for (item, decl) in analysis.ast.items.iter().zip(&analysis.decls) {
                let body = match item {
                    Item::Part(p) => &p.body,
                    Item::Override(o) => &o.body,
                    _ => continue,
                };
                self.decls.entry(file.to_string()).or_default().insert(
                    body.span.start,
                    BodyDecl {
                        hash: decl.semantic_hash,
                        body_end: body.span.end,
                        reads: None,
                    },
                );
            }
        }
    }

    /// Fixes the global state part lowering reads for the rest of the pass: the form spine
    /// (given and the evaluator's), the meters, and the root directory.
    pub(crate) fn set_env(&mut self, spine: &FormSpine, eval: &Evaluator) {
        if !self.enabled {
            return;
        }
        // The root as bytes: a path that is not UTF-8 does not serialize.
        let env = (
            spine,
            &eval.spine,
            eval.default_meter,
            &eval.declared_bar_ticks,
            eval.root_dir.as_os_str().as_encoded_bytes(),
        );
        self.env = semantic_hash_of("part_body_env", &env).0;
    }

    /// The memo key of `site`, or `None` when its lowering must be computed: the memo is
    /// off, the declaration is unknown, or the body reads a name whose value cannot be put
    /// in the key (a function, pattern, device or other non-plain value, or a routing id).
    ///
    /// The key hashes the declaration's semantic hash, the place (`file`, part, scope,
    /// place, start, end, meter, `written_in`), the resolved lyrics, this pass's spine and
    /// meters, the value of every name the body reads, and, for a body with an
    /// interpolation, the evaluator's next voicing-group id (a plain body's group ids are
    /// moved on replay instead).
    fn key(
        &mut self,
        site: &BodySite<'_>,
        eval: &Evaluator,
        written_in: ScoreTick,
    ) -> Option<(BodyKey, Arc<[ByteSpan]>)> {
        if !self.enabled {
            return None;
        }
        let decl = self
            .decls
            .get_mut(site.file)?
            .get_mut(&site.body.span.start)
            .filter(|d| d.body_end == site.body.span.end)?;
        let reads = decl.reads.get_or_insert_with(|| BodyReads::of(site.body));
        if !reads.keyable {
            return None;
        }
        let plain = &reads.plain;
        let mut h = DefaultHasher::new();
        for name in reads.names.iter() {
            if eval.is_routing_symbol(name) {
                return None;
            }
            name.hash(&mut h);
            match eval.get_binding(site.file, name) {
                None => 0u8.hash(&mut h),
                Some(v) => {
                    1u8.hash(&mut h);
                    let mut budget = PLAIN_VALUE_BUDGET;
                    if !hash_plain_value(v, &mut h, &mut budget) {
                        return None;
                    }
                }
            }
        }
        (
            site.file,
            decl.hash,
            site.part,
            site.scope,
            site.place,
            site.lyrics,
            site.start,
            site.end,
            site.meter,
            written_in,
        )
            .hash(&mut h);
        (if *plain { 0 } else { eval.next_group_id }).hash(&mut h);
        match site.voicing {
            None => 0u8.hash(&mut h),
            Some(crate::score_lower::DegreeVoicing::Window { low, high }) => {
                (1u8, low.to_bits(), high.to_bits()).hash(&mut h);
            }
            Some(crate::score_lower::DegreeVoicing::Closest { center, low, high }) => {
                (
                    2u8,
                    center.to_bits(),
                    low.map(f64::to_bits),
                    high.map(f64::to_bits),
                )
                    .hash(&mut h);
            }
        }
        self.env.hash(&mut h);
        Some((BodyKey(h.finish()), reads.note_spans.clone()))
    }

    /// Lowers the body at `site` with `compute` (which is `lower_part_body`), or returns
    /// the memoised lowering and replays its effect on `written_end` and on the evaluator's
    /// voicing-group counter. A lowering is memoised only when it reported nothing.
    pub(crate) fn lower(
        &mut self,
        site: BodySite<'_>,
        eval: &mut Evaluator,
        diagnostics: &mut Vec<Diagnostic>,
        written_end: &mut ScoreTick,
        compute: impl FnOnce(&mut Evaluator, &mut Vec<Diagnostic>, &mut ScoreTick) -> BodyLowering,
    ) -> BodyLowering {
        let key = self.key(&site, eval, *written_end);
        if let Some((key, note_spans)) = &key {
            let hit = match self.previous.remove(key) {
                Some(m) => Some(self.current.entry(*key).or_insert(m)),
                None => self.current.get_mut(key),
            };
            if let Some(hit) = hit {
                let lowered = hit.replay(eval.next_group_id, site.file, note_spans);
                *written_end = hit.written_out;
                eval.next_group_id = eval.next_group_id.wrapping_add(hit.groups);
                return lowered;
            }
        }
        if self.enabled {
            self.recomputed.push(RecomputedBody {
                file: site.file.to_owned(),
                part: site.part.to_owned(),
                place: site.place.to_owned(),
            });
        }
        let (diags_before, warnings_before) = (diagnostics.len(), eval.warnings.len());
        let group_before = eval.next_group_id;
        let lowered = compute(eval, diagnostics, written_end);
        // Nothing reported: no new entry, and no earlier one this lowering could have
        // repeated (`push_unique` drops a repeat, and a replay would not report it).
        let silent = diagnostics.len() == diags_before
            && eval.warnings.len() == warnings_before
            && !could_repeat(diagnostics, site.file, site.body.span)
            && !could_repeat(&eval.warnings, site.file, site.body.span);
        if let Some((key, note_spans)) = key
            && silent
        {
            self.current.insert(
                key,
                MemoBody {
                    lowered: lowered.clone(),
                    written_out: *written_end,
                    group_start: group_before,
                    note_spans,
                    groups: eval.next_group_id.wrapping_sub(group_before),
                },
            );
        }
        lowered
    }
}

/// How many values one name's plain value may hold before it is not worth keying on.
const PLAIN_VALUE_BUDGET: usize = 256;

/// Hashes `v` when it is plain data whose every effect on evaluation is its content:
/// null, booleans, numbers with their dimension, ranges, sends, modifiers, and lists and
/// records of these. Returns false for anything else (functions, patterns, devices,
/// curves, modules, patches) or past `budget` values. A string is not plain: where a
/// pattern is expected the evaluator reads the part it names.
fn hash_plain_value(v: &Value, h: &mut DefaultHasher, budget: &mut usize) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => (1u8, b).hash(h),
        Value::Num { value, dim, source } => {
            (2u8, value.to_bits(), format!("{dim:?}"), source).hash(h)
        }
        Value::Range { start, end, dim } => {
            (4u8, start.to_bits(), end.to_bits(), format!("{dim:?}")).hash(h)
        }
        Value::SendAt { target, gain_db } => (5u8, target, gain_db.to_bits()).hash(h),
        Value::Modifier(m) => (6u8, format!("{m:?}")).hash(h),
        Value::List(xs) => {
            (7u8, xs.len()).hash(h);
            return xs.iter().all(|x| hash_plain_value(x, h, budget));
        }
        Value::Record(r) => {
            (8u8, r.len()).hash(h);
            return r.iter().all(|(k, x)| {
                k.hash(h);
                hash_plain_value(x, h, budget)
            });
        }
        _ => return false,
    }
    true
}

/// Whether `list` holds a diagnostic a lowering of the body at `span` of `file` could
/// report again: one inside that body, or one without a span.
fn could_repeat(list: &[Diagnostic], file: &str, span: ByteSpan) -> bool {
    list.iter().any(|d| {
        d.span == ByteSpan::default()
            || (d.file == file && d.span.start >= span.start && d.span.end <= span.end)
    })
}

/// What one [`CompileSession`] compile recomputed. Anything not listed was taken from the
/// memo. Evaluation outside the memoised results (see the module docs) always runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecompileReport {
    /// Files whose text changed since the previous compile (all files on the first).
    pub reparsed_files: Vec<String>,
    /// Declarations whose semantic analysis was recomputed.
    pub analysis_recomputed: Vec<RecomputedDecl>,
    /// `patch` declarations lowered afresh.
    pub patches_recomputed: Vec<RecomputedPatch>,
    /// Part block bodies lowered afresh, one entry per place (a body that reads a module
    /// binding is lowered afresh on every compile).
    pub part_bodies_recomputed: Vec<RecomputedBody>,
    /// Files the previous compile loaded and this one did not; their memo is gone.
    pub dropped_files: Vec<String>,
}

impl RecompileReport {
    /// True when nothing was recomputed.
    pub fn is_empty(&self) -> bool {
        self.reparsed_files.is_empty()
            && self.analysis_recomputed.is_empty()
            && self.patches_recomputed.is_empty()
            && self.part_bodies_recomputed.is_empty()
    }
}

/// A long-lived compiler for one project: holds the [`CompileMemo`] and recompiles the
/// project's source set after edits, reusing every memoised result that still applies.
///
/// The result of each call equals a cold compile of the same sources.
#[derive(Debug)]
pub struct CompileSession {
    memo: CompileMemo,
    report: RecompileReport,
}

impl Default for CompileSession {
    fn default() -> Self {
        let mut memo = CompileMemo::default();
        memo.bodies.enabled = true;
        Self {
            memo,
            report: RecompileReport::default(),
        }
    }
}

impl CompileSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads `path` (a `.mz` file or a piece directory) and its imports from disk, as
    /// [`crate::compile_target`] does, and compiles them.
    pub fn compile_target(&mut self, path: &Path) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.run(|memo| compile_target_with(path, memo))
    }

    /// Compiles one in-memory source, as [`crate::compile_source_str`] does.
    pub fn compile_source_str(
        &mut self,
        file: &str,
        src: &str,
    ) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.run(|memo| compile_source_str_with(file, src, memo))
    }

    /// Compile an overlay against the original source membership, import
    /// resolutions and route assumptions. Reload on disk to discover new files.
    pub fn compile_snapshot(
        &mut self,
        source: &crate::SourceSnapshot,
    ) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.run(|memo| compile_snapshot_with(source, memo))
    }

    /// Evaluate editor buffers with the captured membership and share unchanged products.
    pub fn compile_preview(
        &mut self,
        source: &crate::SourceSnapshot,
        base: &CompiledWorkspace,
    ) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        let mut candidate = self.compile_snapshot(source)?;
        candidate.share_unchanged(base);
        Ok(candidate)
    }

    /// What the last compile recomputed.
    pub fn last_report(&self) -> &RecompileReport {
        &self.report
    }

    /// Stage costs from the last compile. Excludes thread startup and memo cleanup.
    pub fn last_costs(&self) -> CompileCosts {
        self.memo.costs
    }

    pub fn query_db(&self) -> &QueryDb {
        &self.memo.query_db
    }

    pub(crate) fn run(
        &mut self,
        compile: impl FnOnce(&mut CompileMemo) -> Result<CompiledWorkspace, Vec<Diagnostic>>,
    ) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.memo.costs = CompileCosts::default();
        self.memo.query_db.take_log();
        self.memo.patches.recomputed.clear();
        self.memo.bodies.recomputed.clear();
        self.memo.query_db.start_generation();
        self.memo.patches.start_compile();
        self.memo.bodies.start_compile();
        let result = compile(&mut self.memo);
        let dropped_files = self.memo.query_db.drop_stale_files();
        let log = self.memo.query_db.take_log();
        self.report = RecompileReport {
            reparsed_files: log.reparsed,
            analysis_recomputed: log.recomputed,
            patches_recomputed: std::mem::take(&mut self.memo.patches.recomputed),
            part_bodies_recomputed: std::mem::take(&mut self.memo.bodies.recomputed),
            dropped_files,
        };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_memo_entries_age_out_after_two_compiles_unused() {
        let src = "patch p() : Instrument {\n  node o = osc.saw(note.freq)\n  out stereo(o)\n}\n";
        let pd = match &muz_syntax::parse("a.mz", src).file.items[0] {
            muz_syntax::Item::Patch(pd) => pd.clone(),
            _ => unreachable!(),
        };
        let mut memo = PatchMemo::default();
        let compile = |memo: &mut PatchMemo| {
            memo.compile(
                "a.mz",
                &pd,
                &BTreeSet::new(),
                &BTreeMap::new(),
                &PatchExternData::default(),
                &PatchInstance::default(),
                &mut Vec::new(),
            )
        };
        memo.start_compile();
        compile(&mut memo);
        assert_eq!(memo.recomputed.len(), 1);
        memo.start_compile();
        compile(&mut memo);
        assert_eq!(memo.recomputed.len(), 1, "second compile hits");
        memo.start_compile();
        memo.start_compile();
        assert!(memo.current.is_empty() && memo.previous.is_empty());
    }
}

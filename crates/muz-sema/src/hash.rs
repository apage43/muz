//! Span-stripped `SemanticHash` and stable structural `DefId` calculation.
//!
//! Byte spans are intentionally excluded from every hash computation so editing
//! comments, blank lines, or indentation above a declaration never changes its
//! `DefId` or `SemanticHash`.

use muz_syntax::*;
use muz_types::{DefId, SemanticHash};
use sha2::{Digest, Sha256};

struct SemanticHasher {
    h: Sha256,
}

impl SemanticHasher {
    fn new(tag: &str) -> Self {
        let mut h = Sha256::new();
        h.update(tag.as_bytes());
        h.update([0]);
        Self { h }
    }

    fn str(&mut self, s: &str) {
        self.h.update((s.len() as u32).to_le_bytes());
        self.h.update(s.as_bytes());
    }

    fn u8(&mut self, v: u8) {
        self.h.update([v]);
    }

    fn u32(&mut self, v: u32) {
        self.h.update(v.to_le_bytes());
    }

    fn i64(&mut self, v: i64) {
        self.h.update(v.to_le_bytes());
    }

    fn f64(&mut self, v: f64) {
        self.h.update(v.to_bits().to_le_bytes());
    }

    fn finish_u64(self) -> u64 {
        let digest = self.h.finalize();
        u64::from_le_bytes(digest[..8].try_into().unwrap())
    }
}

/// Computes a stable structural `DefId` for a top-level declaration from its
/// file path, declaration kind, logical name, and occurrence index (no byte spans).
pub fn structural_def_id(file: &str, kind: &str, name: &str, occurrence: u32) -> DefId {
    let mut h = SemanticHasher::new("def_id");
    h.str(file);
    h.str(kind);
    h.str(name);
    h.u32(occurrence);
    DefId(h.finish_u64())
}

pub fn module_def_id(file: &str) -> DefId {
    let mut h = SemanticHasher::new("module_id");
    h.str(file);
    DefId(h.finish_u64())
}

/// Returns a deterministic `(kind_tag, logical_name)` pair for a top-level item.
pub fn item_identity(item: &Item) -> (&'static str, String) {
    match item {
        Item::Piece(d) => ("piece", d.name.name.clone()),
        Item::Use(d) => ("use", d.path.clone()),
        Item::Asset(d) => ("asset", d.name.name.clone()),
        Item::Let(d) => ("let", d.name.name.clone()),
        Item::Fn(d) => ("fn", d.name.name.clone()),
        Item::Pickup(_) => ("pickup", "pickup".to_owned()),
        Item::Tail(_) => ("tail", "tail".to_owned()),
        Item::Meter(_) => ("meter", "meter".to_owned()),
        Item::Tempo(_) => ("tempo", "tempo".to_owned()),
        Item::Key(_) => ("key", "key".to_owned()),
        Item::Form(_) => ("form", "form".to_owned()),
        Item::Harmony(d) => ("harmony", d.section.display_key()),
        Item::Patch(d) => ("patch", d.name.name.clone()),
        Item::Part(d) => {
            let key = match &d.section {
                Some(sec) => format!("{}@{}", d.name.name, sec.display_key()),
                None => d.name.name.clone(),
            };
            ("part", key)
        }
        Item::Override(d) => {
            let bars = d
                .bars
                .as_ref()
                .map(|b| format!("[{}..{}]", b.start_bar, b.end_bar))
                .unwrap_or_default();
            (
                "override",
                format!("{}/{}{}", d.section.display_key(), d.part.name, bars),
            )
        }
        Item::Track(d) => ("track", d.name.name.clone()),
        Item::Bus(d) => ("bus", d.name.name.clone()),
        Item::Automate(d) => {
            let p: Vec<&str> = d.target_path.iter().map(|i| i.name.as_str()).collect();
            let sec = d
                .section
                .as_ref()
                .map(SectionRef::display_key)
                .unwrap_or_else(|| "global".to_owned());
            ("automate", format!("{}@{sec}", p.join(".")))
        }
        Item::Mute(d) => {
            let ts: Vec<String> = d
                .targets
                .iter()
                .map(|p| {
                    p.iter()
                        .map(|i| i.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".")
                })
                .collect();
            ("mute", ts.join(","))
        }
        Item::Check(d) => match &d.kind {
            CheckKind::Rules { target, .. } => ("check", target.name.clone()),
            CheckKind::Assert { .. } => ("check_assert", "assert".to_owned()),
        },
    }
}

/// Computes a strictly span-stripped `SemanticHash` for a single AST `Item`.
pub fn hash_item(item: &Item) -> SemanticHash {
    let mut h = SemanticHasher::new("item");
    hash_item_into(item, &mut h);
    SemanticHash(h.finish_u64())
}

/// Combines per-item `SemanticHash`es into a module-level `SemanticHash`.
pub fn combine_hashes(hashes: &[SemanticHash]) -> SemanticHash {
    let mut h = SemanticHasher::new("module_hash");
    h.u32(hashes.len() as u32);
    for sh in hashes {
        h.i64(sh.0 as i64);
    }
    SemanticHash(h.finish_u64())
}

fn hash_item_into(item: &Item, h: &mut SemanticHasher) {
    match item {
        Item::Piece(d) => {
            h.u8(1);
            h.str(&d.name.name);
        }
        Item::Use(d) => {
            h.u8(2);
            h.str(&d.path);
            if let Some(a) = &d.alias {
                h.u8(1);
                h.str(&a.name);
            } else {
                h.u8(0);
            }
        }
        Item::Asset(d) => {
            h.u8(3);
            h.u8(d.is_pub as u8);
            h.str(&d.name.name);
            h.str(&d.path);
        }
        Item::Let(d) => {
            h.u8(4);
            h.u8(d.is_pub as u8);
            h.str(&d.name.name);
            hash_opt_type(&d.ty, h);
            hash_expr(&d.value, h);
        }
        Item::Fn(d) => {
            h.u8(5);
            h.u8(d.is_pub as u8);
            h.str(&d.name.name);
            hash_params(&d.params, h);
            hash_opt_type(&d.return_ty, h);
            h.u32(d.body.len() as u32);
            for s in &d.body {
                hash_stmt(s, h);
            }
            if let Some(t) = &d.tail {
                h.u8(1);
                hash_expr(t, h);
            } else {
                h.u8(0);
            }
        }
        Item::Pickup(d) => {
            h.u8(18);
            hash_expr(&d.duration, h);
        }
        Item::Tail(d) => {
            h.u8(20);
            hash_expr(&d.duration, h);
        }
        Item::Meter(d) => {
            h.u8(6);
            h.u8(d.default.beats);
            h.u8(d.default.unit);
            h.u32(d.overrides.len() as u32);
            for ov in &d.overrides {
                hash_section_ref(&ov.section, h);
                if let Some(b) = ov.at_bar {
                    h.u8(1);
                    h.u32(b);
                } else {
                    h.u8(0);
                }
                if let Some(e) = &ov.at_offset {
                    h.u8(1);
                    hash_expr(e, h);
                } else {
                    h.u8(0);
                }
                h.u8(ov.meter.beats);
                h.u8(ov.meter.unit);
            }
        }
        Item::Tempo(d) => {
            h.u8(7);
            hash_tempo_spec(&d.default, h);
            h.u32(d.overrides.len() as u32);
            for ov in &d.overrides {
                hash_section_ref(&ov.section, h);
                hash_tempo_spec(&ov.tempo, h);
            }
        }
        Item::Key(d) => {
            h.u8(8);
            h.u8(d.root.semitone());
            h.u8(d.mode as u8);
            h.u32(d.overrides.len() as u32);
            for ov in &d.overrides {
                hash_section_ref(&ov.section, h);
                h.u8(ov.root.semitone());
                h.u8(ov.mode as u8);
            }
        }
        Item::Form(d) => {
            h.u8(9);
            h.u32(d.entries.len() as u32);
            for e in &d.entries {
                h.str(&e.section.name);
                h.u32(e.bars);
            }
        }
        Item::Harmony(d) => {
            h.u8(10);
            hash_section_ref(&d.section, h);
            hash_harmony_bars(&d.bars, d.repeat, h);
        }
        Item::Patch(d) => {
            h.u8(11);
            h.u8(d.is_pub as u8);
            h.str(&d.name.name);
            hash_params(&d.params, h);
            h.u8(d.kind as u8);
            h.u32(d.stmts.len() as u32);
            for s in &d.stmts {
                hash_stmt(s, h);
            }
            if let Some(e) = &d.out_expr {
                h.u8(1);
                hash_expr(e, h);
            } else {
                h.u8(0);
            }
        }
        Item::Part(d) => {
            h.u8(12);
            h.u8(d.is_pub as u8);
            h.str(&d.name.name);
            if let Some(s) = &d.section {
                h.u8(1);
                hash_section_ref(s, h);
            } else {
                h.u8(0);
            }
            hash_part_kind(&d.kind, h);
            hash_part_body(&d.body, h);
            if let Some(pe) = &d.pattern_expr {
                h.u8(1);
                hash_expr(pe, h);
            } else {
                h.u8(0);
            }
        }
        Item::Override(d) => {
            h.u8(13);
            hash_section_ref(&d.section, h);
            h.str(&d.part.name);
            if let Some(b) = &d.bars {
                h.u8(1);
                h.u32(b.start_bar);
                h.u32(b.end_bar);
            } else {
                h.u8(0);
            }
            h.u8(d.incoming as u8);
            hash_part_body(&d.body, h);
        }
        Item::Track(d) => {
            h.u8(14);
            h.u8(d.is_pub as u8);
            h.str(&d.name.name);
            if let Some(p) = &d.part {
                h.u8(1);
                h.str(&p.name);
            } else {
                h.u8(0);
            }
            hash_expr(&d.device, h);
            h.u32(d.inserts.len() as u32);
            for ins in &d.inserts {
                hash_expr(ins, h);
            }
            h.str(&d.output_bus.name);
            if let Some(g) = &d.gain_db {
                h.u8(1);
                hash_expr(g, h);
            } else {
                h.u8(0);
            }
            if let Some(p) = &d.pan {
                h.u8(1);
                hash_expr(p, h);
            } else {
                h.u8(0);
            }
            if let Some(s) = &d.sends {
                h.u8(1);
                hash_expr(s, h);
            } else {
                h.u8(0);
            }
        }
        Item::Bus(d) => {
            h.u8(15);
            h.u8(d.is_pub as u8);
            h.str(&d.name.name);
            h.u32(d.inserts.len() as u32);
            for ins in &d.inserts {
                hash_expr(ins, h);
            }
            if let Some(ob) = &d.output_bus {
                h.u8(1);
                h.str(&ob.name);
            } else {
                h.u8(0);
            }
            if let Some(g) = &d.gain_db {
                h.u8(1);
                hash_expr(g, h);
            } else {
                h.u8(0);
            }
            if let Some(p) = &d.pan {
                h.u8(1);
                hash_expr(p, h);
            } else {
                h.u8(0);
            }
            if let Some(s) = &d.sends {
                h.u8(1);
                hash_expr(s, h);
            } else {
                h.u8(0);
            }
        }
        Item::Automate(d) => {
            h.u8(16);
            h.u32(d.target_path.len() as u32);
            for p in &d.target_path {
                h.str(&p.name);
            }
            if let Some(sec) = &d.section {
                h.u8(1);
                hash_section_ref(sec, h);
            } else {
                h.u8(0);
            }
            if let Some(b) = &d.bars {
                h.u8(1);
                h.u32(b.start_bar);
                h.u32(b.end_bar);
            } else {
                h.u8(0);
            }
            match &d.body {
                AutomateBody::Ramp { from, to, shape } => {
                    h.u8(1);
                    hash_expr(from, h);
                    hash_expr(to, h);
                    h.u8(*shape as u8);
                }
                AutomateBody::Curve(c) => {
                    h.u8(2);
                    hash_expr(c, h);
                }
            }
        }
        Item::Mute(d) => {
            h.u8(18);
            h.u32(d.targets.len() as u32);
            for path in &d.targets {
                h.u32(path.len() as u32);
                for seg in path {
                    h.str(&seg.name);
                }
            }
            hash_expr(&d.window, h);
        }
        Item::Check(d) => {
            h.u8(17);
            match &d.kind {
                CheckKind::Rules { target, rules } => {
                    h.u8(1);
                    h.str(&target.name);
                    h.u32(rules.len() as u32);
                    for r in rules {
                        h.str(&r.name.name);
                        h.u32(r.args.len() as u32);
                        for a in &r.args {
                            if let Some(n) = &a.name {
                                h.u8(1);
                                h.str(&n.name);
                            } else {
                                h.u8(0);
                            }
                            hash_expr(&a.value, h);
                        }
                    }
                }
                CheckKind::Assert { expr, message } => {
                    h.u8(2);
                    hash_expr(expr, h);
                    if let Some(m) = message {
                        h.u8(1);
                        h.str(m);
                    } else {
                        h.u8(0);
                    }
                }
            }
        }
    }
}

fn hash_opt_type(ty: &Option<TypeRef>, h: &mut SemanticHasher) {
    if let Some(t) = ty {
        h.u8(1);
        h.str(&t.name);
    } else {
        h.u8(0);
    }
}

fn hash_params(params: &[ParamDecl], h: &mut SemanticHasher) {
    h.u32(params.len() as u32);
    for p in params {
        h.str(&p.name.name);
        hash_opt_type(&p.ty, h);
        if let Some(def) = &p.default {
            h.u8(1);
            hash_expr(def, h);
        } else {
            h.u8(0);
        }
    }
}

fn hash_section_ref(s: &SectionRef, h: &mut SemanticHasher) {
    h.str(&s.name);
    if let Some(k) = s.occurrence {
        h.u8(1);
        h.u32(k);
    } else {
        h.u8(0);
    }
}

fn hash_tempo_spec(t: &TempoSpec, h: &mut SemanticHasher) {
    match t {
        TempoSpec::Constant(bpm) => {
            h.u8(1);
            h.f64(*bpm);
        }
        TempoSpec::Ramp { start_bpm, end_bpm } => {
            h.u8(2);
            h.f64(*start_bpm);
            h.f64(*end_bpm);
        }
        TempoSpec::Curve(e) => {
            h.u8(3);
            hash_expr(e, h);
        }
    }
}

fn hash_harmony_bars(bars: &[HarmonyBar], repeat: u32, h: &mut SemanticHasher) {
    h.u32(repeat);
    h.u32(bars.len() as u32);
    for b in bars {
        h.u32(b.atoms.len() as u32);
        for a in &b.atoms {
            match a {
                HarmonyAtom::Chord(spec, _) => {
                    h.u8(1);
                    h.str(&spec.symbol);
                    h.u8(spec.root.semitone());
                    h.u8(spec.bass.semitone());
                    h.u32(spec.intervals_semitones.len() as u32);
                    for &iv in &spec.intervals_semitones {
                        h.u8(iv);
                    }
                }
                HarmonyAtom::Interpolation(e) => {
                    h.u8(2);
                    hash_expr(e, h);
                }
                HarmonyAtom::RepeatPrev(_) => h.u8(3),
                HarmonyAtom::NoChord(_) => h.u8(4),
            }
        }
    }
}

fn hash_part_kind(k: &PartKind, h: &mut SemanticHasher) {
    match k {
        PartKind::Poly => h.u8(1),
        PartKind::Mono => h.u8(2),
        PartKind::MonoLegato => h.u8(3),
        PartKind::PolyLegato => h.u8(4),
        PartKind::Drums => h.u8(5),
        PartKind::Vocal { voice, mode } => {
            h.u8(6);
            h.str(voice);
            h.u8(*mode as u8);
        }
    }
}

fn hash_part_body(body: &PartBody, h: &mut SemanticHasher) {
    if let Some(m) = body.local_meter {
        h.u8(1);
        h.u8(m.beats);
        h.u8(m.unit);
    } else {
        h.u8(0);
    }
    if let Some((bars, rep)) = &body.local_harmony {
        h.u8(1);
        hash_harmony_bars(bars, *rep, h);
    } else {
        h.u8(0);
    }
    if let Some(sc) = &body.score {
        h.u8(1);
        h.u32(sc.segments.len() as u32);
        for seg in &sc.segments {
            h.u32(seg.repeat);
            h.u32(seg.bars.len() as u32);
            for bar in &seg.bars {
                h.u32(bar.items.len() as u32);
                for it in &bar.items {
                    hash_score_item(it, h);
                }
                hash_bar_ending(bar, h);
            }
        }
    } else {
        h.u8(0);
    }
    if let Some(dr) = &body.drums {
        h.u8(1);
        h.u32(dr.groups.len() as u32);
        for g in &dr.groups {
            h.u32(g.repeat);
            h.u32(g.lanes.len() as u32);
            for lane in &g.lanes {
                h.str(&lane.name.name);
                h.u32(lane.steps.len() as u32);
                for (st, _) in &lane.steps {
                    h.u8(*st as u8);
                }
                hash_lane_extras(lane, h);
            }
        }
    } else {
        h.u8(0);
    }
    if let Some((lyr, _)) = &body.lyrics {
        h.u8(1);
        h.str(lyr);
    } else if let Some(expr) = &body.lyrics_expr {
        h.u8(2);
        hash_expr(expr, h);
    } else {
        h.u8(0);
    }
    h.u32(body.modifiers.len() as u32);
    for m in &body.modifiers {
        hash_expr(m, h);
    }
}

/// A repeat ending written on a bar (`|1`, `|2`); nothing when there is none.
fn hash_bar_ending(bar: &muz_syntax::ScoreBar, h: &mut SemanticHasher) {
    if let Some(ending) = &bar.ending {
        h.u8(0xe1);
        h.u32(ending.passes.len() as u32);
        for p in &ending.passes {
            h.u32(*p);
        }
    }
}

/// Barlines and step annotations of a drum lane; nothing when it has none.
fn hash_lane_extras(lane: &muz_syntax::DrumLane, h: &mut SemanticHasher) {
    if !lane.barlines.is_empty() {
        h.u8(0xb1);
        h.u32(lane.barlines.len() as u32);
        for b in &lane.barlines {
            h.u32(*b as u32);
        }
    }
    if !lane.step_annotations.is_empty() {
        h.u8(0xa1);
        h.u32(lane.step_annotations.len() as u32);
        for (i, anns) in &lane.step_annotations {
            h.u32(*i as u32);
            hash_annotations(anns, h);
        }
    }
}

fn hash_score_item(it: &ScoreItem, h: &mut SemanticHasher) {
    match it {
        ScoreItem::Note {
            pitch,
            duration,
            annotations,
            slur_start,
            slur_end,
            grace,
            ..
        } => {
            h.u8(1);
            hash_gliding_pitch(pitch, h);
            hash_opt_dur(duration, h);
            hash_annotations(annotations, h);
            h.u8(*slur_start as u8);
            h.u8(*slur_end as u8);
            if *grace {
                h.u8(0x67);
            }
        }
        ScoreItem::Chord {
            pitches,
            duration,
            annotations,
            slur_start,
            slur_end,
            grace,
            ..
        } => {
            h.u8(2);
            h.u32(pitches.len() as u32);
            for p in pitches {
                hash_gliding_pitch(p, h);
            }
            hash_opt_dur(duration, h);
            hash_annotations(annotations, h);
            h.u8(*slur_start as u8);
            h.u8(*slur_end as u8);
            if *grace {
                h.u8(0x67);
            }
        }
        ScoreItem::Rest { duration, .. } => {
            h.u8(3);
            hash_opt_dur(duration, h);
        }
        ScoreItem::Interpolation { expr, .. } => {
            h.u8(4);
            hash_expr(expr, h);
        }
    }
}

fn hash_gliding_pitch(gp: &GlidingPitch, h: &mut SemanticHasher) {
    hash_pitch_atom(&gp.from, h);
    if let Some(to) = &gp.to {
        h.u8(1);
        hash_pitch_atom(to, h);
    } else {
        h.u8(0);
    }
    h.u8(gp.tie_next as u8);
}

fn hash_pitch_atom(p: &PitchAtom, h: &mut SemanticHasher) {
    match p {
        PitchAtom::Scientific { midi, .. } => {
            h.u8(1);
            h.f64(*midi);
        }
        PitchAtom::ChordDegree {
            degree,
            accidental,
            octave,
            ..
        } => {
            h.u8(2);
            h.u8(*degree as u8);
            h.u8(*accidental as u8);
            h.u8(*octave as u8);
        }
        PitchAtom::Mute(_) => h.u8(3),
    }
}

fn hash_opt_dur(d: &Option<DurationSpec>, h: &mut SemanticHasher) {
    if let Some(dur) = d {
        h.u8(1);
        h.i64(dur.beats_numer);
        h.i64(dur.beats_denom);
    } else {
        h.u8(0);
    }
}

fn hash_annotations(anns: &[NoteAnnotation], h: &mut SemanticHasher) {
    h.u32(anns.len() as u32);
    for a in anns {
        match a {
            NoteAnnotation::Dynamic { name, velocity, .. } => {
                h.u8(1);
                h.str(name);
                h.f64(*velocity as f64);
            }
            NoteAnnotation::Velocity { expr, .. } => {
                h.u8(2);
                hash_expr(expr, h);
            }
            NoteAnnotation::Glide { expr, .. } => {
                h.u8(3);
                hash_expr(expr, h);
            }
            NoteAnnotation::Articulation { name, args, .. } => {
                h.u8(4);
                h.str(name);
                h.u32(args.len() as u32);
                for arg in args {
                    if let Some(n) = &arg.name {
                        h.u8(1);
                        h.str(&n.name);
                    } else {
                        h.u8(0);
                    }
                    hash_expr(&arg.value, h);
                }
            }
            NoteAnnotation::Hairpin { kind, .. } => {
                h.u8(5);
                h.u8(*kind as u8);
            }
        }
    }
}

fn hash_stmt(s: &Stmt, h: &mut SemanticHasher) {
    match s {
        Stmt::Let(ld) => {
            h.u8(1);
            h.str(&ld.name.name);
            hash_opt_type(&ld.ty, h);
            hash_expr(&ld.value, h);
        }
        Stmt::Node(ns) => {
            h.u8(2);
            h.str(&ns.name.name);
            hash_expr(&ns.value, h);
        }
        Stmt::Out(e, _) => {
            h.u8(3);
            hash_expr(e, h);
        }
        Stmt::Expr(e) => {
            h.u8(4);
            hash_expr(e, h);
        }
        Stmt::Return(e, _) => {
            h.u8(5);
            if let Some(inner) = e {
                h.u8(1);
                hash_expr(inner, h);
            } else {
                h.u8(0);
            }
        }
    }
}

fn hash_expr(e: &Expr, h: &mut SemanticHasher) {
    match &e.kind {
        ExprKind::Number { value, unit, .. } => {
            h.u8(1);
            h.f64(*value);
            h.u8(*unit as u8);
        }
        ExprKind::Bool(b) => {
            h.u8(2);
            h.u8(*b as u8);
        }
        ExprKind::StringLit(s) => {
            h.u8(3);
            h.str(s);
        }
        ExprKind::PitchLit { midi, .. } => {
            h.u8(4);
            h.f64(*midi);
        }
        ExprKind::Ident(id) => {
            h.u8(5);
            h.str(id);
        }
        ExprKind::Field { base, field } => {
            h.u8(6);
            hash_expr(base, h);
            h.str(&field.name);
        }
        ExprKind::Index { base, index } => {
            h.u8(14);
            hash_expr(base, h);
            hash_expr(index, h);
        }
        ExprKind::Spread(inner) => {
            h.u8(15);
            hash_expr(inner, h);
        }
        ExprKind::Record(entries) => {
            h.u8(16);
            h.u32(entries.len() as u32);
            for e in entries {
                match e {
                    RecordEntry::Field { key, value, .. } => {
                        h.u8(1);
                        h.str(key);
                        hash_expr(value, h);
                    }
                    RecordEntry::Spread { expr, .. } => {
                        h.u8(2);
                        hash_expr(expr, h);
                    }
                }
            }
        }
        ExprKind::Lambda { params, body } => {
            h.u8(17);
            hash_params(params, h);
            hash_expr(body, h);
        }
        ExprKind::Score(sc) => {
            h.u8(18);
            h.u32(sc.segments.len() as u32);
            for seg in &sc.segments {
                h.u32(seg.repeat);
                h.u32(seg.bars.len() as u32);
                for bar in &seg.bars {
                    h.u32(bar.items.len() as u32);
                    for it in &bar.items {
                        hash_score_item(it, h);
                    }
                    hash_bar_ending(bar, h);
                }
            }
        }
        ExprKind::Drums(dr) => {
            h.u8(19);
            h.u32(dr.groups.len() as u32);
            for g in &dr.groups {
                h.u32(g.repeat);
                h.u32(g.lanes.len() as u32);
                for lane in &g.lanes {
                    h.str(&lane.name.name);
                    h.u32(lane.steps.len() as u32);
                    for (st, _) in &lane.steps {
                        h.u8(*st as u8);
                    }
                    hash_lane_extras(lane, h);
                }
            }
        }
        ExprKind::Unary { op, expr } => {
            h.u8(7);
            h.u8(*op as u8);
            hash_expr(expr, h);
        }
        ExprKind::Binary { op, lhs, rhs } => {
            h.u8(8);
            h.u8(*op as u8);
            hash_expr(lhs, h);
            hash_expr(rhs, h);
        }
        ExprKind::Call { callee, args } => {
            h.u8(9);
            hash_expr(callee, h);
            h.u32(args.len() as u32);
            for a in args {
                if let Some(n) = &a.name {
                    h.u8(1);
                    h.str(&n.name);
                } else {
                    h.u8(0);
                }
                hash_expr(&a.value, h);
            }
        }
        ExprKind::List(items) => {
            h.u8(10);
            h.u32(items.len() as u32);
            for it in items {
                hash_expr(it, h);
            }
        }
        ExprKind::PrefixCmp { op, rhs } => {
            h.u8(11);
            h.u8(*op as u8);
            hash_expr(rhs, h);
        }
        ExprKind::Block { stmts, tail } => {
            h.u8(12);
            h.u32(stmts.len() as u32);
            for s in stmts {
                hash_stmt(s, h);
            }
            if let Some(t) = tail {
                h.u8(1);
                hash_expr(t, h);
            } else {
                h.u8(0);
            }
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            h.u8(13);
            hash_expr(cond, h);
            hash_expr(then_branch, h);
            if let Some(eb) = else_branch {
                h.u8(1);
                hash_expr(eb, h);
            } else {
                h.u8(0);
            }
        }
    }
}

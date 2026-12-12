//! Read-only navigation through installed origins. The source of a failed
//! compile may lie outside the last successful snapshot. Preview it here
//! without changing the graph, revision, active trial or worker generations.
use super::*;
use muz_score::{DeclarationKind as Kind, SourceDeclaration};
use muz_types::{ByteSpan, DefId, SourceLocation};
use std::sync::Arc;

#[derive(Debug, Clone)]
struct Stop {
    role: &'static str,
    path: PathBuf,
    line: usize,
    col: usize,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct SourceTrail {
    stops: Vec<Stop>,
    index: usize,
    pub(super) preview: Option<(PathBuf, Arc<str>)>,
}

impl SourceTrail {
    pub(crate) fn is_preview(&self) -> bool {
        self.preview.is_some()
    }
    pub(crate) fn preview_hash(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let Some((_, text)) = &self.preview else {
            return 0;
        };
        let mut h = DefaultHasher::new();
        text.hash(&mut h);
        h.finish()
    }

    pub(crate) fn label(&self) -> Option<String> {
        let stop = self.stops.get(self.index)?;
        Some(format!(
            "{} · {}:{} · {}/{}",
            stop.role,
            stop.line + 1,
            stop.col + 1,
            self.index + 1,
            self.stops.len()
        ))
    }
    pub(crate) fn multiple(&self) -> bool {
        self.stops.len() > 1
    }
    fn push(&mut self, stop: Stop) {
        if !self.stops.iter().any(|s| {
            s.role == stop.role && s.path == stop.path && s.line == stop.line && s.col == stop.col
        }) {
            self.stops.push(stop);
        }
    }
    fn span(&mut self, ws: &CompiledWorkspace, role: &'static str, path: &Path, span: ByteSpan) {
        let files = &ws.source.files;
        let Some((file, text)) = files
            .get_key_value(path)
            .or_else(|| files.get_key_value(&ws.source.root_dir.join(path)))
        else {
            return;
        };
        let Some(prefix) = text.get(..span.start as usize) else {
            return;
        };
        let line = prefix.bytes().filter(|&b| b == b'\n').count();
        let col = prefix
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count();
        self.push(Stop {
            role,
            path: file.clone(),
            line,
            col,
        });
    }
    fn location(&mut self, ws: &CompiledWorkspace, role: &'static str, loc: &SourceLocation) {
        self.span(ws, role, Path::new(&loc.file), loc.span);
    }
    fn tone(&mut self, ws: &CompiledWorkspace, part: &muz_score::CompiledPart, id: DefId) {
        let perf = &part.performance;
        if let Some(calls) = perf.tone_calls.get(&id) {
            for (i, loc) in calls.iter().enumerate() {
                self.location(ws, if i == 0 { "Expression" } else { "Caller" }, loc);
            }
        } else if let Some(loc) = perf.tone_sources.get(&id) {
            self.location(ws, "Expression", loc);
        }
        for scope in perf.scopes.iter().filter(|s| s.tones.contains(&id)) {
            for &span in &scope.item_spans {
                self.span(ws, "Modifier", Path::new(&scope.file), span);
            }
        }
        for site in perf.sources.iter().filter(|s| s.tones.contains(&id)) {
            let path = Path::new(&site.file);
            let over = ws.source.declarations.get(path).is_some_and(|decls| {
                decls
                    .iter()
                    .any(|d| d.kind == Kind::Override && d.name_span == site.span)
            });
            self.span(
                ws,
                if over { "Override" } else { "Placement" },
                path,
                site.span,
            );
            if over && let muz_score::PartOrigin::Declared(decls) = &part.origin {
                for loc in decls {
                    self.location(ws, "Part", loc);
                }
            }
        }
    }
}

impl DeskState {
    pub(crate) fn step_origin(&mut self, delta: isize, tx: &mut Tx) {
        let trail = &mut self.shell.trail;
        if trail.stops.is_empty() {
            return;
        }
        trail.index =
            (trail.index as isize + delta).rem_euclid(trail.stops.len() as isize) as usize;
        let stop = &trail.stops[trail.index];
        let line = stop.line;
        self.shell.source_file_path = Some(stop.path.clone());
        self.shell.source_focus_line = Some(line);
        self.shell.source_follow_playhead = false;
        self.shell.stage = Stage::Source;
        self.shell.source_tab = SourceTab::Source;
        self.shell.show_diagnostics_popover = false;
        self.sync_live_bindings();
        crate::source_view::reveal_source_line(tx, line);
    }

    fn open_trail(&mut self, trail: SourceTrail, tx: &mut Tx) {
        if trail.stops.is_empty() {
            self.set_status("No written source for this selection");
            return;
        }
        self.shell.trail = trail;
        self.step_origin(0, tx);
    }

    fn declaration(&self, id: &str, kind: Option<Kind>) -> Option<(PathBuf, SourceDeclaration)> {
        let source = &self.document.workspace.source;
        for entry in self.source_tree_groups().into_iter().flat_map(|g| g.files) {
            let path = entry.path;
            // An unsaved editor overlay has no cached declarations.
            let fresh;
            let decls = match source.declarations.get(&path) {
                Some(decls) => decls,
                None => {
                    let text = source.files.get(&path)?;
                    fresh = SourceDeclaration::collect(
                        &muz_syntax::parse(&path.to_string_lossy(), text).file,
                    );
                    &fresh
                }
            };
            if let Some(decl) = decls
                .iter()
                .find(|d| d.name == id && kind.is_none_or(|k| d.kind == k))
            {
                return Some((path, decl.clone()));
            }
        }
        None
    }

    fn add_binding(&self, trail: &mut SourceTrail, id: &str, kind: Option<Kind>) {
        let ws = &self.document.workspace;
        if let Some((path, decl)) = self.declaration(id, kind) {
            let role = match decl.kind {
                Kind::Track => "Track",
                Kind::Bus => "Bus",
                Kind::Part => "Part",
                Kind::Patch => "Patch",
                Kind::Override => "Override",
            };
            trail.span(ws, role, &path, decl.name_span);
        }
    }

    pub(crate) fn jump_to_device(&mut self, node: NodeId, tx: &mut Tx) {
        self.select_device(node);
        let mut trail = SourceTrail::default();
        self.add_device_origin(&mut trail, node);
        if let Some(strip) = self
            .strips
            .iter()
            .find(|st| st.node_id == node || st.chain_nodes.contains(&node))
        {
            self.add_binding(
                &mut trail,
                &strip.id,
                Some(if strip.is_bus { Kind::Bus } else { Kind::Track }),
            );
        }
        self.open_trail(trail, tx);
    }

    fn add_device_origin(&self, trail: &mut SourceTrail, node: NodeId) {
        let ws = &self.document.workspace;
        if let Some(origin) = ws.device_origins.get(&node) {
            trail.span(ws, "Device", &origin.file, origin.constructor);
            for &span in &origin.adapters {
                trail.span(ws, "Caller", &origin.file, span);
            }
        }
    }

    pub fn jump_to_source_for_id(&mut self, id: &str, tx: &mut Tx) {
        let mut trail = SourceTrail::default();
        let track = self
            .document
            .topology
            .tracks
            .iter()
            .position(|t| t.track_id == id);
        let bus = self
            .document
            .topology
            .buses
            .iter()
            .find(|b| b.bus_id == id)
            .map(|b| b.node_id);
        if let Some(ti) = track {
            self.select_track(ti);
        } else if let Some(node) = bus {
            self.select_device(node);
        }
        let kind = track.map(|_| Kind::Track).or(bus.map(|_| Kind::Bus));
        self.add_binding(&mut trail, id, kind);
        if let Some(node) = self.selection.device
            && self
                .strips
                .iter()
                .any(|s| s.id == id && (s.node_id == node || s.chain_nodes.contains(&node)))
        {
            self.add_device_origin(&mut trail, node);
        }
        self.open_trail(trail, tx);
    }

    pub(crate) fn jump_to_meter(&mut self, idx: usize, tx: &mut Tx) {
        let Some(strip) = self.strips.get(idx) else {
            return;
        };
        if strip.is_bus {
            let id = strip.id.clone();
            self.jump_to_source_for_id(&id, tx);
        } else {
            self.jump_to_tone(idx, self.playhead_tick(), true, tx);
        }
    }

    pub(crate) fn jump_to_tone(
        &mut self,
        ti: usize,
        tick: ScoreTick,
        performed: bool,
        tx: &mut Tx,
    ) {
        self.select_track(ti);
        let Some(track) = self.document.topology.tracks.get(ti) else {
            return;
        };
        let ws = &self.document.workspace;
        let mut trail = SourceTrail::default();
        if let Some(part) = track.part_id.as_ref().and_then(|p| ws.parts.get(p)) {
            if performed {
                for tone in self.sounding_tones(ti, tick) {
                    trail.tone(ws, part, tone);
                }
            } else {
                for event in &part.score.events {
                    let ScoreEvent::Voicing { at, dur, tones, .. } = event;
                    if *at <= tick && tick.0 < at.0 + dur.0 {
                        for tone in tones {
                            trail.tone(ws, part, tone.id);
                        }
                    }
                }
            }
        }
        self.add_binding(&mut trail, &track.track_id, Some(Kind::Track));
        self.open_trail(trail, tx);
    }
}

impl DeskState {
    fn inspection(
        &self,
        path: PathBuf,
        line: usize,
        col: usize,
        role: &'static str,
    ) -> Option<SourceTrail> {
        let mut trail = SourceTrail::default();
        if !self.document.workspace.source.files.contains_key(&path) {
            trail.preview = Some((path.clone(), std::fs::read_to_string(&path).ok()?.into()));
        }
        trail.push(Stop {
            role,
            path,
            line: line.saturating_sub(1),
            col: col.saturating_sub(1),
        });
        Some(trail)
    }

    fn diagnostic_owner(&self, trail: &mut SourceTrail, path: &Path, byte: u32) -> Option<usize> {
        let ws = &self.document.workspace;
        let contains = |span: ByteSpan| span.start <= byte && byte < span.end;
        let decl = ws
            .source
            .declarations
            .get(path)
            .and_then(|entries| entries.iter().find(|d| contains(d.span)));
        let tracks = &self.document.topology.tracks;
        let mut candidates: Vec<_> = tracks.iter().enumerate().collect();
        candidates.sort_by_key(|(i, _)| *i != self.selection.track);
        for (i, t) in candidates {
            if decl.is_some_and(|d| d.kind == Kind::Track && d.name == t.track_id) {
                return Some(i);
            }
            let Some(part) = t.part_id.as_ref().and_then(|p| ws.parts.get(p)) else {
                continue;
            };
            let perf = &part.performance;
            let hit = |loc: &SourceLocation| Path::new(&loc.file) == path && contains(loc.span);
            let tone = perf
                .tone_sources
                .iter()
                .find(|(_, loc)| hit(loc))
                .map(|(id, _)| *id)
                .or_else(|| {
                    perf.tone_calls
                        .iter()
                        .find(|(_, locs)| locs.iter().any(hit))
                        .map(|(id, _)| *id)
                });
            if let Some(id) = tone {
                trail.tone(ws, part, id);
                self.add_binding(trail, &t.track_id, Some(Kind::Track));
                return Some(i);
            }
            if decl.is_some_and(|d| {
                matches!(d.kind, Kind::Part | Kind::Override) && Some(&d.name) == t.part_id.as_ref()
            }) {
                self.add_binding(trail, &t.track_id, Some(Kind::Track));
                return Some(i);
            }
        }
        None
    }

    pub fn jump_to_diagnostic(&mut self, idx: usize, tx: &mut Tx) {
        let Some(diag) = self.compile_diagnostics.get(idx).cloned() else {
            return;
        };
        let (line, col) = self.diagnostic_line_col(&diag);
        let Some(path) = self.resolve_diagnostic_source_path(&diag.file) else {
            self.set_status("This diagnostic has no available source");
            return;
        };
        let Some(mut trail) = self.inspection(path.clone(), line, col, "Diagnostic") else {
            self.set_status("Could not read the diagnostic source");
            return;
        };
        if self.compile_banner.is_some()
            && !trail.is_preview()
            && let Ok(text) = std::fs::read_to_string(&path)
            && self
                .document
                .workspace
                .source
                .files
                .get(&path)
                .is_some_and(|source| **source != text)
        {
            let prefix =
                &text[..text.floor_char_boundary((diag.span.start as usize).min(text.len()))];
            trail.stops[0].line = prefix.bytes().filter(|&b| b == b'\n').count();
            trail.stops[0].col = prefix
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .chars()
                .count();
            trail.preview = Some((path.clone(), text.into()));
        }
        if trail.is_preview() {
            trail.stops[0].role = "Diagnostic preview";
        } else if let Some(track) = self.diagnostic_owner(&mut trail, &path, diag.span.start) {
            self.select_track(track);
        }
        let line = trail.stops[0].line + 1;
        self.open_trail(trail, tx);
        self.set_status(format!("Opened {} at line {line}", diag.code.as_str()));
    }

    pub fn jump_to_gate_metric(&mut self, idx: usize, tx: &mut Tx) {
        let Some(metric) = self.gates_report.as_ref().and_then(|r| r.metrics.get(idx)) else {
            return;
        };
        let Some(raw) = &metric.source_file else {
            return;
        };
        let line = metric.source_line.unwrap_or(1).max(1);
        let Some(trail) = self
            .resolve_diagnostic_source_path(&raw.to_string_lossy())
            .and_then(|path| self.inspection(path, line, 1, "Gate"))
        else {
            self.set_status("Could not read the gate source");
            return;
        };
        let msg = format!("Opened gate {} (line {line})", metric.id);
        if let Some(id) = &metric.track_id
            && let Some(i) = self
                .document
                .topology
                .tracks
                .iter()
                .position(|t| &t.track_id == id)
        {
            self.select_track(i);
        }
        self.open_trail(trail, tx);
        self.set_status(msg);
    }
}

impl DeskState {
    pub(crate) fn focus_source_line(&mut self, line: usize) {
        self.shell.trail.stops.clear();
        self.shell.source_focus_line = Some(line);
        if self.shell.trail.is_preview() {
            return;
        }
        let Some((path, text)) = self.active_source_entry() else {
            return;
        };
        let offset = text
            .split_inclusive('\n')
            .take(line)
            .map(str::len)
            .sum::<usize>() as u32;
        let end = offset + text.lines().nth(line).map_or(0, |s| s.len() as u32);
        let Some(decl) = self
            .document
            .workspace
            .source
            .declarations
            .get(path)
            .and_then(|ds| {
                ds.iter()
                    .find(|d| d.span.start <= end && offset < d.span.end)
            })
        else {
            return;
        };
        let topo = &self.document.topology;
        match decl.kind {
            Kind::Track => {
                if let Some(i) = topo.tracks.iter().position(|t| t.track_id == decl.name) {
                    self.select_track(i);
                }
            }
            Kind::Bus => {
                if let Some(bus) = topo.buses.iter().find(|b| b.bus_id == decl.name) {
                    self.select_device(bus.node_id);
                }
            }
            Kind::Part | Kind::Override => {
                let mut matches = topo
                    .tracks
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.part_id.as_ref() == Some(&decl.name));
                if let Some((i, _)) = matches.next()
                    && matches.next().is_none()
                {
                    self.select_track(i);
                }
            }
            Kind::Patch => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PIECE: &str = r#"piece trace
meter 4/4
tempo 120bpm
form main:2
fn riff() = score { | c4:w | d4:w | }
part melody in main : Mono = riff()
override main / melody [bars 2..3] {
  score { | f4:w | }
}
part pad in main : Mono { score { | g3:w | a3:w | } }
/*
track lead = melody -> synth.studio() -> master
*/
track low = pad -> synth.studio() -> master
track lead = melody -> synth.studio() -> master
"#;

    fn desk() -> DeskState {
        DeskState::from_compiled_workspace(
            muz_score::compile_source_str("probe.mz", PIECE).unwrap(),
            None,
            None,
            true,
            String::new(),
        )
    }

    #[test]
    fn source_traces_follow_the_played_note_through_calls_placements_and_overrides() {
        let mut d = desk();
        let tx = &mut Tx::default();
        let lead = d
            .document
            .topology
            .tracks
            .iter()
            .position(|t| t.track_id == "lead")
            .unwrap();
        d.jump_to_tone(lead, ScoreTick(1), false, tx);
        let steps = |d: &DeskState| {
            d.shell
                .trail
                .stops
                .iter()
                .map(|s| (s.role, s.line))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            steps(&d),
            vec![
                ("Expression", 4),
                ("Caller", 5),
                ("Placement", 5),
                ("Track", 14)
            ]
        );
        assert_eq!(d.selection.track, lead);
        d.step_origin(-1, tx);
        assert_eq!(d.shell.source_focus_line, Some(14));
        d.focus_source_line(13);
        assert_eq!(d.selected_track_name(), "low");
        d.seek_to_tick(ScoreTick(4 * CANONICAL_PPQ + 1000));
        d.jump_to_meter(lead, tx);
        assert_eq!(d.selection.track, lead);
        assert_eq!(
            steps(&d),
            vec![
                ("Expression", 7),
                ("Override", 6),
                ("Part", 5),
                ("Track", 14)
            ]
        );
        let start = PIECE.find("c4:w").unwrap() as u32;
        d.compile_diagnostics.push(Diagnostic::new(
            muz_types::DiagCode::E0102,
            "probe.mz",
            ByteSpan {
                start,
                end: start + 2,
            },
            "probe",
        ));
        d.jump_to_diagnostic(0, tx);
        assert_eq!(steps(&d)[0], ("Diagnostic", 4));
        assert!(steps(&d).contains(&("Caller", 5)));
    }

    #[test]
    fn diagnostic_preview_preserves_the_installed_snapshot_and_trial() {
        let mut d = desk();
        d.abx.scene_pair();
        let key = d.abx.key().cloned();
        let snapshot = d.document.workspace.source.clone();
        let generation = d.document.source_generation;
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("uncompiled.mz");
        std::fs::write(&outside, "// a\nerror").unwrap();
        d.compile_diagnostics.push(Diagnostic::new(
            muz_types::DiagCode::E0102,
            outside.to_string_lossy(),
            ByteSpan { start: 5, end: 10 },
            "probe",
        ));
        d.jump_to_diagnostic(0, &mut Tx::default());
        assert_eq!(d.active_source_entry().unwrap().0, &outside);
        assert_eq!(d.shell.source_focus_line, Some(1));
        assert!(Arc::ptr_eq(&snapshot, &d.document.workspace.source));
        assert_eq!(generation, d.document.source_generation);
        assert_eq!(d.abx.key(), key.as_ref());
    }
}

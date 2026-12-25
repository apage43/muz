//! Move the inputs of a successful discovery to another compiler. Rebuild
//! declarations and diagnostics locally so every span matches the buffers.
use super::*;
use crate::CompileSession;
use loading::LoadedTarget;
use muz_proto::live::{SourceImage, SourceInput};

impl SourceSnapshot {
    pub fn image(&self) -> SourceImage {
        let c = &self.context;
        let siblings = &c.sibling_index;
        SourceImage::new(SourceInput {
            root_dir: self.root_dir.clone(),
            target_path: self.target_path.clone(),
            loaded_files: self.loaded_files.clone(),
            files: self
                .files
                .iter()
                .map(|(p, text)| (p.clone(), text.to_string()))
                .collect(),
            imports: self
                .import_map
                .iter()
                .map(|((file, name), resolved)| (file.clone(), name.clone(), resolved.clone()))
                .collect(),
            external_spines: c.external_spines.clone(),
            external_spine_for: c.external_spine_for.clone(),
            dir_sibling_seeds: c.dir_sibling_seeds.clone(),
            providers: c.providers.clone(),
            tracks: siblings.tracks.clone(),
            buses: siblings.buses.clone(),
            parts: siblings.parts.clone(),
            track_has_gain_insert: siblings.track_has_gain_insert.clone(),
            bus_has_gain_insert: siblings.bus_has_gain_insert.clone(),
        })
    }
}

impl CompileSession {
    /// Compile saved or unsaved text without reopening the score, discovering
    /// new siblings, or replacing any files on disk.
    pub fn compile_image(
        &mut self,
        image: &SourceImage,
    ) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.run(|memo| {
            let loaded = load_image(image).map_err(|reason| {
                vec![io_diag(
                    &image.input.target_path,
                    format!("invalid source image: {reason}"),
                )]
            })?;
            pipeline::compile(&loaded, memo)
        })
    }
}

fn load_image(image: &SourceImage) -> Result<LoadedTarget, &'static str> {
    let i = &image.input;
    if !image.intact() {
        return Err("contents changed after discovery");
    }
    let mut positions = BTreeMap::new();
    for (index, file) in i.loaded_files.iter().enumerate() {
        if !i.files.contains_key(file) || positions.insert(canonical_or_self(file), index).is_some()
        {
            return Err("missing or repeated source");
        }
    }
    if positions.is_empty()
        || positions.len() != i.files.len()
        || (i.root_dir != i.target_path && !i.files.contains_key(&i.target_path))
        || i.dir_sibling_seeds
            .iter()
            .any(|p| !positions.contains_key(&canonical_or_self(p)))
    {
        return Err("source set does not match target");
    }
    let mut imports = BTreeMap::new();
    for (file, name, resolved) in &i.imports {
        if !i.files.contains_key(file)
            || !positions.contains_key(&canonical_or_self(resolved))
            || imports
                .insert((file.clone(), name.clone()), resolved.clone())
                .is_some()
        {
            return Err("unresolved or duplicate import");
        }
    }
    if i.external_spine_for
        .iter()
        .any(|(m, spine)| !positions.contains_key(m) || !positions.contains_key(spine))
        || !i.external_spines.iter().all(|p| positions.contains_key(p))
        || !i.track_has_gain_insert.is_subset(&i.tracks)
        || !i.bus_has_gain_insert.is_subset(&i.buses)
    {
        return Err("invalid spine or sibling assumptions");
    }
    Ok(LoadedTarget {
        root_dir: i.root_dir.clone(),
        target_path: i.target_path.clone(),
        loaded_files: i.loaded_files.clone(),
        sources: i
            .files
            .iter()
            .map(|(p, text)| (p.clone(), text.as_str().into()))
            .collect(),
        import_map: imports,
        context: LoadContext {
            external_spines: i.external_spines.clone(),
            external_spine_for: i.external_spine_for.clone(),
            dir_sibling_seeds: i.dir_sibling_seeds.clone(),
            providers: i.providers.clone(),
            sibling_index: SiblingIndex {
                tracks: i.tracks.clone(),
                buses: i.buses.clone(),
                parts: i.parts.clone(),
                track_has_gain_insert: i.track_has_gain_insert.clone(),
                bus_has_gain_insert: i.bus_has_gain_insert.clone(),
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn serialized_partial_project_keeps_imports_unsaved_notes_routes_and_error_spans() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("spine.mz"),
            "piece partial\nmeter 4/4\ntempo 120bpm\nform a:1\n",
        )
        .unwrap();
        let target = root.join("lead.mz");
        let helper = root.join("motif.mz");
        let mix = root.join("mix.mz");
        let src = "use \"motif.mz\"\npart line : Mono = motif\ntrack lead = line -> synth.studio() -> shared_bus\n";
        fs::write(&target, src).unwrap();
        fs::write(&helper, "let motif = score { | c4:w | }\n").unwrap();
        fs::write(&mix, "bus shared_bus = [fx.gain()] -> master\n").unwrap();
        let mut original = compile_target(&target).unwrap();
        let mut worker = CompileSession::new();
        for name in ["motif", "undefined"] {
            let text = format!(
                "// shifted\n\n{}",
                src.replace("= motif", &format!("= {name}"))
            );
            original.set_source(target.clone(), text);
            let expected = CompileSession::new().compile_snapshot(&original.source);
            assert_eq!(expected.is_ok(), name == "motif");
            let encoded = serde_json::to_vec(&original.source.image()).unwrap();
            fs::write(&helper, "let motif = score { | g5:w | }\n").unwrap();
            fs::write(&mix, "").unwrap();
            fs::write(&target, "bad").unwrap();
            let actual = worker.compile_image(&serde_json::from_slice(&encoded).unwrap());
            assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
        }
    }

    #[test]
    fn a_bad_image_cannot_replace_a_valid_input() {
        let ws = compile_source_str("piece.mz", "piece probe\nmeter 4/4\nform a:1\n").unwrap();
        let mut image = ws.source.image();
        let mut session = CompileSession::new();
        session.compile_image(&image).unwrap();
        image.input.files.values_mut().next().unwrap().push(' ');
        assert!(session.compile_image(&image).is_err());
        let mut input = image.input;
        input.loaded_files.push(input.target_path.clone());
        assert!(
            session
                .compile_image(&SourceImage::new(input.clone()))
                .is_err()
        );
        input.loaded_files.pop();
        input.imports.push((
            input.target_path.clone(),
            "absent".into(),
            "absent.mz".into(),
        ));
        assert!(session.compile_image(&SourceImage::new(input)).is_err());
        session.compile_image(&ws.source.image()).unwrap();
    }
}

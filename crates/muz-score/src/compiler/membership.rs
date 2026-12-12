//! Project membership and diagnostic-only sibling discovery.
use super::*;
use serde::Serialize;

pub(super) type Providers = BTreeMap<String, BTreeSet<PathBuf>>;

pub(super) fn index_values(providers: &mut Providers, path: &Path, file: &SourceFile) {
    for name in top_level_value_names(file) {
        providers.entry(name).or_default().insert(path.to_owned());
    }
}

impl LoadContext {
    pub(super) fn index_sibling(&mut self, path: &Path, parsed: &ParseOutput) {
        if declares_own_piece_or_form(&parsed.file) {
            return;
        }
        // Route recovery is useful while a sibling is being written. Never
        // promote a recovered declaration to an executable definition.
        index_sibling_ast(&parsed.file, &mut self.sibling_index);
        if !parsed
            .diagnostics
            .iter()
            .any(|d| d.severity == muz_types::DiagnosticSeverity::Error)
        {
            index_values(&mut self.providers, path, &parsed.file);
        }
    }
}

pub(super) fn check_imports(
    input: &ModuleInput<'_>,
    free: &FreeVars,
    scopes: &Scopes,
    providers: &Providers,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(module) = scopes.modules.get(&input.key) else {
        return;
    };
    for (name, span) in &free.names {
        let Some(files) = providers.get(name) else {
            continue;
        };
        if module.names.contains_key(name)
            || scopes.parts.contains_key(name)
            || crate::binding::is_core_builtin(name)
        {
            continue;
        }
        let candidates: Vec<_> = files
            .iter()
            .filter_map(|f| f.file_name()?.to_str())
            .collect();
        let Some(first) = candidates.first() else {
            continue;
        };
        let paths = candidates.join(", ");
        let (code, why) = if candidates.len() > 1 {
            (
                DiagCode::E0368,
                format!("Several files define `{name}` ({paths}). Choose one."),
            )
        } else {
            (
                DiagCode::E0320,
                format!("`{name}` is defined in `{first}`."),
            )
        };
        push_unique(
            diagnostics,
            Diagnostic::new(
                code,
                &input.key,
                *span,
                format!("{why} Add `use \"./{first}\"` or import it under an alias."),
            ),
        );
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceRole {
    Entry,
    DirectoryMember,
    Spine,
    ExternalSpine,
    Import,
    Library,
    EmbeddedLibrary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LoadedSource {
    pub path: PathBuf,
    pub role: SourceRole,
    pub imported_by: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LoadReport {
    pub files: Vec<LoadedSource>,
    pub assumed_tracks: BTreeSet<String>,
    pub assumed_buses: BTreeSet<String>,
    pub assumed_parts: BTreeSet<String>,
}

pub(super) fn report(
    target: &Path,
    inputs: &[ModuleInput<'_>],
    library: &BTreeSet<String>,
    context: &LoadContext,
) -> LoadReport {
    let mut importers: BTreeMap<&str, Vec<PathBuf>> = BTreeMap::new();
    for m in inputs {
        for edge in &m.uses {
            importers
                .entry(&edge.target)
                .or_default()
                .push(m.key.clone().into());
        }
    }
    let cache = crate::library::default_cache_root();
    let files = inputs
        .iter()
        .map(|m| {
            let path = PathBuf::from(&m.key);
            let imported_by = importers.remove(m.key.as_str()).unwrap_or_default();
            let role = if path == target {
                SourceRole::Entry
            } else if m.is_spine {
                SourceRole::Spine
            } else if library.contains(&m.key) {
                if cache.as_ref().is_some_and(|base| path.starts_with(base)) {
                    SourceRole::EmbeddedLibrary
                } else {
                    SourceRole::Library
                }
            } else if !context.external_spines.is_empty()
                && context.external_spines.contains(&canonical_or_self(&path))
            {
                SourceRole::ExternalSpine
            } else if imported_by.is_empty() {
                SourceRole::DirectoryMember
            } else {
                SourceRole::Import
            };
            LoadedSource {
                path,
                role,
                imported_by,
            }
        })
        .collect();
    let siblings = &context.sibling_index;
    LoadReport {
        files,
        assumed_tracks: siblings.tracks.clone(),
        assumed_buses: siblings.buses.clone(),
        assumed_parts: siblings.parts.clone(),
    }
}

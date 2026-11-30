//! Dimensional unit, effect (`pure`, `asset`, `seed`), and declaration-level
//! semantic checker with line-shift-invariant `SemanticHash` query memoization.

use muz_types::{DefId, SemanticHash, SourceSpanTable};

#[derive(Clone, Debug, Default)]
pub struct ModuleSummary {
    pub module_id: DefId,
    pub semantic_hash: SemanticHash,
    pub spans: SourceSpanTable,
}

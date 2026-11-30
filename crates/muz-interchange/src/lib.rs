//! Session interchange (`DAWProject`, SMF loss-reporting adapter, single-source
//! `DeviceState`). Emits typed `FidelityIssue` lists; `--strict` rejects only
//! genuine `Approximated` / `Dropped` fidelity issues.

use muz_types::{FidelityIssue, FidelitySeverity};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FidelityReport {
    pub issues: Vec<FidelityIssue>,
}

impl FidelityReport {
    pub fn passes_strict(&self) -> bool {
        self.issues
            .iter()
            .all(|i| i.severity == FidelitySeverity::Exact)
    }
}

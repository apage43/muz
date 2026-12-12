//! Session interchange (`DAWProject`, SMF loss-reporting adapter and reader,
//! single-source `DeviceState`). Exports the performed timeline (every `with`
//! modifier, gesture and per-note expression, as `mz render` plays it) and emits
//! typed `FidelityIssue` lists; `--strict` rejects only genuine `Approximated` /
//! `Dropped` fidelity issues.

use muz_types::{FidelityIssue, FidelitySeverity};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(test)]
#[allow(non_snake_case)]
mod W_clap_tests;
#[cfg(test)]
#[allow(non_snake_case)]
mod W_clap_verify;
#[cfg(test)]
#[allow(non_snake_case)]
mod X_interchange_tests;
pub mod dawproject;
pub mod device_state;
mod notes;
pub mod smf;
pub mod smf_import;
pub mod smf_part;
#[cfg(test)]
mod tests;

pub use dawproject::{AudioStems, DawProjectOptions, export_dawproject};
pub use device_state::{
    DEVICE_STATE_MAGIC, DEVICE_STATE_VERSION, DeviceState, DeviceStateError, MUZ2_FX_PLUGIN_ID,
    MUZ2_INSTRUMENT_PLUGIN_ID, MUZ2_PITCH_BEND_RANGE_SEMITONES, MUZ2_RESERVED_CONTROLLERS,
    NATIVE_DEVICE_TYPE_IDS, clap_parameter_range, muz2_tuning_is_lane,
};
pub use smf::{SMF_TICKS_PER_BEAT, export_smf};
pub use smf_import::{
    SmfControl, SmfImport, SmfMeter, SmfNote, SmfPitchBend, SmfReadError, SmfReadIssue, SmfTempo,
    SmfTrack, read_smf, read_smf_file,
};
pub use smf_part::{
    NoteTiming, PartImport, PartImportError, PartImportIssue, PartImportOptions, import_part,
    import_readable_part,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FidelityReport {
    /// Every record about content the target format is meant to carry.
    pub issues: Vec<FidelityIssue>,
    /// Content the target format does not model by design (the audio graph of
    /// a Standard MIDI File, which carries the performance only). Listed so
    /// nothing disappears unreported; never considered by `--strict`.
    #[serde(default)]
    pub outside_format: Vec<FidelityIssue>,
}

impl FidelityReport {
    pub fn passes_strict(&self) -> bool {
        self.issues
            .iter()
            .all(|i| i.severity == FidelitySeverity::Exact)
    }

    /// Every `Approximated` or `Dropped` record, in report order.
    pub fn non_exact(&self) -> Vec<&FidelityIssue> {
        self.issues
            .iter()
            .filter(|i| i.severity != FidelitySeverity::Exact)
            .collect()
    }

    /// Number of records with `severity` (format-scope records only).
    pub fn count(&self, severity: FidelitySeverity) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == severity)
            .count()
    }

    pub(crate) fn outside(&mut self, code: &str, node_path: &str, severity: FidelitySeverity) {
        let issue = FidelityIssue {
            code: code.to_owned(),
            node_path: node_path.to_owned(),
            severity,
        };
        if !self.outside_format.contains(&issue) {
            self.outside_format.push(issue);
        }
    }

    /// Appends an issue unless an identical record is already present.
    pub(crate) fn record(&mut self, code: &str, node_path: &str, severity: FidelitySeverity) {
        let issue = FidelityIssue {
            code: code.to_owned(),
            node_path: node_path.to_owned(),
            severity,
        };
        if !self.issues.contains(&issue) {
            self.issues.push(issue);
        }
    }

    pub(crate) fn approximated(&mut self, code: &str, node_path: &str) {
        self.record(code, node_path, FidelitySeverity::Approximated);
    }

    pub(crate) fn dropped(&mut self, code: &str, node_path: &str) {
        self.record(code, node_path, FidelitySeverity::Dropped);
    }
}

/// Typed export failure. `Display` mirrors `Debug`; phrasing belongs to the CLI.
#[derive(Debug)]
pub enum InterchangeError {
    /// `--strict` export refused; nothing was written.
    StrictFidelityRejected(FidelityReport),
    Perform {
        part_id: String,
        reason: muz_perform::PerformError,
    },
    InvalidStem {
        track_id: String,
    },
    DeviceState(DeviceStateError),
    Io(io::Error),
    Zip(zip::result::ZipError),
    Wav(hound::Error),
}

impl fmt::Display for InterchangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StrictFidelityRejected(report) => {
                let approximated = report.count(FidelitySeverity::Approximated);
                let dropped = report.count(FidelitySeverity::Dropped);
                write!(
                    f,
                    "strict export rejected ({approximated} approximated, {dropped} dropped); omit `--strict` to export anyway"
                )
            }
            Self::Perform { part_id, reason } => {
                write!(f, "performing part `{part_id}` failed: {reason}")
            }
            Self::InvalidStem { track_id } => {
                write!(f, "invalid stem for track `{track_id}`")
            }
            Self::DeviceState(e) => write!(f, "device state error: {e}"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Zip(e) => write!(f, "zip error: {e}"),
            Self::Wav(e) => write!(f, "WAV error: {e}"),
        }
    }
}

impl std::error::Error for InterchangeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DeviceState(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Zip(e) => Some(e),
            Self::Wav(e) => Some(e),
            _ => None,
        }
    }
}

impl From<DeviceStateError> for InterchangeError {
    fn from(e: DeviceStateError) -> Self {
        Self::DeviceState(e)
    }
}

impl From<io::Error> for InterchangeError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<zip::result::ZipError> for InterchangeError {
    fn from(e: zip::result::ZipError) -> Self {
        Self::Zip(e)
    }
}

impl From<hound::Error> for InterchangeError {
    fn from(e: hound::Error) -> Self {
        Self::Wav(e)
    }
}

/// Writes through a sibling temporary file so a failed export never leaves a
/// truncated artifact (or clobbers a previous good one) at `path`.
pub(crate) fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<(), InterchangeError>,
) -> Result<(), InterchangeError> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let mut name = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
        .to_os_string();
    name.push(format!(
        ".{}.{}.partial",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let partial: PathBuf = path.with_file_name(name);
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(&partial)?;
    let result = write(&mut file).and_then(|()| {
        drop(file);
        std::fs::rename(&partial, path).map_err(InterchangeError::from)
    });
    if result.is_err() {
        // Best effort: the primary error is the one worth reporting.
        let _ = std::fs::remove_file(&partial);
    }
    result
}

//! How store refusals read: once through the daemon, and with a name for the project root.

use crate::{ClientError, ErrorCode, daemon::error_response, store::StoreError};
use muz_proto::DaemonResponse;
use muz_types::{ByteSpan, Diagnostic, DiagnosticSeverity};
use std::path::PathBuf;

fn diagnostic() -> Diagnostic {
    Diagnostic {
        code: muz_types::DiagCode::E0347,
        severity: DiagnosticSeverity::Error,
        file: "piece.mz".into(),
        span: ByteSpan::default(),
        message: "out of range".into(),
    }
}

#[test]
fn X_cli_a_store_error_through_the_daemon_names_its_code_once() {
    let err = StoreError::EditedProjectDoesNotCompile {
        file: "piece.mz".into(),
        diagnostics: vec![diagnostic()],
    };
    let in_process = err.to_string();
    let DaemonResponse::Error { code, message } = error_response(err.into()) else {
        panic!("not an error response");
    };
    assert_eq!(code, "store.edited_compile");
    let client = ClientError::Daemon {
        code: ErrorCode::parse(&code),
        message,
    }
    .to_string();
    assert_eq!(client, in_process);
    assert_eq!(
        client.matches("store.edited_compile").count(),
        1,
        "{client}"
    );
}

#[test]
fn X_cli_other_daemon_errors_keep_their_whole_message() {
    let DaemonResponse::Error { code, message } =
        error_response(anyhow::anyhow!("store.edited_compile: not a store error"))
    else {
        panic!("not an error response");
    };
    assert_eq!(code, "daemon.request");
    assert_eq!(message, "store.edited_compile: not a store error");
}

#[test]
fn X_cli_a_refusal_for_the_root_directory_names_the_project() {
    for err in [
        StoreError::EditedProjectDoesNotCompile {
            file: PathBuf::new(),
            diagnostics: vec![diagnostic()],
        },
        StoreError::BaseDoesNotCompile {
            file: PathBuf::new(),
            diagnostics: vec![diagnostic()],
        },
    ] {
        let text = err.to_string();
        assert!(text.contains("the project"), "{text}");
        assert!(!text.contains(" : "), "{text}");
    }
}

#[test]
fn X_cli_a_refused_mutation_reads_its_reason_once() {
    let lens = || muz_score::LensEditError::NodeNotFound {
        node: "pad_trk".into(),
    };
    let reason = lens().to_string();
    let err = StoreError::Param {
        file: "piece.mz".into(),
        node: "pad_trk".into(),
        param: "cutoff".into(),
        source: lens(),
    };
    let in_process = err.to_string();
    assert_eq!(in_process.matches(&reason).count(), 1, "{in_process}");
    // `{:#}` (the rebase report), `{:?}` (what `mz` prints on failure) and the daemon's
    // message all carry the reason once.
    let err = anyhow::Error::from(err);
    assert_eq!(format!("{err:#}"), in_process);
    let debug = format!("{err:?}");
    assert_eq!(debug.matches(&reason).count(), 1, "{debug}");
    let DaemonResponse::Error { message, .. } = error_response(err) else {
        panic!("not an error response");
    };
    assert_eq!(message.matches(&reason).count(), 1, "{message}");
}

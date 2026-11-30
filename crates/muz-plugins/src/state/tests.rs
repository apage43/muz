use super::*;

fn preset(component: &[u8], controller: &[u8]) -> Vec<u8> {
    let list = PRESET_HEADER + component.len() + controller.len();
    let mut bytes = b"VST3".to_vec();
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&[b'A'; 32]);
    bytes.extend_from_slice(&(list as u64).to_le_bytes());
    bytes.extend_from_slice(component);
    bytes.extend_from_slice(controller);
    bytes.extend_from_slice(b"List");
    bytes.extend_from_slice(&2_u32.to_le_bytes());
    let mut at = PRESET_HEADER;
    for (id, chunk) in [(b"Comp", component), (b"Cont", controller)] {
        bytes.extend_from_slice(id);
        bytes.extend_from_slice(&(at as u64).to_le_bytes());
        bytes.extend_from_slice(&(chunk.len() as u64).to_le_bytes());
        at += chunk.len();
    }
    bytes
}

fn chunks(bytes: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    let decoded = decode_vst3(bytes).unwrap();
    (
        decoded.component.into_owned(),
        decoded.controller.map(Cow::into_owned),
    )
}

#[test]
fn base64_decodes_both_alphabets_and_rejects_damage() {
    for (text, expected) in [
        ("", &b""[..]),
        ("Zg==", b"f"),
        ("Zm8=", b"fo"),
        ("Zm9v", b"foo"),
        ("Zm9vYmE", b"fooba"),
        ("Zm9v\nYmFy", b"foobar"),
        ("+/8=", &[0xFB, 0xFF]),
        ("-_8", &[0xFB, 0xFF]),
    ] {
        assert_eq!(decode_base64(text).as_deref(), Some(expected), "{text}");
    }
    for bad in ["Z", "Zm9v!", "Zg=a", "Zg=", "Zm9v===="] {
        assert_eq!(decode_base64(bad), None, "{bad}");
    }
}

#[test]
fn vst3_accepts_raw_framed_preset_and_wrapped_states() {
    assert_eq!(chunks(b"VstW raw"), (b"VstW raw".to_vec(), None));

    let framed = encode_frame(b"comp", b"ctl");
    assert_eq!(&framed[..8], b"MZV3\x04\0\0\0");
    assert_eq!(chunks(&framed), (b"comp".to_vec(), Some(b"ctl".to_vec())));
    assert_eq!(
        chunks(&encode_frame(b"comp", b"")),
        (b"comp".to_vec(), None)
    );

    assert_eq!(
        chunks(&preset(b"comp", b"ctl")),
        (b"comp".to_vec(), Some(b"ctl".to_vec()))
    );

    // "comp" and "ctl".
    let tagged = br#" {"format":"mz-plugin-state","component":"Y29tcA==","controller":"Y3Rs"}"#;
    assert_eq!(chunks(tagged), (b"comp".to_vec(), Some(b"ctl".to_vec())));
    let plain = br#"{"state_base64":"Y29tcA=="}"#;
    assert_eq!(chunks(plain), (b"comp".to_vec(), None));
    // A frame carried inside an envelope is unwrapped too: MZV3, 1, "a", "b".
    let nested = br#"{"state_base64":"TVpWMwEAAABhYg=="}"#;
    assert_eq!(chunks(nested), (b"a".to_vec(), Some(b"b".to_vec())));
}

#[test]
fn damaged_and_legacy_states_are_rejected() {
    let mut truncated = encode_frame(b"component", b"");
    truncated.truncate(10);
    assert_eq!(decode_vst3(&truncated), Err(HostError::StateFailed));
    let mut preset = preset(b"comp", b"ctl");
    preset.truncate(preset.len() - 1);
    assert_eq!(decode_vst3(&preset), Err(HostError::StateFailed));
    assert_eq!(decode_vst3(b"VST3"), Err(HostError::StateFailed));
    assert_eq!(
        decode_vst3(br#"{"state_base64":"***"}"#),
        Err(HostError::StateFailed)
    );
    assert_eq!(decode_vst3(b"CcnK...."), Err(HostError::LegacyPresetState));
    assert_eq!(decode_clap(b"CcnK"), Err(HostError::LegacyPresetState));
    // "CcnK" inside an envelope.
    assert_eq!(
        decode_clap(br#"{"state_base64":"Q2NuSw=="}"#),
        Err(HostError::LegacyPresetState)
    );
}

#[test]
fn clap_passes_plugin_bytes_through() {
    for raw in [
        &b"binary\0state"[..],
        b"MZV3 is opaque here",
        // A plugin's own JSON, even with look-alike keys.
        br#"{"state_base64":"Y29tcA==","preset":"Init"}"#,
        br#"{"component":"x"}"#,
        br#"{"state":"abc"}"#,
        b"{ not json",
    ] {
        assert_eq!(decode_clap(raw).unwrap().as_ref(), raw);
    }
    assert_eq!(
        decode_clap(br#"{"state_base64":"Y29tcA=="}"#)
            .unwrap()
            .as_ref(),
        b"comp"
    );
}

#[test]
fn state_files_are_read_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.state");
    std::fs::write(&path, b"bytes").unwrap();
    assert_eq!(read_state_file(&path).unwrap(), b"bytes");
    assert_eq!(
        read_state_file(&dir.path().join("missing.state")),
        Err(PluginError::StateRead {
            path: dir.path().join("missing.state"),
            kind: std::io::ErrorKind::NotFound,
        })
    );
}

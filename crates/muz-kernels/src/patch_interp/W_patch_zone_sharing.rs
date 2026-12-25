//! What a patch's sample readers share: one decode of each file, and one position for
//! readers of the same zone list at the same speed.

use super::*;
use crate::patch_jit::shared_positions;

fn reader(first_zone: u32, channel: u8, speed: u16) -> PatchOp {
    PatchOp::ZoneReader {
        state_slot: 0,
        first_zone,
        zone_count: 1,
        channel,
        speed,
    }
}

#[test]
fn W_patch_zones_of_one_file_share_its_frames() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.wav");
    crate::write_wav_stereo(&path, 48_000, &[0.5; 480], &[0.25; 480]).unwrap();
    let zone = |root_midi| SampleZoneSpec {
        path: path.to_string_lossy().into_owned(),
        root_midi,
        ..SampleZoneSpec::default()
    };
    let zones = load_zones(&PatchProgram {
        sample_zones: vec![zone(60.), zone(72.)],
        ..PatchProgram::default()
    })
    .unwrap();
    assert!(Arc::ptr_eq(&zones[0].audio, &zones[1].audio));
    // A second kernel of the patch reads the same frames.
    let again = load_zones(&PatchProgram {
        sample_zones: vec![zone(48.)],
        ..PatchProgram::default()
    })
    .unwrap();
    assert!(Arc::ptr_eq(&zones[0].audio, &again[0].audio));
}

#[test]
fn W_patch_readers_share_a_position_only_in_one_list_at_one_speed() {
    let p = PatchProgram {
        ops: vec![
            PatchOp::Const(1.),
            PatchOp::Const(1.),
            PatchOp::Const(0.5),
            PatchOp::NoteVelocity,
            reader(0, 1, 0),
            reader(0, 2, 1), // Another constant of the same value.
            reader(0, 2, 2), // Another speed.
            reader(0, 0, 3), // A signal,
            reader(0, 1, 3), // and the same signal.
            reader(1, 2, 0), // Another list,
            reader(1, 1, 1), // and the same list.
        ],
        ..PatchProgram::default()
    };
    let shared = shared_positions(&p);
    assert_eq!(shared[4], [(5, 2)]);
    assert_eq!(shared[7], [(8, 1)]);
    assert_eq!(shared[9], [(10, 1)]);
    assert_eq!(shared.iter().flatten().count(), 3);
}

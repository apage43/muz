use super::*;
use std::cell::Cell;
use std::convert::Infallible;

fn key(input_digest: u64, frames: usize) -> StemKey {
    StemKey {
        plugin_bundle_id: "test.plugin".into(),
        input_digest,
        sample_rate: 48_000,
        frames,
    }
}

/// Incompressible stems, so entry sizes are predictable.
fn noise(frames: usize, mut state: u32) -> StereoStem {
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        f32::from_bits(state)
    };
    let left = (0..frames).map(|_| next()).collect();
    (left, (0..frames).map(|_| next()).collect())
}

fn bits(stem: &StereoStem) -> (Vec<u32>, Vec<u32>) {
    let map = |c: &[f32]| c.iter().map(|s| s.to_bits()).collect();
    (map(&stem.0), map(&stem.1))
}

#[test]
fn hit_miss_and_fresh_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let cache = StemCache::new(dir.path(), 1 << 20).unwrap();
    let renders = Cell::new(0);
    let request = |fresh, seed| {
        cache
            .get_or_render(&key(1, 100), fresh, || {
                renders.set(renders.get() + 1);
                Ok::<_, Infallible>(noise(100, seed))
            })
            .unwrap()
    };
    let first = request(false, 1);
    assert!(!first.cache_hit && first.stored);
    let hit = request(false, 2);
    assert!(hit.cache_hit);
    assert_eq!(bits(&hit.stem), bits(&noise(100, 1)));
    assert_eq!(renders.get(), 1);

    let fresh = request(true, 3);
    assert!(!fresh.cache_hit && fresh.stored);
    assert_eq!(renders.get(), 2);
    assert_eq!(bits(&request(false, 4).stem), bits(&noise(100, 3)));
    assert_eq!(renders.get(), 2);

    // Entries persist across instances.
    let reopened = StemCache::new(dir.path(), 1 << 20).unwrap();
    assert!(reopened.get(&key(1, 100)).unwrap().is_some());
}

#[test]
fn key_covers_every_field() {
    let base = key(1, 8);
    let mut others = [key(2, 8), key(1, 9), base.clone(), base.clone()];
    others[2].sample_rate = 44_100;
    others[3].plugin_bundle_id.push('x');
    assert!(others.iter().all(|k| k.digest() != base.digest()));
}

#[test]
fn evicts_least_recently_used_beyond_budget() {
    let dir = tempfile::tempdir().unwrap();
    // Each entry is about 8 KiB plus metadata; three do not fit.
    let cache = StemCache::new(dir.path(), 20_000).unwrap();
    let put = |digest| {
        cache
            .put(&key(digest, 1000), &noise(1000, digest as u32 + 1))
            .unwrap()
    };
    assert!(put(1) && put(2));
    // Reading 1 makes 2 the oldest.
    assert!(cache.get(&key(1, 1000)).unwrap().is_some());
    assert!(put(3));
    assert!(cache.get(&key(2, 1000)).unwrap().is_none());
    assert!(cache.get(&key(1, 1000)).unwrap().is_some());
    assert!(cache.get(&key(3, 1000)).unwrap().is_some());
    assert!(cache.total_bytes().unwrap() <= 20_000);

    // An entry larger than the budget is returned but not stored, and leaves
    // other entries alone.
    let huge = cache
        .get_or_render(&key(4, 10_000), false, || {
            Ok::<_, Infallible>(noise(10_000, 4))
        })
        .unwrap();
    assert!(!huge.stored && huge.store_error.is_none());
    assert_eq!(huge.stem.0.len(), 10_000);
    assert!(cache.get(&key(3, 1000)).unwrap().is_some());

    // Reopening with a smaller budget trims immediately.
    let small = StemCache::new(dir.path(), 10_000).unwrap();
    assert!(small.get(&key(1, 1000)).unwrap().is_none());
    assert!(small.get(&key(3, 1000)).unwrap().is_some());
}

#[test]
fn render_failures_and_bad_shapes_leave_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    let cache = StemCache::new(dir.path(), 1 << 20).unwrap();
    cache.put(&key(1, 4), &noise(4, 1)).unwrap();
    assert!(matches!(
        cache.get_or_render(&key(1, 4), true, || Err("boom")),
        Err(StemCacheError::Render("boom"))
    ));
    assert!(matches!(
        cache.get_or_render(&key(1, 4), true, || Ok::<_, Infallible>(noise(3, 1))),
        Err(StemCacheError::FrameMismatch { expected: 4, .. })
    ));
    assert!(cache.get(&key(1, 4)).unwrap().is_some());
}

#[test]
fn container_is_bit_exact_and_compact() {
    let frames = BLOCK_FRAMES * 2 + 3;
    let mut smooth = noise(frames, 7);
    for (i, sample) in smooth.0.iter_mut().enumerate() {
        *sample = (i as f32 * 0.001).sin() * 0.5;
    }
    smooth.1.fill(0.0);
    // Special values must survive untouched.
    smooth.0[..4].copy_from_slice(&[-0.0, f32::NAN, f32::INFINITY, f32::MIN_POSITIVE / 2.0]);
    for stem in [smooth.clone(), noise(frames, 9), (vec![], vec![])] {
        let encoded = encode(&stem, 48_000);
        let decoded = decode(&encoded, 48_000, stem.0.len()).unwrap();
        assert_eq!(bits(&decoded), bits(&stem));
    }
    let encoded = encode(&smooth, 48_000);
    assert!(encoded.len() < frames * 5, "{}", encoded.len());
    assert!(decode(&encoded, 44_100, frames).is_none());
    assert!(decode(&encoded, 48_000, frames + 1).is_none());
    assert!(decode(&encoded[..encoded.len() - 1], 48_000, frames).is_none());
    // A hostile frame count cannot force a huge allocation.
    let mut header = MAGIC.to_vec();
    header.extend_from_slice(&48_000_u32.to_le_bytes());
    header.extend_from_slice(&u64::MAX.to_le_bytes());
    assert!(decode(&header, 48_000, usize::MAX).is_none());
}

#[test]
fn bit_flip_inside_an_intact_container_forces_an_exact_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let cache = StemCache::new(dir.path(), 1 << 20).unwrap();
    let input = key(91, 64);
    let original = noise(64, 19);
    assert!(cache.put(&input, &original).unwrap());
    let path = dir.path().join(format!("{}.mzstem", input.digest()));
    let mut damaged = std::fs::read(&path).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    std::fs::write(path, damaged).unwrap();
    let rebuilt = cache
        .get_or_render(&input, false, || Ok::<_, Infallible>(original.clone()))
        .unwrap();
    assert!(!rebuilt.cache_hit && rebuilt.stored);
    assert_eq!(bits(&cache.get(&input).unwrap().unwrap()), bits(&original));
}

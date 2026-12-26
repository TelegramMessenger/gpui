use std::{cell::Cell, convert::Infallible};

use super::EffectFormat::*;
use super::pool::CROWDED_WINDOW;
use super::*;

type TestPool = EffectTexturePool<EffectTexture, u32>;

fn tex(size: [u32; 2], format: EffectFormat, mip_levels: u32) -> EffectTexture {
    EffectTexture {
        size,
        format,
        mip_levels,
    }
}

fn square(side: u32) -> EffectTexture {
    tex([side, side], Rgba8Unorm, 1)
}

fn next_id(id: &mut u32) -> Result<u32, Infallible> {
    *id += 1;
    Ok(*id)
}

fn run_one(pool: &mut TestPool, idle: u64, key: EffectTexture, id: &mut u32) -> u32 {
    pool.begin_frame(idle);
    pool.begin_run();
    let value = pool.acquire(key, || {}, || next_id(id)).unwrap();
    pool.end_run();
    value
}

fn draw_chain(count: usize) -> BackdropEffect {
    let mut effect = test_effects::inversion([0., 0., 64., 64.], [64, 64]);
    let mut draw = effect.steps.pop().unwrap();
    for index in 0..count {
        effect.textures.push(square(64));
        let mut offscreen = draw.clone();
        if let EffectStep::Draw { target, area, .. } = &mut offscreen {
            *target = EffectTarget::Texture { index, mip: 0 };
            *area = None;
        }
        effect.steps.push(offscreen);
        if let EffectStep::Draw { bindings, .. } = &mut draw {
            bindings[1] = EffectBinding::Texture(index);
        }
    }
    effect.steps.push(draw);
    effect
}

#[test]
fn effect_pool_aliases_only_cleared_non_overlapping_slots() {
    let effect = draw_chain(6);
    let mut pool = TestPool::default();
    let mut id = 0;
    pool.begin_frame(2);
    pool.begin_run();
    let slots = pool
        .allocate_slots(&effect.textures, &effect.steps, || {}, |_| next_id(&mut id))
        .unwrap();
    assert_eq!(slots, [1, 2, 1, 2, 1, 2]);
    assert_eq!(pool.len(), 2);
    pool.end_run();

    let mut restricted = draw_chain(5);
    if let EffectStep::Draw { area, .. } = &mut restricted.steps[2] {
        *area = Some(restricted.bounds);
    }
    restricted.textures[3].mip_levels = 2;
    let rot = test_effects::channel_rotation([0., 0., 64., 64.], [64, 64]);
    let mut compute = rot.steps.into_iter().next().unwrap();
    if let EffectStep::Compute { target, .. } = &mut compute {
        *target = EffectTarget::Texture { index: 4, mip: 0 };
    }
    restricted.steps[4] = compute;
    let mut restricted_pool = TestPool::default();
    let mut restricted_id = 0;
    restricted_pool.begin_frame(2);
    restricted_pool.begin_run();
    let restricted_slots = restricted_pool
        .allocate_slots(
            &restricted.textures,
            &restricted.steps,
            || {},
            |_| next_id(&mut restricted_id),
        )
        .unwrap();
    assert_eq!(restricted_slots, [1, 2, 3, 4, 5]);
    assert_eq!(restricted_pool.len(), 5);
}

#[test]
fn effect_pool_trims_before_allocating_and_protects_previous_frame() {
    let mut pool = TestPool::default();
    let [a, b, c] = [32, 48, 64].map(square);
    let budget = b.byte_size() + c.byte_size();
    pool.bytes_limit = budget;

    let mut id = 0;
    run_one(&mut pool, 2, a, &mut id);
    run_one(&mut pool, 2, b, &mut id);
    let order = Cell::new(0u8);
    pool.begin_frame(2);
    pool.begin_run();
    let on_evict = || order.set(1);
    let create = || {
        assert_eq!(order.replace(2), 1);
        next_id(&mut id)
    };
    pool.acquire(c, on_evict, create).unwrap();
    pool.end_run();

    assert_eq!(order.get(), 2);
    assert!(pool.peak_bytes() <= budget);
    let keys: Vec<_> = pool.iter().map(|entry| entry.key).collect();
    assert!(keys.len() == 2 && keys.contains(&b) && keys.contains(&c));

    // A texture of the previous frame stays even above the limit.
    pool.bytes_limit = c.byte_size();
    assert!(!pool.end_run());
    assert!(pool.trim_unprotected());
    assert_eq!(pool.len(), 1);
}

#[test]
fn effect_pool_crowded_guard_stops_thrashing_and_returns_to_base_budget() {
    let mut pool = TestPool::default();
    let large = [1800, 1900, 2000].map(square);
    let mut id = 0;
    let mut rounds = Vec::new();
    for _ in 0..5 {
        for key in large {
            run_one(&mut pool, 64, key, &mut id);
        }
        let mut ids: Vec<_> = pool.iter().map(|entry| entry.texture).collect();
        ids.sort_unstable();
        rounds.push(ids);
    }
    assert_eq!((rounds[4].len(), id), (3, 4));
    assert!(rounds[2..].iter().all(|ids| *ids == rounds[2]));

    let small = square(64);
    for _ in 0..=CROWDED_WINDOW {
        run_one(&mut pool, 128, small, &mut id);
    }
    assert!(pool.bytes() <= EFFECT_POOL_BYTES);

    pool.bytes_limit = small.byte_size();
    pool.begin_frame(2);
    pool.begin_run();
    pool.acquire(small, || {}, || next_id(&mut id)).unwrap();
    pool.acquire(small, || {}, || next_id(&mut id)).unwrap();
    pool.end_run();
    assert_eq!(pool.len(), 2);
    pool.begin_frame(2);
    assert!(pool.trim_unprotected());
    assert_eq!(pool.len(), 1);
}

#[test]
fn effect_pool_idle_eviction_release_unused_and_scopes() {
    let mut pool = TestPool::default();
    let [a, b, c] = [32, 64, 96].map(square);
    let mut id = 0;

    pool.begin_frame(2);
    pool.begin_run();
    assert_eq!(pool.acquire(a, || {}, || next_id(&mut id)).unwrap(), 1);
    let scope = pool.push_scope();
    let failed = pool.allocate_slots(
        &[b, c],
        &[],
        || {},
        |desc| {
            if desc == c {
                Err("oom")
            } else {
                Ok(next_id(&mut id).unwrap())
            }
        },
    );
    assert!(failed.is_err());
    pool.pop_scope(scope);
    assert!(pool.iter().find(|e| e.key == a).unwrap().is_in_use());
    assert!(!pool.iter().find(|e| e.key == b).unwrap().is_in_use());
    pool.end_run();

    assert_eq!(run_one(&mut pool, 2, a, &mut id), 1);
    assert!(pool.release_unused());
    assert_eq!(pool.len(), 1);
    assert!(!pool.begin_frame(2));
    assert!(!pool.begin_frame(2));
    assert!(pool.begin_frame(2));
    assert!(pool.is_empty());
}

#[test]
fn effect_groups_splits_only_interfering_items() {
    assert_eq!(effect_groups::<i32>(&[], |_, _| true).count(), 0);
    let items = [(0, 10), (20, 30), (5, 15), (40, 50), (10, 25)];
    let overlaps = |a: &(i32, i32), b: &(i32, i32)| a.0 < b.1 && b.0 < a.1;
    let groups: Vec<_> = effect_groups(&items, overlaps).collect();
    let expected: &[&[_]] = &[&items[0..2], &items[2..4], &items[4..5]];
    assert_eq!(groups, expected);
    let ordered = [3, 2, 1, 2];
    let split: Vec<_> = effect_groups(&ordered, |later, earlier| later > earlier).collect();
    assert_eq!(split, vec![&[3, 2, 1][..], &[2][..]]);
}

#[test]
fn effect_image_cache_prunes_dropped_owners_and_resolves_targets() {
    let mut cache = EffectImageCache::default();
    let kept = test_effects::kept_image([16, 16]);
    let other = test_effects::green_image();
    cache.insert(&kept, 10u32);
    cache.insert(&other, 20u32);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.get(&kept), Some(&10));
    assert!(cache.contains(&other));

    let keep_effect = test_effects::keep(kept.clone());
    assert_eq!(
        cache
            .offscreen_target(&keep_effect.steps[0], &[1, 2], Some(&3), |v| v)
            .unwrap(),
        (&10, 0)
    );
    assert_eq!(
        effect_compute_target(
            EffectTarget::Texture { index: 1, mip: 2 },
            &[1, 2],
            Some(&3)
        )
        .unwrap(),
        (&2, 2)
    );
    assert_eq!(
        effect_compute_target(EffectTarget::Image, &[1, 2], Some(&3)).unwrap(),
        (&3, 0)
    );
    assert!(effect_compute_target(EffectTarget::Frame, &[1, 2], Some(&3)).is_err());

    drop(other);
    assert!(cache.prune());
    assert_eq!(cache.len(), 1);
    assert!(!cache.prune());
    assert!(cache.retain(|value| {
        *value += 1;
        false
    }));
    assert!(cache.is_empty());
}

#[test]
fn effect_validation_and_target_scissor_cover_all_targets() {
    assert_eq!(square(4).validate_pixels(&[0u8; 64]).unwrap(), 16);
    assert!(square(4).validate_pixels(&[0u8; 63]).is_err());
    assert!(square(0).validate_pixels(&[]).is_err());

    let textures = [tex([8, 8], Rgba8Unorm, 2), tex([8, 8], R8Unorm, 1)];
    assert_eq!(
        EffectTexture::level_format(&textures, 0, 1).unwrap(),
        Rgba8Unorm
    );
    assert!(EffectTexture::level_format(&textures, 0, 2).is_err());
    assert!(EffectTexture::level_format(&textures, 2, 0).is_err());

    let frame_effect = test_effects::inversion([0., 0., 8., 8.], [8, 8]);
    assert!(EffectImage::validate_steps(&frame_effect.steps).is_err());
    assert_eq!(
        frame_effect.steps[0].validate_target(&[], None).unwrap(),
        None
    );

    let mut no_area = frame_effect.steps[0].clone();
    if let EffectStep::Draw { area, .. } = &mut no_area {
        *area = None;
    }
    assert!(no_area.validate_target(&[], None).is_err());

    let mut r8_draw = frame_effect.steps[0].clone();
    if let EffectStep::Draw { target, .. } = &mut r8_draw {
        *target = EffectTarget::Texture { index: 1, mip: 0 };
    }
    assert!(r8_draw.validate_target(&textures, None).is_err());

    let mut img_draw = frame_effect.steps[0].clone();
    if let EffectStep::Draw { target, .. } = &mut img_draw {
        *target = EffectTarget::Image;
    }
    assert!(img_draw.validate_target(&[], None).is_err());
    assert!(
        img_draw
            .validate_target(&[], Some(tex([8, 8], Rgba8Unorm, 2)))
            .is_err()
    );
    assert_eq!(
        img_draw.validate_target(&[], Some(square(8))).unwrap(),
        Some(Rgba8Unorm)
    );

    let mut compute = test_effects::channel_rotation([0., 0., 8., 8.], [8, 8])
        .steps
        .remove(0);
    if let EffectStep::Compute { target, .. } = &mut compute {
        *target = EffectTarget::Frame;
    }
    assert!(compute.validate_target(&textures, None).is_err());

    assert_eq!(
        effect_target_scissor(None, [16, 8], 1),
        ([8, 4], Some([0, 0, 8, 4]))
    );
    assert_eq!(
        effect_target_scissor(Some(frame_effect.bounds), [16, 8], 2),
        ([4, 2], Some([0, 0, 4, 2]))
    );
}

use super::*;
use std::ops::Range;

type Item = (Bounds<ScaledPixels>, PrimitiveKind, PrimitiveKind);

/// Moves, adds, removes, swaps or replaces a few items or many.
fn change_frame(items: &mut Vec<Item>, others: &[Item], rng: &mut impl Rng) {
    let start = rng.random_range(0..=items.len());
    let max_count = [1, 4, 40, 200][rng.random_range(0..4)];
    let end = (start + rng.random_range(1..=max_count)).min(items.len());
    let first_other = rng.random_range(0..others.len() - max_count);
    let others = &others[first_other..first_other + rng.random_range(1..=max_count)];
    match rng.random_range(0..6) {
        0 => {
            items.drain(start..end);
        }
        1 => {
            items.splice(start..start, others.iter().copied());
        }
        2 => {
            items.splice(start..end, others.iter().copied());
        }
        3 => {
            let (x, y) = (rng.random_range(-9..=9), rng.random_range(-9..=9));
            for (bounds, ..) in &mut items[start..end] {
                bounds.origin.x += ScaledPixels(x as f32);
                bounds.origin.y += ScaledPixels(y as f32);
            }
        }
        4 => items[start..end].reverse(),
        _ => {
            for (item, other) in items[start..end].iter_mut().zip(others) {
                (item.1, item.2) = (other.1, other.2);
            }
        }
    }
}

#[test]
fn orderings_kept_from_the_last_frame_match_the_oracle() {
    for seed in 21..29 {
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
        for mode in KIND_MODES {
            let mut others = Vec::new();
            for scenario in [
                overlap_scenario(&mut rng),
                clusters_scenario(&mut rng),
                grid_scenario(&mut rng),
            ] {
                others.extend(with_kinds(&scenario, mode, &mut rng));
            }
            let start = rng.random_range(0..others.len() - 400);
            let mut items = others[start..start + rng.random_range(1..400)].to_vec();
            let mut tree = BoundsTree::default();
            for frame in 0..24 {
                tree.clear();
                let label = format!("{mode:?} seed {seed} frame {frame}");
                assert_matches_oracle(&mut tree, &items, &label);
                for _ in 0..rng.random_range(0..4) {
                    change_frame(&mut items, &others, &mut rng);
                }
            }
        }
    }
}

#[test]
fn only_bounds_that_touch_a_change_are_searched() {
    let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
    // Two backgrounds and rows of separate bounds, each with a smaller one on top.
    let cell = |index: usize| {
        let (x, y) = ((index % 10) as f32 * 20.0, (index / 10) as f32 * 20.0);
        [bounds(x, y, 10.0, 10.0), bounds(x + 2.0, y + 2.0, 5.0, 5.0)]
    };
    let backgrounds = [-20.0, -10.0].map(|start| bounds(start, start, 1_000.0, 1_000.0));
    let cells = |range: Range<usize>| range.flat_map(cell).collect::<Vec<_>>();
    // The places of the bounds that the frame searched for.
    let searched = |tree: &mut BoundsTree, items: &[Bounds<ScaledPixels>]| -> Vec<usize> {
        tree.clear();
        for background in backgrounds {
            tree.insert(background, quad, shadow);
        }
        let mut searched = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let before = (tree.history.scanned, tree.history.indexed);
            tree.insert(*item, quad, shadow);
            if (tree.history.scanned, tree.history.indexed) != before {
                searched.push(index);
            }
        }
        searched
    };

    let mut tree = BoundsTree::default();
    let first = cells(0..100);
    assert_eq!(searched(&mut tree, &first).len(), first.len());
    assert!(searched(&mut tree, &first).is_empty());

    // The bounds that was replaced, and the one on top of it.
    let mut replaced = first.clone();
    replaced[60].origin.x += ScaledPixels(1.0);
    assert_eq!(searched(&mut tree, &replaced), [60, 61]);
    assert_eq!(tree.history.indexed, 1);
    assert_eq!(searched(&mut tree, &first), [60, 61]);

    // Two that were removed, then added again.
    let mut removed = first.clone();
    removed.drain(60..62);
    assert!(searched(&mut tree, &removed).is_empty());
    assert_eq!(searched(&mut tree, &first), [60, 61]);

    // Something below the last two rows.
    let mut covered = first.clone();
    covered.insert(120, bounds(-5.0, 165.0, 220.0, 40.0));
    let last_rows = 161..=200;
    assert_eq!(
        searched(&mut tree, &covered),
        std::iter::once(120).chain(last_rows).collect::<Vec<_>>()
    );

    // Seven rows that moved, with one bounds less. The first bounds after them is searched
    // too, because not every one is looked for by then. Still, it didn't change.
    let mut scrolled = first.clone();
    for item in &mut scrolled[20..160] {
        item.origin.y += ScaledPixels(1.0);
    }
    scrolled.remove(159);
    searched(&mut tree, &first);
    assert_eq!(
        searched(&mut tree, &scrolled),
        (20..160).collect::<Vec<_>>()
    );
    // The index took over before these searches had to look at too much.
    assert!(tree.history.scanned <= 9 * scrolled.len());

    // Nothing is where it was, so the frame soon stops looking for the rest.
    let mut moved = first;
    for item in &mut moved {
        item.origin.x += ScaledPixels(1.0);
    }
    assert_eq!(searched(&mut tree, &moved).len(), moved.len());
    assert!(tree.history.last_frame.is_empty());
}

#[test]
fn history_of_a_large_frame_is_released() {
    let quad = PrimitiveKind::Quad;
    let shadow = PrimitiveKind::Shadow;
    let mut tree = BoundsTree::default();
    for count in [2_000, 100, 100] {
        tree.clear();
        for index in 0..count {
            tree.insert(bounds(index as f32 * 20.0, 0.0, 10.0, 10.0), quad, shadow);
        }
    }
    let history = &tree.history;
    assert!(history.last_frame.capacity() + history.this_frame.capacity() < 1_000);
}

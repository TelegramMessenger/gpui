#![cfg(feature = "bench-support")]

use std::sync::atomic::{AtomicUsize, Ordering};

static GROUP_CALLS: AtomicUsize = AtomicUsize::new(0);
static CRITERION_CALLS: AtomicUsize = AtomicUsize::new(0);

fn group() -> [usize; 0] {
    GROUP_CALLS.fetch_add(1, Ordering::Relaxed);
    []
}

fn criterion() -> [usize; 0] {
    CRITERION_CALLS.fetch_add(1, Ordering::Relaxed);
    []
}

#[gpui::bench(inputs = group(), sample_size = 10)]
fn inputs_call_group_fn(_input: &usize, _cx: &mut gpui::BenchAppContext) {}

#[gpui::bench(inputs = criterion())]
fn inputs_call_criterion_fn(_input: &usize, _cx: &mut gpui::BenchAppContext) {}

gpui::bench_group!(benches, inputs_call_group_fn, inputs_call_criterion_fn);

#[test]
fn bench_inputs_can_call_group_and_criterion() {
    let _: fn() = benches;

    let mut criterion = criterion::Criterion::default()
        .with_measurement(gpui::BenchMeasurement::new(
            criterion::measurement::WallTime,
        ))
        .without_plots();

    inputs_call_group_fn(&mut criterion);
    inputs_call_criterion_fn(&mut criterion);

    assert_eq!(GROUP_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(CRITERION_CALLS.load(Ordering::Relaxed), 1);
}

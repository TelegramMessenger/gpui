use std::{hint::black_box, time::Duration};

use bench_metrics::MetricReport;
use criterion::{BenchmarkId, Criterion};
use gpui::{BenchMeasurement, ListAlignment, ListState, px};

fn replace_message(criterion: &mut Criterion<BenchMeasurement>) {
    // Isolate AgentPanel::stream_word's list update from text shaping and painting.
    let mut group = criterion.benchmark_group("ListReplaceMessage");
    for count in [1, 24, 100_000] {
        for (case, index) in [("last", count - 1), ("middle", count / 2)] {
            if case == "middle" && count == 1 {
                continue;
            }
            let state = ListState::new(count, ListAlignment::Bottom, px(512.));
            let report = MetricReport::new();
            group.bench_function(BenchmarkId::new(case, count), |bencher| {
                report.iter(bencher, || {
                    state.splice(black_box(index..index + 1), 1);
                    black_box(&state);
                });
            });
            assert_eq!(state.item_count(), count);
            report.print("  ");
        }
    }
    group.finish();
}

fn reset_history(criterion: &mut Criterion<BenchMeasurement>) {
    let mut group = criterion.benchmark_group("ListResetHistory");
    for count in [24, 10_000, 100_000] {
        let state = ListState::new(count, ListAlignment::Bottom, px(512.));
        let report = MetricReport::new();
        group.bench_function(BenchmarkId::from_parameter(count), |bencher| {
            report.iter(bencher, || {
                state.reset_with_uniform_height(black_box(count), px(24.));
                state.splice(0..0, 24);
                black_box(&state);
            });
        });
        assert_eq!(state.item_count(), count + 24);
        report.print("  ");
    }
    group.finish();
}

gpui::bench_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .without_plots();
    targets = replace_message, reset_history
}
gpui::bench_main!(benches);

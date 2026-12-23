use std::{hint::black_box, time::Duration};

use bench_metrics::MetricReport;
use criterion::{BenchmarkId, Criterion};
use gpui::{
    BenchAppContext, BenchMeasurement, Context, IntoElement, ListAlignment, ListState,
    ParentElement as _, Render, Styled as _, Window, div, list, px, size,
};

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

struct MessageList(ListState);

impl Render for MessageList {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        list(self.0.clone(), |index, _, _| {
            div()
                .p_2()
                .child(format!("{index}: "))
                .child("The quick brown fox jumps over the lazy dog. ".repeat(index % 5 + 1))
                .into_any_element()
        })
        .size_full()
    }
}

#[gpui::bench(inputs = [1_000usize, 100_000], input_name = "rows", group = "ListResize")]
fn resize(count: &usize, cx: &mut BenchAppContext) {
    let mut window = cx.add_empty_window();
    let state = ListState::new(*count, ListAlignment::Top, px(512.));
    window.update(|window, cx| window.replace_root(cx, |_, _| MessageList(state.clone())));
    window.simulate_resize(size(px(800.), px(800.)));
    cx.run_until_idle();

    let mut step = 0;
    window.bench_window(|window| {
        step = (step + 1) % 100;
        window.simulate_resize(size(px(800. + step as f32), px(800.)));
    });
    assert_eq!(state.item_count(), *count);
    assert!(state.bounds_for_item(0).is_some());
}

gpui::bench_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .without_plots();
    targets = replace_message, resize
}
gpui::bench_main!(benches);

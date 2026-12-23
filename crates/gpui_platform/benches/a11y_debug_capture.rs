use std::time::Duration;

use gpui::{
    BenchAppContext, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Role, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px, size,
};

const ROWS: usize = 4_096;
const INSERTED_ROWS: usize = 16;
const DETAIL: &str = concat!(
    "accessible chat row text with enough detail to represent the message ",
    "content exposed to assistive technology in a dense desktop window"
);

struct AccessibilityRow {
    label: SharedString,
    description: SharedString,
}

struct AccessibilityRows {
    rows: Vec<AccessibilityRow>,
    visible_rows: usize,
    renders: usize,
}

impl Render for AccessibilityRows {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        div()
            .size_full()
            .children(
                self.rows[..self.visible_rows]
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        div()
                            .id(("row", index))
                            .role(Role::Button)
                            .aria_label(row.label.clone())
                            .aria_description(row.description.clone())
                            .size(px(1.))
                    }),
            )
    }
}

#[gpui::bench(fps = 120)]
fn accessibility_tree_frame(cx: &mut BenchAppContext) {
    bench_accessibility_tree(cx, 0);
}

#[gpui::bench(fps = 120)]
fn accessibility_tree_insert_remove(cx: &mut BenchAppContext) {
    bench_accessibility_tree(cx, INSERTED_ROWS);
}

fn bench_accessibility_tree(cx: &mut BenchAppContext, inserted_rows: usize) {
    assert!(
        !cfg!(debug_assertions),
        "run this benchmark with cargo bench"
    );

    let rows = (0..ROWS + inserted_rows)
        .map(|index| AccessibilityRow {
            label: format!("row {index} {DETAIL}").into(),
            description: format!("description for row {index} {DETAIL}").into(),
        })
        .collect();
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(640.), px(480.)));
    let view = window.update(|window, cx| {
        window.replace_root(cx, |_, _| AccessibilityRows {
            rows,
            visible_rows: ROWS,
            renders: 0,
        })
    });
    window.simulate_accessibility_activation();
    cx.run_until_idle();
    assert!(window.update(|window, _| window.is_a11y_active()));
    let (initial_updates, initial_nodes) = window.a11y_tree_update_stats();
    assert!(initial_nodes > ROWS);

    cx.bench_renderer(view.clone(), |view, _, cx| {
        view.visible_rows = if view.visible_rows == ROWS {
            ROWS + inserted_rows
        } else {
            ROWS
        };
        cx.notify();
    });

    let (renders, visible_rows) = window.update(|_, cx| {
        let view = view.read(cx);
        (view.renders, view.visible_rows)
    });
    assert!(renders > 0);
    let (updates, last_nodes) = window.a11y_tree_update_stats();
    assert!(updates > initial_updates);
    assert_eq!(last_nodes, initial_nodes + (visible_rows - ROWS));
}

gpui::bench_group! {
    name = benches;
    config = criterion::Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(200))
        .measurement_time(Duration::from_secs(1))
        .without_plots();
    targets = accessibility_tree_frame, accessibility_tree_insert_remove
}
gpui::bench_main!(benches);

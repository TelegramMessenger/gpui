use std::time::Duration;

use gpui::{
    BenchAppContext, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Role, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px, size,
};

const ROWS: usize = 4_096;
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
    renders: usize,
}

impl Render for AccessibilityRows {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        div()
            .size_full()
            .children(self.rows.iter().enumerate().map(|(index, row)| {
                div()
                    .id(("row", index))
                    .role(Role::Button)
                    .aria_label(row.label.clone())
                    .aria_description(row.description.clone())
                    .size(px(1.))
            }))
    }
}

#[gpui::bench(fps = 120)]
fn accessibility_tree_frame(cx: &mut BenchAppContext) {
    assert!(!cfg!(debug_assertions), "use --profile release-fast");

    let rows = (0..ROWS)
        .map(|index| AccessibilityRow {
            label: format!("row {index} {DETAIL}").into(),
            description: format!("description for row {index} {DETAIL}").into(),
        })
        .collect();
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(640.), px(480.)));
    let view = window.update(|window, cx| {
        window.replace_root(cx, |_, _| AccessibilityRows { rows, renders: 0 })
    });
    window.simulate_accessibility_activation();
    cx.run_until_idle();
    assert!(window.update(|window, _| window.is_a11y_active()));

    cx.bench_renderer(view.clone(), |_, _, cx| cx.notify());

    assert!(window.update(|_, cx| view.read(cx).renders) > 0);
    let (updates, last_nodes) = window.a11y_tree_update_stats();
    assert!(updates > 0);
    assert!(last_nodes > ROWS);
}

gpui::bench_group! {
    name = benches;
    config = criterion::Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(200))
        .measurement_time(Duration::from_secs(1))
        .without_plots();
    targets = accessibility_tree_frame
}
gpui::bench_main!(benches);

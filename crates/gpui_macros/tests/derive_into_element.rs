use gpui::{App, IntoElement, ParentElement, RenderOnce, Window, div};

#[derive(IntoElement)]
struct Wrapper<T> {
    child: T,
}

impl<T: IntoElement + 'static> RenderOnce for Wrapper<T> {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div().child(self.child)
    }
}

#[test]
fn derive_into_element_supports_generic_impl_bounds() {
    let _ = div().child(Wrapper { child: "hello" });
}

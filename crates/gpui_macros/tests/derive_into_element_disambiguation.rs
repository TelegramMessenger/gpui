use std::cell::Cell;
use std::rc::Rc;

use gpui::{App, Empty, IntoElement, ParentElement, RenderOnce, Window, div};

#[derive(IntoElement)]
struct InherentMismatch;

impl InherentMismatch {
    fn into_element(self) -> u32 {
        42
    }
}

impl RenderOnce for InherentMismatch {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        Empty
    }
}

#[derive(IntoElement)]
struct InherentElement {
    inherent_called: Rc<Cell<bool>>,
}

impl InherentElement {
    fn into_element(self) -> Empty {
        self.inherent_called.set(true);
        Empty
    }
}

impl RenderOnce for InherentElement {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        Empty
    }
}

trait OtherIntoElement {
    fn into_element(self) -> u32;
}

#[derive(IntoElement)]
struct TraitCollision;

impl OtherIntoElement for TraitCollision {
    fn into_element(self) -> u32 {
        7
    }
}

impl RenderOnce for TraitCollision {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        Empty
    }
}

#[test]
fn derive_into_element_disambiguates_into_element_calls() {
    assert_eq!(InherentMismatch.into_element(), 42);
    let _ = div().child(InherentMismatch);

    let inherent_called = Rc::new(Cell::new(false));
    let _ = IntoElement::into_any_element(InherentElement {
        inherent_called: inherent_called.clone(),
    });
    assert!(
        !inherent_called.get(),
        "IntoElement::into_any_element called the inherent into_element method"
    );
    let _ = InherentElement {
        inherent_called: inherent_called.clone(),
    }
    .into_element();
    assert!(inherent_called.get());

    assert_eq!(OtherIntoElement::into_element(TraitCollision), 7);
    let _ = div().child(TraitCollision);
}

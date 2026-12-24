use crate::{
    self as gpui, Context, ImageSource, InteractiveElement as _, IntoElement, LOADING_DELAY,
    ParentElement as _, Render, Styled as _, StyledImage as _, StyledText, TestAppContext,
    TextLayout, Window, div, img, point, px, size,
};
use std::{cell::RefCell, rc::Rc, sync::Arc};

#[gpui::test]
fn fallback_uses_the_text_style_of_the_image(cx: &mut TestAppContext) {
    let layout = Rc::new(RefCell::new(None));
    let broken = ImageSource::Custom(Arc::new(|_, _| {
        Some(Err(crate::ImageCacheError::Other(Arc::new(
            anyhow::anyhow!("no image"),
        ))))
    }));
    cx.add_empty_window()
        .draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let layout = layout.clone();
            div().child(img(broken).line_height(px(40.)).with_fallback(move || {
                let text = StyledText::new("No image");
                layout.replace(Some(text.layout().clone()));
                crate::IntoElement::into_any_element(text)
            }))
        });
    let layout = layout.take().expect("the fallback should be shown");
    assert_eq!(layout.line_height(), px(40.));
}

#[gpui::test]
fn loading_element_uses_the_text_style_of_the_image(cx: &mut TestAppContext) {
    struct Loading {
        id: Option<&'static str>,
        layout: Rc<RefCell<Option<TextLayout>>>,
    }

    impl Render for Loading {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let layout = self.layout.clone();
            let image = img(ImageSource::Custom(Arc::new(|_, _| None)))
                .line_height(px(40.))
                .with_loading(move || {
                    let text = StyledText::new("Loading");
                    layout.replace(Some(text.layout().clone()));
                    text.into_any_element()
                });
            div().child(match self.id {
                Some(id) => image.id(id).into_any_element(),
                None => image.into_any_element(),
            })
        }
    }

    for id in [None, Some("image")] {
        let layout = Rc::new(RefCell::new(None));
        let (_, cx) = &mut cx.add_window_view(|_, _| Loading {
            id,
            layout: layout.clone(),
        });
        // An image with an ID shows its loading element after a delay.
        cx.advance_clock(LOADING_DELAY);
        cx.run_until_parked_with_frame();
        let layout = layout.take().expect("the loading element should be shown");
        assert_eq!(layout.line_height(), px(40.), "{id:?}");
    }
}

use crate::{
    self as gpui, ImageSource, ParentElement as _, Styled as _, StyledImage as _, StyledText,
    TestAppContext, div, img, point, px, size,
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

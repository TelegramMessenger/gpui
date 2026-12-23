use std::sync::{Arc, LazyLock};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The fallback fonts that can be configured for a given font.
/// Fallback fonts family names are stored here.
#[derive(Default, Clone, Eq, PartialEq, Hash, Debug, Deserialize, Serialize, JsonSchema)]
pub struct FontFallbacks(pub Arc<Vec<String>>);

impl FontFallbacks {
    /// Get the fallback fonts family names
    #[inline]
    pub fn fallback_list(&self) -> &[String] {
        self.0.as_slice()
    }

    /// Create a font fallback from a list of strings
    pub fn from_fonts(fonts: Vec<String>) -> Self {
        FontFallbacks(Arc::new(fonts))
    }

    #[inline]
    pub(crate) fn shared_empty() -> Self {
        static EMPTY: LazyLock<Arc<Vec<String>>> = LazyLock::new(|| Arc::new(Vec::new()));
        FontFallbacks(Arc::clone(&EMPTY))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StyleRefinement, Styled as _, TextStyle, font};

    #[test]
    fn styled_font_shares_empty_fallbacks_and_text_style_filters_empty() {
        let first = StyleRefinement::default().font(font("IBM Plex Sans"));
        let second = StyleRefinement::default().font(font("Lilex"));

        let first_fb = first
            .text
            .font_fallbacks
            .as_ref()
            .expect("Styled::font should set empty fallbacks to override inherited fallbacks");
        let second_fb = second
            .text
            .font_fallbacks
            .as_ref()
            .expect("Styled::font should set empty fallbacks to override inherited fallbacks");

        assert!(Arc::ptr_eq(&first_fb.0, &second_fb.0));
        assert!(first_fb.fallback_list().is_empty());

        let mut style_empty = TextStyle::default();
        style_empty.font_fallbacks = Some(first_fb.clone());
        assert_eq!(style_empty.font().fallbacks, None);

        let explicit = FontFallbacks::from_fonts(vec!["Fallback".into()]);
        let mut font_with_fallbacks = font("Lilex");
        font_with_fallbacks.fallbacks = Some(explicit.clone());
        let styled_explicit = StyleRefinement::default().font(font_with_fallbacks);
        let explicit_ref = styled_explicit
            .text
            .font_fallbacks
            .as_ref()
            .expect("explicit fallbacks should be kept");
        assert!(Arc::ptr_eq(&explicit_ref.0, &explicit.0));

        let mut style_explicit = TextStyle::default();
        style_explicit.font_fallbacks = Some(explicit.clone());
        let resolved_fb = style_explicit
            .font()
            .fallbacks
            .expect("non-empty fallbacks should be preserved");
        assert!(Arc::ptr_eq(&resolved_fb.0, &explicit.0));
    }
}

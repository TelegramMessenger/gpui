use crate::{
    FontFallbacks, FontStyle, FontWeight, HighlightStyle, StrikethroughStyle, TextStyle,
    UnderlineStyle, hsla, px,
};

#[test]
fn to_highlighted_run_matches_clone_highlight_to_run() {
    let base = TextStyle {
        color: hsla(0.2, 0.8, 0.5, 0.9),
        font_family: "Zed Plex Mono".into(),
        font_weight: FontWeight::NORMAL,
        font_style: FontStyle::Normal,
        font_fallbacks: Some(FontFallbacks::from_fonts(vec!["Fallback".to_string()])),
        background_color: Some(hsla(0.1, 0.2, 0.3, 0.4)),
        underline: Some(UnderlineStyle {
            thickness: px(1.),
            color: Some(hsla(0.3, 0.5, 0.5, 1.0)),
            wavy: false,
        }),
        strikethrough: Some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(hsla(0.4, 0.5, 0.5, 1.0)),
        }),
        ..TextStyle::default()
    };

    let cases = [
        HighlightStyle::default(),
        HighlightStyle {
            color: Some(hsla(0.8, 0.9, 0.4, 0.7)),
            font_weight: Some(FontWeight::BOLD),
            font_style: Some(FontStyle::Italic),
            background_color: Some(hsla(0.5, 0.6, 0.7, 0.8)),
            underline: Some(UnderlineStyle {
                thickness: px(2.),
                color: None,
                wavy: true,
            }),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(2.),
                color: None,
            }),
            fade_out: Some(0.35),
        },
        HighlightStyle {
            color: None,
            font_weight: None,
            font_style: Some(FontStyle::Oblique),
            background_color: None,
            underline: None,
            strikethrough: None,
            fade_out: Some(0.5),
        },
    ];

    for (index, highlight) in cases.into_iter().enumerate() {
        let len = (index + 1) * 7;
        let expected = base.clone().highlight(highlight).to_run(len);
        let actual = base.to_highlighted_run(highlight, len);
        assert_eq!(actual, expected, "case {index}");
    }

    let empty_fallbacks = TextStyle {
        font_fallbacks: Some(FontFallbacks::from_fonts(Vec::new())),
        ..base
    };
    let expected = empty_fallbacks
        .clone()
        .highlight(HighlightStyle::default())
        .to_run(5);
    let actual = empty_fallbacks.to_highlighted_run(HighlightStyle::default(), 5);
    assert_eq!(actual, expected);
    assert_eq!(actual.font.fallbacks, None);
}

gpui: Add `Rgba::over` and `Hsla::over`, which composite a color over a background and account for both alphas. `blend`, which ignores the background's alpha, is deprecated. Text highlights now use `over`, so translucent highlights over translucent text become more opaque. [Replace `blend` and check translucent highlights](#migration).

## Composite colors with `over`

`over` takes the colors in the opposite order from `blend`. The color on top comes first:

```rust
// Before
let color = background.blend(hover);

// After
let color = hover.over(background);
```

Over an opaque background, the result is the same apart from rounding. Over a translucent or transparent background, `blend` kept the background's alpha, while `over` combines both. For example, 50% over 50% gives 75%, and a translucent color over a transparent background stays visible.

If you forced the result opaque, make the background opaque first to keep the same tint:

```rust
// Before
let color = background.blend(hover).alpha(1.0);

// After
let color = hover.over(background.alpha(1.0));
```

If you paint the result on top of a surface that already shows the same highlight, skip one of the two so that the highlight isn't applied twice.

`blend` keeps its previous behavior for one release.

Also check translucent text highlights. `TextStyle::highlight`, `HighlightStyle::highlight`, `combine_highlights` and `StyledText::with_highlights` now use `over`, so this change applies without a deprecation warning. A translucent highlight color over translucent text makes that text more opaque. This includes highlights made with `HighlightStyle::from(&text_style)`, which carry the text's own color. If a highlight shouldn't change the text color, leave its color unset:

```rust
// Before: kept the opacity of `text_style`, but now makes translucent text more opaque
let bold = HighlightStyle {
    font_weight: Some(FontWeight::BOLD),
    ..HighlightStyle::from(&text_style)
};

// After: keeps the color and opacity of `text_style`
let bold = HighlightStyle {
    font_weight: Some(FontWeight::BOLD),
    ..Default::default()
};
```

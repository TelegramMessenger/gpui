use std::{
    hash::{Hash, Hasher},
    iter, mem,
    ops::Range,
};

use crate::window::ClipBounds;
use crate::{
    AbsoluteLength, Background, BorderStyle, Bounds, ContentMask, Corners, CornersRefinement,
    CursorStyle, DefiniteLength, DevicePixels, Edges, EdgesRefinement, Font, FontFallbacks,
    FontFeatures, FontStyle, FontWeight, GridLocation, Hsla, Length, Pixels, Point,
    PointRefinement, Rgba, SharedString, Size, SizeRefinement, StrikethroughStyle, TextAlign,
    TextRun, UnderlineStyle, black, phi, point, px, rems, size,
};
use gpui_util::canonical_float_bits;
use refineable::{IsEmpty, Refineable};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

/// How to fit the image into the bounds of the element.
pub enum ObjectFit {
    /// The image will be stretched to fill the bounds of the element.
    Fill,
    /// The image will be scaled to fit within the bounds of the element.
    Contain,
    /// The image will be scaled to cover the bounds of the element.
    Cover,
    /// The image will be scaled down to fit within the bounds of the element.
    ScaleDown,
    /// The image will maintain its original size.
    None,
}

impl ObjectFit {
    /// Get the bounds of the image within the given bounds.
    pub fn get_bounds(
        &self,
        bounds: Bounds<Pixels>,
        image_size: Size<DevicePixels>,
    ) -> Bounds<Pixels> {
        if image_size.width.0 <= 0 || image_size.height.0 <= 0 {
            return Bounds::new(bounds.origin, Size::default());
        }
        self.fit(
            bounds,
            image_size.map(|dimension| Pixels::from(dimension.0 as f32)),
        )
    }

    /// Get the bounds of an image whose original display size is `image_size`.
    pub(crate) fn fit(&self, bounds: Bounds<Pixels>, image_size: Size<Pixels>) -> Bounds<Pixels> {
        let invalid = |value: Pixels| !f32::from(value).is_finite() || value < Pixels::ZERO;
        if invalid(image_size.width)
            || invalid(image_size.height)
            || invalid(bounds.size.width)
            || invalid(bounds.size.height)
            || bounds.size.width == Pixels::ZERO
            || bounds.size.height == Pixels::ZERO
        {
            return Bounds::new(bounds.origin, Size::default());
        }
        let new_size = match self {
            ObjectFit::Fill => return bounds,
            ObjectFit::None => return Bounds::new(bounds.origin, image_size),
            ObjectFit::ScaleDown
                if image_size.width <= bounds.size.width
                    && image_size.height <= bounds.size.height =>
            {
                image_size
            }
            _ if image_size.width <= Pixels::ZERO || image_size.height <= Pixels::ZERO => {
                Size::default()
            }
            ObjectFit::Contain | ObjectFit::ScaleDown | ObjectFit::Cover => {
                let wider =
                    bounds.size.width / bounds.size.height > image_size.width / image_size.height;
                if wider == matches!(self, ObjectFit::Cover) {
                    size(
                        bounds.size.width,
                        image_size.height * (bounds.size.width / image_size.width),
                    )
                } else {
                    size(
                        image_size.width * (bounds.size.height / image_size.height),
                        bounds.size.height,
                    )
                }
            }
        };

        Bounds {
            origin: point(
                bounds.origin.x + (bounds.size.width - new_size.width) / 2.0,
                bounds.origin.y + (bounds.size.height - new_size.height) / 2.0,
            ),
            size: new_size,
        }
    }
}

/// The minimum size of a column or row in a grid layout
#[derive(
    Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default, JsonSchema, Serialize, Deserialize,
)]
pub enum GridTemplateMinSize {
    /// The column or row size may be 0
    #[default]
    Zero,
    /// The column or row size can be determined by the min content
    MinContent,
    /// The column or row size can be determined by the max content
    MaxContent,
}

/// A simplified representation of the grid-template-* value
#[derive(
    Copy,
    Clone,
    Refineable,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Debug,
    Default,
    JsonSchema,
    Serialize,
    Deserialize,
)]
pub struct GridTemplate {
    /// How this template directive should be repeated
    pub repeat: u16,
    /// The minimum size in the repeat(<>, minmax(_, 1fr)) equation
    pub min_size: GridTemplateMinSize,
}

/// The CSS styling that can be applied to an element via the `Styled` trait
#[derive(Clone, Refineable, Debug)]
#[refineable(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Style {
    /// What layout strategy should be used?
    pub display: Display,

    /// Should the element be painted on screen?
    pub visibility: Visibility,

    // Overflow properties
    /// How children overflowing their container should affect layout
    #[refineable]
    pub overflow: Point<Overflow>,
    /// How much space (in points) should be reserved for the scrollbars of `Overflow::Scroll` and `Overflow::Auto` nodes.
    pub scrollbar_width: AbsoluteLength,
    /// Whether both x and y axis should be scrollable at the same time.
    pub allow_concurrent_scroll: bool,
    /// Whether scrolling should be restricted to the input gesture's axis.
    ///
    /// Pixel-based scroll gestures are locked to their initially dominant axis. The lock may be
    /// released when the gesture changes direction strongly. Touch phases delimit gestures when
    /// available, with a timeout fallback for platforms that only emit moved events.
    ///
    /// This also prevents input from being remapped to another axis. For example, horizontal input
    /// will not scroll a container that only has vertical overflow enabled. Mouse wheel platforms
    /// typically report ordinary wheel input on the Y axis and Shift-modified input on the X axis.
    ///
    /// While this element scrolls along one axis, the scroll containers around it don't follow the
    /// same input along the other one.
    ///
    /// ## Motivation
    ///
    /// On the web when scrolling with the mouse wheel, scrolling up and down will always scroll the Y axis, even when
    /// the mouse is over a horizontally-scrollable element.
    ///
    /// The only way to scroll horizontally is to hold down `Shift` while scrolling, which then changes the scroll axis
    /// to the X axis.
    ///
    /// Currently, GPUI operates differently from the web in that it will scroll an element in either the X or Y axis
    /// when scrolling with just the mouse wheel. This causes problems when scrolling in a vertical list that contains
    /// horizontally-scrollable elements, as when you get to the horizontally-scrollable elements the scroll will be
    /// hijacked.
    ///
    /// Ideally we would match the web's behavior and not have a need for this, but right now we're adding this opt-in
    /// style property to limit the potential blast radius.
    pub restrict_scroll_to_axis: bool,

    // Position properties
    /// What should the `position` value of this struct use as a base offset?
    pub position: Position,
    /// How should the position of this element be tweaked relative to the layout defined?
    #[refineable]
    pub inset: Edges<Length>,

    // Size properties
    /// Sets the initial size of the item
    #[refineable]
    pub size: Size<Length>,
    /// Controls the minimum size of the item
    #[refineable]
    pub min_size: Size<Length>,
    /// Controls the maximum size of the item
    #[refineable]
    pub max_size: Size<Length>,
    /// Sets the preferred aspect ratio for the item. The ratio is calculated as width divided by height.
    pub aspect_ratio: Option<f32>,

    // Spacing Properties
    /// How large should the margin be on each side?
    #[refineable]
    pub margin: Edges<Length>,
    /// How large should the padding be on each side?
    #[refineable]
    pub padding: Edges<DefiniteLength>,
    /// How large should the border be on each side?
    #[refineable]
    pub border_widths: Edges<AbsoluteLength>,

    // Alignment properties
    /// How this node's children aligned in the cross/block axis?
    pub align_items: Option<AlignItems>,
    /// How this node should be aligned in the cross/block axis. Falls back to the parents [`AlignItems`] if not set
    pub align_self: Option<AlignSelf>,
    /// How should content contained within this item be aligned in the cross/block axis
    pub align_content: Option<AlignContent>,
    /// How should contained within this item be aligned in the main/inline axis
    pub justify_content: Option<JustifyContent>,
    /// How large should the gaps between items in a flex container be?
    #[refineable]
    pub gap: Size<DefiniteLength>,

    // Flexbox properties
    /// Which direction does the main axis flow in?
    pub flex_direction: FlexDirection,
    /// Should elements wrap, or stay in a single line?
    pub flex_wrap: FlexWrap,
    /// Sets the initial main axis size of the item
    pub flex_basis: Length,
    /// The relative rate at which this item grows when it is expanding to fill space, 0.0 is the default value, and this value must be positive.
    pub flex_grow: f32,
    /// The relative rate at which this item shrinks when it is contracting to fit into space, 1.0 is the default value, and this value must be positive.
    pub flex_shrink: f32,

    /// The fill color of this element
    pub background: Option<Fill>,

    /// The border color of this element
    pub border_color: Option<Hsla>,

    /// The border style of this element
    pub border_style: BorderStyle,

    /// The radius of the corners of this element
    #[refineable]
    pub corner_radii: Corners<AbsoluteLength>,

    /// Box shadow of the element
    pub box_shadow: Vec<BoxShadow>,

    /// The text style of this element
    #[refineable]
    pub text: TextStyleRefinement,

    /// The mouse cursor style shown when the mouse pointer is over an element.
    pub mouse_cursor: Option<CursorStyle>,

    /// The opacity of this element
    pub opacity: Option<f32>,

    /// The grid columns of this element
    /// Roughly equivalent to the Tailwind `grid-cols-<number>`
    pub grid_cols: Option<GridTemplate>,

    /// The row span of this element
    /// Equivalent to the Tailwind `grid-rows-<number>`
    pub grid_rows: Option<GridTemplate>,

    /// The grid location of this element
    pub grid_location: Option<GridLocation>,

    /// Whether to draw a red debugging outline around this element
    #[cfg(debug_assertions)]
    pub debug: bool,

    /// Whether to draw a red debugging outline around this element and all of its conforming children
    #[cfg(debug_assertions)]
    pub debug_below: bool,
}

impl StyleRefinement {
    /// Whether nothing before paint, such as layout or the text color that children inherit, would
    /// change by applying this refinement to an element.
    pub(crate) fn only_affects_paint(&self) -> bool {
        matches!(self, Self {
            display: None,
            visibility: None,
            overflow,
            scrollbar_width: None,
            allow_concurrent_scroll: None,
            restrict_scroll_to_axis: None,
            position: None,
            inset,
            size,
            min_size,
            max_size,
            aspect_ratio: None,
            margin,
            padding,
            border_widths,
            align_items: None,
            align_self: None,
            align_content: None,
            justify_content: None,
            gap,
            flex_direction: None,
            flex_wrap: None,
            flex_basis: None,
            flex_grow: None,
            flex_shrink: None,
            background: _,
            border_color: _,
            border_style: None,
            corner_radii,
            box_shadow: _,
            text,
            mouse_cursor: _,
            opacity: None,
            grid_cols: None,
            grid_rows: None,
            grid_location: None,
            #[cfg(debug_assertions)]
            debug: None,
            #[cfg(debug_assertions)]
            debug_below: None,
        } if overflow.is_empty()
            && inset.is_empty()
            && size.is_empty()
            && min_size.is_empty()
            && max_size.is_empty()
            && margin.is_empty()
            && padding.is_empty()
            && border_widths.is_empty()
            && gap.is_empty()
            && corner_radii.is_empty()
            && text.is_empty())
    }

    /// The grid location of this element
    pub fn grid_location_mut(&mut self) -> &mut GridLocation {
        self.grid_location.get_or_insert_default()
    }
}

/// The value of the visibility property, similar to the CSS property `visibility`
#[derive(Default, Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum Visibility {
    /// The element should be drawn as normal.
    #[default]
    Visible,
    /// The element should not be drawn, but should still take up space in the layout.
    Hidden,
}

/// The possible values of the box-shadow property
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BoxShadow {
    /// What color should the shadow have?
    pub color: Hsla,
    /// How should it be offset from its element?
    pub offset: Point<Pixels>,
    /// How much should the shadow be blurred?
    pub blur_radius: Pixels,
    /// How much should the shadow spread?
    pub spread_radius: Pixels,
    /// Whether this is an inset shadow (drawn inside the element's bounds).
    pub inset: bool,
}

impl BoxShadow {
    /// Creates a new [`BoxShadow`] with the given offset and color, matching the order
    /// of the CSS `box-shadow` property. Use the builder methods to set blur radius,
    /// spread radius, and inset.
    pub fn new(offset_x: Pixels, offset_y: Pixels, color: Hsla) -> Self {
        Self {
            color,
            offset: point(offset_x, offset_y),
            blur_radius: px(0.),
            spread_radius: px(0.),
            inset: false,
        }
    }

    /// Sets the shadow blur radius.
    pub fn blur_radius(mut self, blur_radius: Pixels) -> Self {
        self.blur_radius = blur_radius;
        self
    }

    /// Sets the shadow spread radius.
    pub fn spread_radius(mut self, spread_radius: Pixels) -> Self {
        self.spread_radius = spread_radius;
        self
    }

    /// Marks the shadow as inset (drawn inside the element's bounds).
    pub fn inset(mut self) -> Self {
        self.inset = true;
        self
    }
}

/// How to handle whitespace in text
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum WhiteSpace {
    /// Normal line wrapping when text overflows the width of the element
    #[default]
    Normal,
    /// No line wrapping, text will overflow the width of the element
    Nowrap,
}

/// How to truncate text that overflows the width of the element
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum TextOverflow {
    /// Truncate the text at the end when it doesn't fit, and represent this truncation by
    /// displaying the provided string (e.g., "very long te…").
    Truncate(SharedString),
    /// Truncate the text at the start when it doesn't fit, and represent this truncation by
    /// displaying the provided string at the beginning (e.g., "…ong text here").
    /// Typically more adequate for file paths where the end is more important than the beginning.
    TruncateStart(SharedString),
    /// Truncate the text in the middle when it doesn't fit, preserving both the start and end
    /// of the string (e.g., "long fi…name.rs"). Useful for filenames where both the prefix
    /// and the extension are important context.
    TruncateMiddle(SharedString),
}

/// The properties that can be used to style text in GPUI
#[derive(Refineable, Clone, Debug)]
#[refineable(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TextStyle {
    /// The color of the text
    pub color: Hsla,

    /// The font family to use
    pub font_family: SharedString,

    /// The font features to use
    pub font_features: FontFeatures,

    /// The fallback fonts to use
    pub font_fallbacks: Option<FontFallbacks>,

    /// The font size to use, in pixels or rems.
    pub font_size: AbsoluteLength,

    /// Line height in pixels, rems, or a multiplier of each element's font size.
    pub line_height: DefiniteLength,

    /// The font weight, e.g. bold
    pub font_weight: FontWeight,

    /// The font style, e.g. italic
    pub font_style: FontStyle,

    /// The background color of the text
    pub background_color: Option<Hsla>,

    /// The underline style of the text
    pub underline: Option<UnderlineStyle>,

    /// The strikethrough style of the text
    pub strikethrough: Option<StrikethroughStyle>,

    /// How to handle whitespace in the text
    pub white_space: WhiteSpace,

    /// The text should be truncated if it overflows the width of the element
    pub text_overflow: Option<TextOverflow>,

    /// How the text should be aligned within the element
    pub text_align: TextAlign,

    /// The number of lines to display before truncating the text
    pub line_clamp: Option<usize>,
}

impl PartialEq for TextStyle {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.color == other.color
            && self.font_size == other.font_size
            && self.line_height == other.line_height
            && self.font_weight == other.font_weight
            && self.font_style == other.font_style
            && self.white_space == other.white_space
            && self.text_align == other.text_align
            && self.line_clamp == other.line_clamp
            && self.background_color == other.background_color
            && self.underline == other.underline
            && self.strikethrough == other.strikethrough
            && ((self.font_family.as_ptr() == other.font_family.as_ptr()
                && self.font_family.len() == other.font_family.len())
                || self.font_family == other.font_family)
            && self.font_features == other.font_features
            && self.font_fallbacks == other.font_fallbacks
            && self.text_overflow == other.text_overflow
    }
}

impl Default for TextStyle {
    fn default() -> Self {
        TextStyle {
            color: black(),
            // todo(linux) make this configurable or choose better default
            font_family: ".SystemUIFont".into(),
            font_features: FontFeatures::default(),
            font_fallbacks: None,
            font_size: rems(1.).into(),
            line_height: phi(),
            font_weight: FontWeight::default(),
            font_style: FontStyle::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
            white_space: WhiteSpace::Normal,
            text_overflow: None,
            text_align: TextAlign::default(),
            line_clamp: None,
        }
    }
}

impl TextStyle {
    /// Returns whether `self` already equals `base` refined by `refinement`.
    #[inline]
    pub(crate) fn matches_refined(&self, base: &Self, refinement: &TextStyleRefinement) -> bool {
        if self.color != refinement.color.unwrap_or(base.color) {
            return false;
        }
        if self.font_size != refinement.font_size.unwrap_or(base.font_size) {
            return false;
        }
        if self.font_weight != refinement.font_weight.unwrap_or(base.font_weight) {
            return false;
        }
        if self.line_height != refinement.line_height.unwrap_or(base.line_height) {
            return false;
        }
        if self.text_align != refinement.text_align.unwrap_or(base.text_align) {
            return false;
        }
        if self.white_space != refinement.white_space.unwrap_or(base.white_space) {
            return false;
        }
        if self.font_style != refinement.font_style.unwrap_or(base.font_style) {
            return false;
        }
        if self.background_color != refinement.background_color.or(base.background_color) {
            return false;
        }
        if self.underline != refinement.underline.or(base.underline) {
            return false;
        }
        if self.strikethrough != refinement.strikethrough.or(base.strikethrough) {
            return false;
        }
        if self.line_clamp != refinement.line_clamp.or(base.line_clamp) {
            return false;
        }
        let family = refinement.font_family.as_ref().unwrap_or(&base.font_family);
        if (self.font_family.as_ptr() != family.as_ptr() || self.font_family.len() != family.len())
            && self.font_family != *family
        {
            return false;
        }
        let features = refinement
            .font_features
            .as_ref()
            .unwrap_or(&base.font_features);
        if self.font_features != *features {
            return false;
        }
        let fallbacks = refinement
            .font_fallbacks
            .as_ref()
            .or(base.font_fallbacks.as_ref());
        if self.font_fallbacks.as_ref() != fallbacks {
            return false;
        }
        let overflow = refinement
            .text_overflow
            .as_ref()
            .or(base.text_overflow.as_ref());
        self.text_overflow.as_ref() == overflow
    }

    /// Overwrites `self` with `base` refined by `refinement`, without cloning or dropping
    /// reference-counted fields that already match.
    #[inline]
    pub(crate) fn assign_refined_from(&mut self, base: &Self, refinement: &TextStyleRefinement) {
        let Self {
            color,
            font_family,
            font_features,
            font_fallbacks,
            font_size,
            line_height,
            font_weight,
            font_style,
            background_color,
            underline,
            strikethrough,
            white_space,
            text_overflow,
            text_align,
            line_clamp,
        } = self;
        *color = refinement.color.unwrap_or(base.color);
        let family = refinement.font_family.as_ref().unwrap_or(&base.font_family);
        if font_family.as_ptr() != family.as_ptr() || font_family.len() != family.len() {
            *font_family = family.clone();
        }
        let features = refinement.font_features.as_ref();
        let features = features.unwrap_or(&base.font_features);
        if font_features != features {
            *font_features = features.clone();
        }
        let fallbacks = refinement.font_fallbacks.as_ref();
        let fallbacks = fallbacks.or(base.font_fallbacks.as_ref());
        let is_same = match (font_fallbacks.as_ref(), fallbacks) {
            (Some(own), Some(new)) => std::sync::Arc::ptr_eq(&own.0, &new.0),
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        };
        if !is_same {
            *font_fallbacks = fallbacks.cloned();
        }
        *font_size = refinement.font_size.unwrap_or(base.font_size);
        *line_height = refinement.line_height.unwrap_or(base.line_height);
        *font_weight = refinement.font_weight.unwrap_or(base.font_weight);
        *font_style = refinement.font_style.unwrap_or(base.font_style);
        *background_color = refinement.background_color.or(base.background_color);
        *underline = refinement.underline.or(base.underline);
        *strikethrough = refinement.strikethrough.or(base.strikethrough);
        *white_space = refinement.white_space.unwrap_or(base.white_space);
        let overflow = refinement.text_overflow.as_ref();
        let overflow = overflow.or(base.text_overflow.as_ref());
        if text_overflow.as_ref() != overflow {
            *text_overflow = overflow.cloned();
        }
        *text_align = refinement.text_align.unwrap_or(base.text_align);
        *line_clamp = refinement.line_clamp.or(base.line_clamp);
    }

    /// Create a new text style with the given highlighting applied.
    pub fn highlight(mut self, style: impl Into<HighlightStyle>) -> Self {
        let style = style.into();
        if let Some(weight) = style.font_weight {
            self.font_weight = weight;
        }
        if let Some(style) = style.font_style {
            self.font_style = style;
        }

        if let Some(color) = style.color {
            self.color = color.over(self.color);
        }

        if let Some(factor) = style.fade_out {
            self.color.fade_out(factor);
        }

        if let Some(background_color) = style.background_color {
            self.background_color = Some(background_color);
        }

        if let Some(underline) = style.underline {
            self.underline = Some(underline);
        }

        if let Some(strikethrough) = style.strikethrough {
            self.strikethrough = Some(strikethrough);
        }

        self
    }

    /// Get the font configured for this text style.
    pub fn font(&self) -> Font {
        Font {
            family: self.font_family.clone(),
            features: self.font_features.clone(),
            // `Styled::font` overrides inherited fallbacks with an empty list.
            fallbacks: self
                .font_fallbacks
                .clone()
                .filter(|fallbacks| !fallbacks.fallback_list().is_empty()),
            weight: self.font_weight,
            style: self.font_style,
        }
    }

    /// Returns the rounded line height in pixels.
    pub fn line_height_in_pixels(&self, rem_size: Pixels) -> Pixels {
        self.line_height.to_pixels(self.font_size, rem_size).round()
    }

    /// Convert this text style into a [`TextRun`], for the given length of the text.
    pub fn to_run(&self, len: usize) -> TextRun {
        TextRun {
            len,
            font: self.font(),
            color: self.color,
            background_color: self.background_color,
            underline: self.underline,
            strikethrough: self.strikethrough,
        }
    }

    pub(crate) fn to_highlighted_run(
        &self,
        style: impl Into<HighlightStyle>,
        len: usize,
    ) -> TextRun {
        let style = style.into();
        let mut color = self.color;
        if let Some(highlight_color) = style.color {
            color = highlight_color.over(color);
        }
        if let Some(factor) = style.fade_out {
            color.fade_out(factor);
        }
        TextRun {
            len,
            font: Font {
                family: self.font_family.clone(),
                features: self.font_features.clone(),
                fallbacks: self
                    .font_fallbacks
                    .clone()
                    .filter(|fallbacks| !fallbacks.fallback_list().is_empty()),
                weight: style.font_weight.unwrap_or(self.font_weight),
                style: style.font_style.unwrap_or(self.font_style),
            },
            color,
            background_color: style.background_color.or(self.background_color),
            underline: style.underline.or(self.underline),
            strikethrough: style.strikethrough.or(self.strikethrough),
        }
    }
}

/// A highlight style to apply, similar to a `TextStyle` except
/// for a single font, uniformly sized and spaced text.
#[derive(Copy, Clone, Debug, Default)]
pub struct HighlightStyle {
    /// The color of the text
    pub color: Option<Hsla>,

    /// The font weight, e.g. bold
    pub font_weight: Option<FontWeight>,

    /// The font style, e.g. italic
    pub font_style: Option<FontStyle>,

    /// The background color of the text
    pub background_color: Option<Hsla>,

    /// The underline style of the text
    pub underline: Option<UnderlineStyle>,

    /// The underline style of the text
    pub strikethrough: Option<StrikethroughStyle>,

    /// Similar to the CSS `opacity` property, this will cause the text to be less vibrant.
    pub fade_out: Option<f32>,
}

impl HighlightStyle {
    fn key(&self) -> impl Eq + Hash {
        let Self {
            color,
            font_weight,
            font_style,
            background_color,
            underline,
            strikethrough,
            fade_out,
        } = self;
        (
            color,
            font_weight,
            font_style,
            background_color,
            underline,
            strikethrough,
            fade_out.map(canonical_float_bits),
        )
    }
}

impl PartialEq for HighlightStyle {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.color == other.color
            && self.font_weight == other.font_weight
            && self.font_style == other.font_style
            && self.background_color == other.background_color
            && self.underline == other.underline
            && self.strikethrough == other.strikethrough
            && self.fade_out.map(canonical_float_bits) == other.fade_out.map(canonical_float_bits)
    }
}

impl Eq for HighlightStyle {}

impl Hash for HighlightStyle {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl Style {
    /// Returns true if the style is visible and the background is opaque.
    pub fn has_opaque_background(&self) -> bool {
        use crate::color::BackgroundTag;

        let Some(Fill::Color(background)) = &self.background else {
            return false;
        };

        self.display != Display::None
            && self.visibility == Visibility::Visible
            && self.opacity.unwrap_or(1.) >= 1.
            && match background.tag {
                BackgroundTag::Solid => background.solid.a >= 1.,
                BackgroundTag::LinearGradient => {
                    background.colors.iter().all(|stop| stop.color.a >= 1.)
                }
                BackgroundTag::PatternSlash | BackgroundTag::Checkerboard => false,
            }
    }

    /// Get the text style in this element style.
    pub fn text_style(&self) -> Option<&TextStyleRefinement> {
        if self.text.is_some() {
            Some(&self.text)
        } else {
            None
        }
    }

    /// Get the content mask for this element style, based on the given bounds.
    /// If the element does not hide its overflow, this will return `None`.
    pub fn overflow_mask(
        &self,
        bounds: Bounds<Pixels>,
        rem_size: Pixels,
    ) -> Option<ContentMask<Pixels>> {
        self.overflow_clip(bounds, || {
            let widths = self.border_widths.to_pixels(rem_size);
            ClipBounds::new(
                bounds.origin + point(widths.left, widths.top),
                bounds.bottom_right() - point(widths.right, widths.bottom),
            )
        })
        .map(ClipBounds::content_mask)
    }

    pub(crate) fn overflow_clip(
        &self,
        bounds: Bounds<Pixels>,
        inside_border: impl FnOnce() -> ClipBounds,
    ) -> Option<ClipBounds> {
        match self.overflow {
            Point {
                x: Overflow::Visible,
                y: Overflow::Visible,
            } => None,
            _ if self
                .border_color
                .is_some_and(|color| !color.is_transparent()) =>
            {
                Some(inside_border())
            }
            _ => Some(ClipBounds::from(bounds)),
        }
    }

    /// Builds a `Style` containing every layout-affecting field from `refinement` without
    /// cloning visual or text fields (`background`, `box_shadow`, `text`) that layout ignores.
    #[inline]
    #[cfg(test)]
    pub(crate) fn for_layout(refinement: &StyleRefinement) -> Self {
        let zero_length: Length = px(0.).into();
        let zero_definite: DefiniteLength = px(0.).into();
        Style {
            display: refinement.display.unwrap_or(Display::Block),
            overflow: Point {
                x: refinement.overflow.x.unwrap_or(Overflow::Visible),
                y: refinement.overflow.y.unwrap_or(Overflow::Visible),
            },
            scrollbar_width: refinement.scrollbar_width.unwrap_or_default(),
            position: refinement.position.unwrap_or(Position::Relative),
            inset: Edges {
                top: refinement.inset.top.unwrap_or(Length::Auto),
                right: refinement.inset.right.unwrap_or(Length::Auto),
                bottom: refinement.inset.bottom.unwrap_or(Length::Auto),
                left: refinement.inset.left.unwrap_or(Length::Auto),
            },
            margin: Edges {
                top: refinement.margin.top.unwrap_or(zero_length),
                right: refinement.margin.right.unwrap_or(zero_length),
                bottom: refinement.margin.bottom.unwrap_or(zero_length),
                left: refinement.margin.left.unwrap_or(zero_length),
            },
            padding: Edges {
                top: refinement.padding.top.unwrap_or(zero_definite),
                right: refinement.padding.right.unwrap_or(zero_definite),
                bottom: refinement.padding.bottom.unwrap_or(zero_definite),
                left: refinement.padding.left.unwrap_or(zero_definite),
            },
            border_widths: Edges {
                top: refinement.border_widths.top.unwrap_or_default(),
                right: refinement.border_widths.right.unwrap_or_default(),
                bottom: refinement.border_widths.bottom.unwrap_or_default(),
                left: refinement.border_widths.left.unwrap_or_default(),
            },
            size: Size {
                width: refinement.size.width.unwrap_or(Length::Auto),
                height: refinement.size.height.unwrap_or(Length::Auto),
            },
            min_size: Size {
                width: refinement.min_size.width.unwrap_or(Length::Auto),
                height: refinement.min_size.height.unwrap_or(Length::Auto),
            },
            max_size: Size {
                width: refinement.max_size.width.unwrap_or(Length::Auto),
                height: refinement.max_size.height.unwrap_or(Length::Auto),
            },
            aspect_ratio: refinement.aspect_ratio,
            gap: Size {
                width: refinement.gap.width.unwrap_or_default(),
                height: refinement.gap.height.unwrap_or_default(),
            },
            align_items: refinement.align_items,
            align_self: refinement.align_self,
            align_content: refinement.align_content,
            justify_content: refinement.justify_content,
            flex_direction: refinement.flex_direction.unwrap_or(FlexDirection::Row),
            flex_wrap: refinement.flex_wrap.unwrap_or(FlexWrap::NoWrap),
            flex_grow: refinement.flex_grow.unwrap_or(0.0),
            flex_shrink: refinement.flex_shrink.unwrap_or(1.0),
            flex_basis: refinement.flex_basis.unwrap_or(Length::Auto),
            grid_rows: refinement.grid_rows,
            grid_cols: refinement.grid_cols,
            grid_location: refinement.grid_location.clone(),

            // Fields ignored by Taffy layout.
            visibility: Visibility::Visible,
            allow_concurrent_scroll: false,
            restrict_scroll_to_axis: false,
            background: None,
            border_color: None,
            border_style: BorderStyle::default(),
            corner_radii: Corners::default(),
            box_shadow: Vec::new(),
            text: TextStyleRefinement::default(),
            mouse_cursor: None,
            opacity: None,
            #[cfg(debug_assertions)]
            debug: false,
            #[cfg(debug_assertions)]
            debug_below: false,
        }
    }
}

impl Default for Style {
    fn default() -> Self {
        Style {
            display: Display::Block,
            visibility: Visibility::Visible,
            overflow: Point {
                x: Overflow::Visible,
                y: Overflow::Visible,
            },
            allow_concurrent_scroll: false,
            restrict_scroll_to_axis: false,
            scrollbar_width: AbsoluteLength::default(),
            position: Position::Relative,
            inset: Edges::auto(),
            margin: Edges::<Length>::zero(),
            padding: Edges::<DefiniteLength>::zero(),
            border_widths: Edges::<AbsoluteLength>::zero(),
            size: Size::auto(),
            min_size: Size::auto(),
            max_size: Size::auto(),
            aspect_ratio: None,
            gap: Size::default(),
            // Alignment
            align_items: None,
            align_self: None,
            align_content: None,
            justify_content: None,
            // Flexbox
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::NoWrap,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: Length::Auto,
            background: None,
            border_color: None,
            border_style: BorderStyle::default(),
            corner_radii: Corners::default(),
            box_shadow: Default::default(),
            text: TextStyleRefinement::default(),
            mouse_cursor: None,
            opacity: None,
            grid_rows: None,
            grid_cols: None,
            grid_location: None,

            #[cfg(debug_assertions)]
            debug: false,
            #[cfg(debug_assertions)]
            debug_below: false,
        }
    }
}

/// The kinds of fill that can be applied to a shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum Fill {
    /// A solid color fill.
    Color(Background),
}

impl Fill {
    /// Unwrap this fill into a solid color, if it is one.
    ///
    /// If the fill is not a solid color, this method returns `None`.
    pub fn color(&self) -> Option<Background> {
        match self {
            Fill::Color(color) => Some(*color),
        }
    }
}

impl Default for Fill {
    fn default() -> Self {
        Self::Color(Background::default())
    }
}

impl From<Hsla> for Fill {
    fn from(color: Hsla) -> Self {
        Self::Color(color.into())
    }
}

impl From<Rgba> for Fill {
    fn from(color: Rgba) -> Self {
        Self::Color(color.into())
    }
}

impl From<Background> for Fill {
    fn from(background: Background) -> Self {
        Self::Color(background)
    }
}

impl From<TextStyle> for HighlightStyle {
    fn from(other: TextStyle) -> Self {
        Self::from(&other)
    }
}

impl From<&TextStyle> for HighlightStyle {
    fn from(other: &TextStyle) -> Self {
        Self {
            color: Some(other.color),
            font_weight: Some(other.font_weight),
            font_style: Some(other.font_style),
            background_color: other.background_color,
            underline: other.underline,
            strikethrough: other.strikethrough,
            fade_out: None,
        }
    }
}

impl HighlightStyle {
    /// Create a highlight style with just a color
    pub fn color(color: Hsla) -> Self {
        Self {
            color: Some(color),
            ..Default::default()
        }
    }
    /// Blend this highlight style with another.
    /// Non-continuous properties, like font_weight and font_style, are overwritten.
    #[must_use]
    pub fn highlight(mut self, other: HighlightStyle) -> Self {
        if other.color.is_some_and(|color| color.a >= 1.) {
            self.fade_out = None;
        }

        Self {
            color: other
                .color
                .map(|other_color| {
                    if let Some(color) = self.color {
                        other_color.over(color)
                    } else {
                        other_color
                    }
                })
                .or(self.color),
            font_weight: other.font_weight.or(self.font_weight),
            font_style: other.font_style.or(self.font_style),
            background_color: other.background_color.or(self.background_color),
            underline: other.underline.or(self.underline),
            strikethrough: other.strikethrough.or(self.strikethrough),
            fade_out: other
                .fade_out
                .map(|source_fade| {
                    self.fade_out
                        .map(|dest_fade| {
                            1. - (1. - dest_fade.clamp(0., 1.)) * (1. - source_fade.clamp(0., 1.))
                        })
                        .unwrap_or(source_fade)
                })
                .or(self.fade_out),
        }
    }
}

impl From<Hsla> for HighlightStyle {
    fn from(color: Hsla) -> Self {
        Self {
            color: Some(color),
            ..Default::default()
        }
    }
}

impl From<FontWeight> for HighlightStyle {
    fn from(font_weight: FontWeight) -> Self {
        Self {
            font_weight: Some(font_weight),
            ..Default::default()
        }
    }
}

impl From<FontStyle> for HighlightStyle {
    fn from(font_style: FontStyle) -> Self {
        Self {
            font_style: Some(font_style),
            ..Default::default()
        }
    }
}

impl From<Rgba> for HighlightStyle {
    fn from(color: Rgba) -> Self {
        Self {
            color: Some(color.into()),
            ..Default::default()
        }
    }
}

/// Combine and merge the highlights and ranges in the two iterators.
///
/// Where ranges overlap, later highlights are applied on top of earlier ones,
/// and those in `b` on top of those in `a`.
pub fn combine_highlights(
    a: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
    b: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
) -> impl Iterator<Item = (Range<usize>, HighlightStyle)> {
    struct Endpoint {
        position: usize,
        // A non-zero-sized HighlightStyle bounds the index below the high bit.
        // Store the start flag in the low bit.
        packed_id: usize,
    }

    let ranges = a.into_iter().chain(b);
    let count = ranges.size_hint().0;
    let mut endpoints = Vec::new();
    let mut highlights = Vec::new();
    let _ = endpoints.try_reserve_exact(count.saturating_mul(2));
    let _ = highlights.try_reserve_exact(count);
    for (range, highlight) in ranges {
        if !range.is_empty() {
            let id = highlights.len() << 1;
            endpoints.push(Endpoint {
                position: range.start,
                packed_id: id | 1,
            });
            endpoints.push(Endpoint {
                position: range.end,
                packed_id: id,
            });
            highlights.push(highlight);
        }
    }
    // Retire ends before starts so adjacent ranges never share an active slot.
    endpoints.sort_unstable_by_key(|e| (e.position, e.packed_id & 1));

    let mut active_styles = SmallVec::<[usize; 8]>::new();
    let mut cursor = 0;
    let mut ix = 0;
    iter::from_fn(move || {
        while let Some(endpoint) = endpoints.get(cursor) {
            let prev_index = mem::replace(&mut ix, endpoint.position);
            if ix > prev_index
                && let Some((&first, rest)) = active_styles.split_first()
            {
                let current_style = rest
                    .iter()
                    .fold(highlights[first], |acc, &id| acc.highlight(highlights[id]));
                return Some((prev_index..ix, current_style));
            }

            cursor += 1;
            let id = endpoint.packed_id >> 1;
            // Keep argument order even when ranges start out of order.
            if endpoint.packed_id & 1 != 0 {
                if active_styles.last().is_none_or(|&last| id > last) {
                    active_styles.push(id);
                } else {
                    let index = active_styles.binary_search(&id).unwrap_err();
                    active_styles.insert(index, id);
                }
            } else if active_styles.last() == Some(&id) {
                active_styles.pop();
            } else {
                let index = active_styles.binary_search(&id).unwrap();
                active_styles.remove(index);
            }
        }
        None
    })
}

/// Used to control how child nodes are aligned.
/// For Flexbox it controls alignment in the cross axis
/// For Grid it controls alignment in the block axis
///
/// [MDN](https://developer.mozilla.org/en-US/docs/Web/CSS/align-items)
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize, JsonSchema)]
// Copy of taffy::style type of the same name, to derive JsonSchema.
pub enum AlignItems {
    /// Items are packed toward the start of the axis
    Start,
    /// Items are packed toward the end of the axis
    End,
    /// Items are packed towards the flex-relative start of the axis.
    ///
    /// For flex containers with flex_direction RowReverse or ColumnReverse this is equivalent
    /// to End. In all other cases it is equivalent to Start.
    FlexStart,
    /// Items are packed towards the flex-relative end of the axis.
    ///
    /// For flex containers with flex_direction RowReverse or ColumnReverse this is equivalent
    /// to Start. In all other cases it is equivalent to End.
    FlexEnd,
    /// Items are packed along the center of the cross axis
    Center,
    /// Items are aligned such as their baselines align
    Baseline,
    /// Stretch to fill the container
    Stretch,
}
/// Used to control how child nodes are aligned.
/// Does not apply to Flexbox, and will be ignored if specified on a flex container
/// For Grid it controls alignment in the inline axis
///
/// [MDN](https://developer.mozilla.org/en-US/docs/Web/CSS/justify-items)
pub type JustifyItems = AlignItems;
/// Used to control how the specified nodes is aligned.
/// Overrides the parent Node's `AlignItems` property.
/// For Flexbox it controls alignment in the cross axis
/// For Grid it controls alignment in the block axis
///
/// [MDN](https://developer.mozilla.org/en-US/docs/Web/CSS/align-self)
pub type AlignSelf = AlignItems;
/// Used to control how the specified nodes is aligned.
/// Overrides the parent Node's `JustifyItems` property.
/// Does not apply to Flexbox, and will be ignored if specified on a flex child
/// For Grid it controls alignment in the inline axis
///
/// [MDN](https://developer.mozilla.org/en-US/docs/Web/CSS/justify-self)
pub type JustifySelf = AlignItems;

/// Sets the distribution of space between and around content items
/// For Flexbox it controls alignment in the cross axis
/// For Grid it controls alignment in the block axis
///
/// [MDN](https://developer.mozilla.org/en-US/docs/Web/CSS/align-content)
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize, JsonSchema)]
// Copy of taffy::style type of the same name, to derive JsonSchema.
pub enum AlignContent {
    /// Items are packed toward the start of the axis
    Start,
    /// Items are packed toward the end of the axis
    End,
    /// Items are packed towards the flex-relative start of the axis.
    ///
    /// For flex containers with flex_direction RowReverse or ColumnReverse this is equivalent
    /// to End. In all other cases it is equivalent to Start.
    FlexStart,
    /// Items are packed towards the flex-relative end of the axis.
    ///
    /// For flex containers with flex_direction RowReverse or ColumnReverse this is equivalent
    /// to Start. In all other cases it is equivalent to End.
    FlexEnd,
    /// Items are centered around the middle of the axis
    Center,
    /// Items are stretched to fill the container
    Stretch,
    /// The first and last items are aligned flush with the edges of the container (no gap)
    /// The gap between items is distributed evenly.
    SpaceBetween,
    /// The gap between the first and last items is exactly THE SAME as the gap between items.
    /// The gaps are distributed evenly
    SpaceEvenly,
    /// The gap between the first and last items is exactly HALF the gap between items.
    /// The gaps are distributed evenly in proportion to these ratios.
    SpaceAround,
}

/// Sets the distribution of space between and around content items
/// For Flexbox it controls alignment in the main axis
/// For Grid it controls alignment in the inline axis
///
/// [MDN](https://developer.mozilla.org/en-US/docs/Web/CSS/justify-content)
pub type JustifyContent = AlignContent;

/// Sets the layout used for the children of this node
///
/// The default values depends on on which feature flags are enabled. The order of precedence is: Flex, Grid, Block, None.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize, JsonSchema)]
// Copy of taffy::style type of the same name, to derive JsonSchema.
pub enum Display {
    /// The children will follow the block layout algorithm
    Block,
    /// The children will follow the flexbox layout algorithm
    #[default]
    Flex,
    /// The children will follow the CSS Grid layout algorithm
    Grid,
    /// The children will not be laid out, and will follow absolute positioning
    None,
}

/// Controls whether flex items are forced onto one line or can wrap onto multiple lines.
///
/// Defaults to [`FlexWrap::NoWrap`]
///
/// [Specification](https://www.w3.org/TR/css-flexbox-1/#flex-wrap-property)
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize, JsonSchema)]
// Copy of taffy::style type of the same name, to derive JsonSchema.
pub enum FlexWrap {
    /// Items will not wrap and stay on a single line
    #[default]
    NoWrap,
    /// Items will wrap according to this item's [`FlexDirection`]
    Wrap,
    /// Items will wrap in the opposite direction to this item's [`FlexDirection`]
    WrapReverse,
}

/// The direction of the flexbox layout main axis.
///
/// There are always two perpendicular layout axes: main (or primary) and cross (or secondary).
/// Adding items will cause them to be positioned adjacent to each other along the main axis.
/// By varying this value throughout your tree, you can create complex axis-aligned layouts.
///
/// Items are always aligned relative to the cross axis, and justified relative to the main axis.
///
/// The default behavior is [`FlexDirection::Row`].
///
/// [Specification](https://www.w3.org/TR/css-flexbox-1/#flex-direction-property)
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize, JsonSchema)]
// Copy of taffy::style type of the same name, to derive JsonSchema.
pub enum FlexDirection {
    /// Defines +x as the main axis
    ///
    /// Items will be added from left to right in a row.
    #[default]
    Row,
    /// Defines +y as the main axis
    ///
    /// Items will be added from top to bottom in a column.
    Column,
    /// Defines -x as the main axis
    ///
    /// Items will be added from right to left in a row.
    RowReverse,
    /// Defines -y as the main axis
    ///
    /// Items will be added from bottom to top in a column.
    ColumnReverse,
}

/// How children overflowing their container should affect layout
///
/// In CSS the primary effect of this property is to control whether contents of a parent container that overflow that container should
/// be displayed anyway, be clipped, or trigger the container to become a scroll container. However it also has secondary effects on layout,
/// the main ones being:
///
///   - The automatic minimum size Flexbox/CSS Grid items with non-`Visible` overflow is `0` rather than being content based
///   - `Overflow::Scroll` nodes have space in the layout reserved for a scrollbar (width controlled by the `scrollbar_width` property)
///
/// In Taffy, we only implement the layout related secondary effects as we are not concerned with drawing/painting. The amount of space reserved for
/// a scrollbar is controlled by the `scrollbar_width` property. If this is `0` then `Scroll` behaves identically to `Hidden`.
///
/// <https://developer.mozilla.org/en-US/docs/Web/CSS/overflow>
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize, JsonSchema)]
// Copy of taffy::style type of the same name, to derive JsonSchema.
pub enum Overflow {
    /// The automatic minimum size of this node as a flexbox/grid item should be based on the size of its content.
    /// Content that overflows this node *should* contribute to the scroll region of its parent.
    #[default]
    Visible,
    /// The automatic minimum size of this node as a flexbox/grid item should be based on the size of its content.
    /// Content that overflows this node should *not* contribute to the scroll region of its parent.
    Clip,
    /// The automatic minimum size of this node as a flexbox/grid item should be `0`.
    /// Content that overflows this node should *not* contribute to the scroll region of its parent.
    Hidden,
    /// The automatic minimum size of this node as a flexbox/grid item should be `0`. Additionally, space should be reserved
    /// for a scrollbar. The amount of space reserved is controlled by the `scrollbar_width` property.
    /// Content that overflows this node should *not* contribute to the scroll region of its parent.
    Scroll,
}

/// The positioning strategy for this item.
///
/// This controls both how the origin is determined for the [`Style::position`] field,
/// and whether or not the item will be controlled by flexbox's layout algorithm.
///
/// WARNING: this enum follows the behavior of [CSS's `position` property](https://developer.mozilla.org/en-US/docs/Web/CSS/position),
/// which can be unintuitive.
///
/// [`Position::Relative`] is the default value, in contrast to the default behavior in CSS.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize, JsonSchema)]
// Copy of taffy::style type of the same name, to derive JsonSchema.
pub enum Position {
    /// The offset is computed relative to the final position given by the layout algorithm.
    /// Offsets do not affect the position of any other items; they are effectively a correction factor applied at the end.
    #[default]
    Relative,
    /// The offset is computed relative to this item's closest positioned ancestor, if any.
    /// Otherwise, it is placed relative to the origin.
    /// No space is created for the item in the page layout, and its size will not be altered.
    ///
    /// WARNING: to opt-out of layouting entirely, you must use [`Display::None`] instead on your [`Style`] object.
    Absolute,
}

impl From<AlignItems> for taffy::style::AlignItems {
    fn from(value: AlignItems) -> Self {
        match value {
            AlignItems::Start => Self::START,
            AlignItems::End => Self::END,
            AlignItems::FlexStart => Self::FLEX_START,
            AlignItems::FlexEnd => Self::FLEX_END,
            AlignItems::Center => Self::CENTER,
            AlignItems::Baseline => Self::BASELINE,
            AlignItems::Stretch => Self::STRETCH,
        }
    }
}

impl From<AlignContent> for taffy::style::AlignContent {
    fn from(value: AlignContent) -> Self {
        match value {
            AlignContent::Start => Self::START,
            AlignContent::End => Self::END,
            AlignContent::FlexStart => Self::FLEX_START,
            AlignContent::FlexEnd => Self::FLEX_END,
            AlignContent::Center => Self::CENTER,
            AlignContent::Stretch => Self::STRETCH,
            AlignContent::SpaceBetween => Self::SPACE_BETWEEN,
            AlignContent::SpaceEvenly => Self::SPACE_EVENLY,
            AlignContent::SpaceAround => Self::SPACE_AROUND,
        }
    }
}

macro_rules! into_taffy_style {
    ($name:ident, $($variant:ident),+) => {
        impl From<$name> for taffy::style::$name {
            fn from(value: $name) -> Self {
                match value {
                    $($name::$variant => Self::$variant,)+
                }
            }
        }
    };
}

into_taffy_style!(Display, Block, Flex, Grid, None);
into_taffy_style!(FlexWrap, NoWrap, Wrap, WrapReverse);
into_taffy_style!(FlexDirection, Row, Column, RowReverse, ColumnReverse);
into_taffy_style!(Overflow, Visible, Clip, Hidden, Scroll);
into_taffy_style!(Position, Relative, Absolute);

#[cfg(test)]
mod tests {
    use crate::{Styled, blue, green, hsla, px, red, yellow};

    #[test]
    fn opaque_match_over_dimmed_text_keeps_its_own_opacity() {
        let base = TextStyle::default();
        let dimmed = HighlightStyle {
            fade_out: Some(0.5),
            ..Default::default()
        };
        let matched = HighlightStyle::color(blue());
        let faded_match = HighlightStyle {
            fade_out: Some(0.25),
            ..matched
        };

        let mut runs =
            combine_highlights([(0..12, dimmed)], [(2..7, matched), (8..11, faded_match)])
                .map(|(range, highlight)| (range, base.clone().highlight(highlight).color));

        let dimmed_color = base.clone().highlight(dimmed).color;
        assert_eq!(runs.next(), Some((0..2, dimmed_color)));
        assert_eq!(runs.next(), Some((2..7, blue())));
        assert_eq!(runs.next(), Some((7..8, dimmed_color)));
        assert_eq!(runs.next(), Some((8..11, blue().alpha(0.75))));
        assert_eq!(runs.next(), Some((11..12, dimmed_color)));
        assert_eq!(runs.next(), None);
    }

    use super::*;

    #[test]
    fn opaque_background_requires_visible_style_and_full_coverage() {
        use crate::{checkerboard, linear_color_stop, linear_gradient, pattern_slash};

        let mut style = Style::default();
        assert!(!style.has_opaque_background());
        style.background = Some(red().into());
        assert!(style.has_opaque_background());

        style.display = Display::None;
        assert!(!style.has_opaque_background());
        style.display = Display::Flex;
        style.visibility = Visibility::Hidden;
        assert!(!style.has_opaque_background());
        style.visibility = Visibility::Visible;
        for opacity in [-1., 0., 0.5, f32::NAN] {
            style.opacity = Some(opacity);
            assert!(!style.has_opaque_background());
        }
        style.opacity = Some(1.);
        assert!(style.has_opaque_background());

        let gradient =
            |a, b| linear_gradient(90., linear_color_stop(a, 0.), linear_color_stop(b, 1.));
        style.background = Some(gradient(red(), blue()).into());
        assert!(style.has_opaque_background());
        for background in [
            Background::from(red().opacity(0.)),
            red().opacity(0.5).into(),
            red().opacity(f32::NAN).into(),
            gradient(red().opacity(0.5), blue()),
            gradient(red(), blue().opacity(0.)),
            pattern_slash(red(), 2., 1.),
            pattern_slash(red(), 2., 0.),
            checkerboard(red(), 4.),
        ] {
            style.background = Some(background.into());
            assert!(!style.has_opaque_background(), "{background:?}");
        }
    }

    #[test]
    fn test_basic_highlight_style_combination() {
        let style_a = HighlightStyle::default();
        let style_b = HighlightStyle::default();
        let style_a = style_a.highlight(style_b);
        assert_eq!(
            style_a,
            HighlightStyle::default(),
            "Combining empty styles should not produce a non-empty style."
        );

        let translucent_red = red().alpha(0.5);
        let translucent_blue = blue().alpha(0.25);
        let style_b = HighlightStyle {
            color: Some(translucent_red),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(2.),
                color: Some(blue()),
            }),
            fade_out: Some(0.),
            font_style: Some(FontStyle::Italic),
            font_weight: Some(FontWeight(300.)),
            background_color: Some(yellow()),
            underline: Some(UnderlineStyle {
                thickness: px(2.),
                color: Some(red()),
                wavy: true,
            }),
        };
        let expected_style = style_b;

        let style_a = style_a.highlight(style_b);
        assert_eq!(
            style_a, expected_style,
            "Blending an empty style with another style should return the other style"
        );

        let style_b = style_b.highlight(Default::default());
        assert_eq!(
            style_b, expected_style,
            "Blending a style with an empty style should not change the style."
        );

        let style_c = expected_style;

        let style_d = HighlightStyle {
            color: Some(translucent_blue),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(4.),
                color: Some(crate::red()),
            }),
            fade_out: Some(0.),
            font_style: Some(FontStyle::Oblique),
            font_weight: Some(FontWeight(800.)),
            background_color: Some(green()),
            underline: Some(UnderlineStyle {
                thickness: px(4.),
                color: None,
                wavy: false,
            }),
        };

        let blended = Rgba {
            r: 0.6,
            g: 0.0,
            b: 0.4,
            a: 0.625,
        };
        let expected_style = HighlightStyle {
            color: Some(blended.into()),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(4.),
                color: Some(red()),
            }),
            // TODO this does not seem right
            fade_out: Some(0.),
            font_style: Some(FontStyle::Oblique),
            font_weight: Some(FontWeight(800.)),
            background_color: Some(green()),
            underline: Some(UnderlineStyle {
                thickness: px(4.),
                color: None,
                wavy: false,
            }),
        };

        let style_c = style_c.highlight(style_d);
        assert_eq!(
            style_c, expected_style,
            "Blending styles should blend properties where possible and override all others"
        );

        let purple = Rgba {
            r: 0.75,
            g: 0.0,
            b: 0.25,
            a: 1.0,
        };
        let muted_red = hsla(0.0, 0.4, 0.5, 0.5);
        for (base, overlay, expected) in [
            (red(), translucent_blue, purple.into()),
            (red().alpha(0.0), muted_red, muted_red),
            (red().alpha(0.0), blue().alpha(0.0), red().alpha(0.0)),
            (translucent_red, blue().alpha(0.0), translucent_red),
            (translucent_red, blue(), blue()),
        ] {
            let result = HighlightStyle::color(base).highlight(HighlightStyle::color(overlay));
            assert_eq!(result.color, Some(expected), "{overlay:?} over {base:?}");
        }
    }

    #[test]
    fn test_text_style_highlight_composites_over_text_color() {
        let style = TextStyle {
            color: red().alpha(0.5),
            ..Default::default()
        };
        let expected = Rgba {
            r: 0.6,
            g: 0.0,
            b: 0.4,
            a: 0.625,
        };
        assert_eq!(
            style.highlight(blue().alpha(0.25)).color,
            Hsla::from(expected)
        );
    }

    #[test]
    fn test_overlapping_highlights_compound_fade_out() {
        let fade = |factor| HighlightStyle {
            fade_out: Some(factor),
            ..Default::default()
        };
        // Each factor fades what the other one leaves, in either order.
        let factors = [(0.25, 0.5), (0.5, 0.25), (0., 0.5), (0.25, 1.)].map(|(first, second)| {
            combine_highlights([(0..1, fade(first))], [(0..1, fade(second))])
                .filter_map(|(_, style)| style.fade_out)
                .collect::<Vec<_>>()
        });
        assert_eq!(factors, [[0.625], [0.625], [0.5], [1.]]);
    }

    #[test]
    fn combine_highlights_applies_later_highlights_last() {
        let colors = [red(), green(), blue(), yellow()];
        for first in colors {
            for second in colors {
                for third in colors {
                    let combined = combine_highlights(
                        [(0..4, first.into()), (0..4, second.into())],
                        [(0..4, third.into())],
                    )
                    .collect::<Vec<_>>();
                    assert_eq!(combined, [(0..4, third.into())]);
                }
            }
        }
    }

    #[test]
    fn test_combine_highlights() {
        assert_eq!(
            combine_highlights(
                [
                    (0..5, green().into()),
                    (4..10, FontWeight::BOLD.into()),
                    (15..20, yellow().into()),
                ],
                [
                    (2..6, FontStyle::Italic.into()),
                    (1..3, blue().into()),
                    (21..23, red().into()),
                ]
            )
            .collect::<Vec<_>>(),
            [
                (
                    0..1,
                    HighlightStyle {
                        color: Some(green()),
                        ..Default::default()
                    }
                ),
                (
                    1..2,
                    HighlightStyle {
                        color: Some(blue()),
                        ..Default::default()
                    }
                ),
                (
                    2..3,
                    HighlightStyle {
                        color: Some(blue()),
                        font_style: Some(FontStyle::Italic),
                        ..Default::default()
                    }
                ),
                (
                    3..4,
                    HighlightStyle {
                        color: Some(green()),
                        font_style: Some(FontStyle::Italic),
                        ..Default::default()
                    }
                ),
                (
                    4..5,
                    HighlightStyle {
                        color: Some(green()),
                        font_weight: Some(FontWeight::BOLD),
                        font_style: Some(FontStyle::Italic),
                        ..Default::default()
                    }
                ),
                (
                    5..6,
                    HighlightStyle {
                        font_weight: Some(FontWeight::BOLD),
                        font_style: Some(FontStyle::Italic),
                        ..Default::default()
                    }
                ),
                (
                    6..10,
                    HighlightStyle {
                        font_weight: Some(FontWeight::BOLD),
                        ..Default::default()
                    }
                ),
                (
                    15..20,
                    HighlightStyle {
                        color: Some(yellow()),
                        ..Default::default()
                    }
                ),
                (
                    21..23,
                    HighlightStyle {
                        color: Some(red()),
                        ..Default::default()
                    }
                )
            ]
        );
    }

    #[test]
    fn test_combine_highlights_applies_overlaps_in_argument_order() {
        let highlights = combine_highlights(
            [(0..1, red().into()), (2..8, red().into())],
            [(10..11, red().into()), (2..8, blue().into())],
        )
        .collect::<Vec<_>>();

        assert_eq!(
            highlights,
            [
                (0..1, red().into()),
                (2..8, blue().into()),
                (10..11, red().into()),
            ]
        );
    }

    #[test]
    fn combine_highlights_preserves_order_across_deep_overlaps() {
        let base = HighlightStyle {
            color: Some(red()),
            fade_out: Some(0.5),
            ..Default::default()
        };
        let overlay = HighlightStyle {
            color: Some(blue()),
            font_weight: Some(FontWeight::BOLD),
            fade_out: Some(0.5),
            ..Default::default()
        };
        let nested = (1..=8).map(|i| (i..18 - i, HighlightStyle::default()));
        let result = combine_highlights(
            iter::once((0..18, base)).chain(nested),
            [(8..10, overlay), (9..9, overlay), (10..11, overlay)],
        )
        .collect::<Vec<_>>();

        assert_eq!(result.len(), 17);
        assert_eq!(result[7], (7..8, base));
        assert_eq!(result[8], (8..10, base.highlight(overlay)));
        assert_eq!(result[9], (10..11, base.highlight(overlay)));
        assert_eq!(result[10], (11..12, base));
    }

    #[test]
    fn test_text_style_refinement() {
        let mut style = Style::default();
        style.refine(&StyleRefinement::default().text_size(px(20.0)));
        style.refine(&StyleRefinement::default().font_weight(FontWeight::SEMIBOLD));

        assert_eq!(
            Some(AbsoluteLength::from(px(20.0))),
            style.text_style().unwrap().font_size
        );

        assert_eq!(
            Some(FontWeight::SEMIBOLD),
            style.text_style().unwrap().font_weight
        );
    }

    #[test]
    fn object_fit_handles_empty_images() {
        let origin = point(px(10.), px(20.));
        let bounds = Bounds::new(origin, size(px(100.), px(100.)));
        let empty = Bounds::new(bounds.center(), Size::default());
        let collapsed = Bounds::new(origin, Size::default());

        for image in [
            size(px(0.), px(0.)),
            size(px(0.), px(50.)),
            size(px(50.), px(0.)),
        ] {
            assert_eq!(ObjectFit::Contain.fit(bounds, image), empty);
            assert_eq!(ObjectFit::Cover.fit(bounds, image), empty);
            assert_eq!(ObjectFit::ScaleDown.fit(collapsed, image), collapsed);
        }
        for fit in [ObjectFit::Contain, ObjectFit::Cover, ObjectFit::ScaleDown] {
            assert_eq!(fit.fit(bounds, size(px(-1.), px(50.))), collapsed);
        }
        assert_eq!(
            ObjectFit::ScaleDown.fit(collapsed, size(px(-1.), px(50.))),
            collapsed
        );
        let narrow = size(px(0.), px(50.));
        assert_eq!(
            ObjectFit::ScaleDown.fit(bounds, narrow),
            Bounds::new(point(px(60.), px(45.)), narrow)
        );
    }

    #[test]
    fn for_layout_matches_refined_style_on_all_layout_fields() {
        let mut seed: u64 = 0x51a7_9c3d_1234_5678;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let pick_length = |n: u64| match n % 4 {
            0 => None,
            1 => Some(Length::Auto),
            2 => Some(px((n % 100) as f32).into()),
            _ => Some(Length::Definite(DefiniteLength::Fraction(
                ((n % 10) as f32) / 10.0,
            ))),
        };
        let pick_definite = |n: u64| match n % 3 {
            0 => None,
            1 => Some(px((n % 50) as f32).into()),
            _ => Some(DefiniteLength::Fraction(((n % 10) as f32) / 10.0)),
        };
        let pick_abs = |n: u64| match n % 3 {
            0 => None,
            1 => Some(px((n % 20) as f32).into()),
            _ => Some(rems(((n % 4) as f32) * 0.5).into()),
        };

        for case in 0..258 {
            let mut r = StyleRefinement::default();
            if case == 0 {
                // All defaults
            } else if case == 1 {
                // Every layout AND visual/text field populated
                r.display = Some(Display::Grid);
                r.visibility = Some(Visibility::Hidden);
                r.overflow = PointRefinement {
                    x: Some(Overflow::Scroll),
                    y: Some(Overflow::Hidden),
                };
                r.allow_concurrent_scroll = Some(true);
                r.restrict_scroll_to_axis = Some(true);
                r.scrollbar_width = Some(px(12.).into());
                r.position = Some(Position::Absolute);
                r.inset = EdgesRefinement {
                    top: Some(px(3.).into()),
                    right: Some(px(3.).into()),
                    bottom: Some(px(3.).into()),
                    left: Some(px(3.).into()),
                };
                r.margin = EdgesRefinement {
                    top: Some(px(4.).into()),
                    right: Some(px(4.).into()),
                    bottom: Some(px(4.).into()),
                    left: Some(px(4.).into()),
                };
                r.padding = EdgesRefinement {
                    top: Some(px(5.).into()),
                    right: Some(px(5.).into()),
                    bottom: Some(px(5.).into()),
                    left: Some(px(5.).into()),
                };
                r.border_widths = EdgesRefinement {
                    top: Some(px(2.).into()),
                    right: Some(px(2.).into()),
                    bottom: Some(px(2.).into()),
                    left: Some(px(2.).into()),
                };
                r.size = SizeRefinement {
                    width: Some(px(80.).into()),
                    height: Some(px(80.).into()),
                };
                r.min_size = SizeRefinement {
                    width: Some(px(20.).into()),
                    height: Some(px(20.).into()),
                };
                r.max_size = SizeRefinement {
                    width: Some(px(200.).into()),
                    height: Some(px(200.).into()),
                };
                r.aspect_ratio = Some(1.5);
                r.gap = SizeRefinement {
                    width: Some(px(6.).into()),
                    height: Some(px(6.).into()),
                };
                r.align_items = Some(AlignItems::Center);
                r.align_self = Some(AlignSelf::FlexEnd);
                r.align_content = Some(AlignContent::SpaceBetween);
                r.justify_content = Some(JustifyContent::SpaceAround);
                r.flex_direction = Some(FlexDirection::ColumnReverse);
                r.flex_wrap = Some(FlexWrap::Wrap);
                r.flex_grow = Some(2.0);
                r.flex_shrink = Some(0.5);
                r.flex_basis = Some(px(40.).into());
                r.background = Some(crate::red().into());
                r.border_color = Some(crate::blue());
                r.border_style = Some(BorderStyle::Dashed);
                r.corner_radii = CornersRefinement {
                    top_left: Some(px(8.).into()),
                    top_right: Some(px(8.).into()),
                    bottom_right: Some(px(8.).into()),
                    bottom_left: Some(px(8.).into()),
                };
                r.box_shadow = Some(vec![BoxShadow::new(px(1.), px(2.), crate::black())]);
                r.text.color = Some(crate::green());
                r.text.font_family = Some("Inter".into());
                r.mouse_cursor = Some(CursorStyle::PointingHand);
                r.opacity = Some(0.5);
                r.grid_cols = Some(GridTemplate {
                    repeat: 3,
                    min_size: GridTemplateMinSize::MinContent,
                });
                r.grid_rows = Some(GridTemplate {
                    repeat: 2,
                    min_size: GridTemplateMinSize::MaxContent,
                });
                r.grid_location = Some(GridLocation {
                    row: crate::GridPlacement::Line(1)..crate::GridPlacement::Span(2),
                    column: crate::GridPlacement::Auto..crate::GridPlacement::Line(3),
                });
            } else {
                r.display = match next_u64() % 4 {
                    0 => None,
                    1 => Some(Display::Block),
                    2 => Some(Display::Flex),
                    _ => Some(Display::None),
                };
                r.overflow = PointRefinement {
                    x: match next_u64() % 4 {
                        0 => None,
                        1 => Some(Overflow::Visible),
                        2 => Some(Overflow::Hidden),
                        _ => Some(Overflow::Scroll),
                    },
                    y: match next_u64() % 4 {
                        0 => None,
                        1 => Some(Overflow::Visible),
                        2 => Some(Overflow::Clip),
                        _ => Some(Overflow::Scroll),
                    },
                };
                r.scrollbar_width = pick_abs(next_u64());
                r.position = (next_u64() % 2 == 0).then_some(Position::Absolute);
                r.inset = EdgesRefinement {
                    top: pick_length(next_u64()),
                    right: pick_length(next_u64()),
                    bottom: pick_length(next_u64()),
                    left: pick_length(next_u64()),
                };
                r.margin = EdgesRefinement {
                    top: pick_length(next_u64()),
                    right: pick_length(next_u64()),
                    bottom: pick_length(next_u64()),
                    left: pick_length(next_u64()),
                };
                r.padding = EdgesRefinement {
                    top: pick_definite(next_u64()),
                    right: pick_definite(next_u64()),
                    bottom: pick_definite(next_u64()),
                    left: pick_definite(next_u64()),
                };
                r.border_widths = EdgesRefinement {
                    top: pick_abs(next_u64()),
                    right: pick_abs(next_u64()),
                    bottom: pick_abs(next_u64()),
                    left: pick_abs(next_u64()),
                };
                r.size = SizeRefinement {
                    width: pick_length(next_u64()),
                    height: pick_length(next_u64()),
                };
                r.min_size = SizeRefinement {
                    width: pick_length(next_u64()),
                    height: pick_length(next_u64()),
                };
                r.max_size = SizeRefinement {
                    width: pick_length(next_u64()),
                    height: pick_length(next_u64()),
                };
                r.aspect_ratio = (next_u64() % 3 == 0).then(|| ((next_u64() % 10) + 1) as f32);
                r.gap = SizeRefinement {
                    width: pick_definite(next_u64()),
                    height: pick_definite(next_u64()),
                };
                r.align_items = (next_u64() % 2 == 0).then_some(AlignItems::Stretch);
                r.align_self = (next_u64() % 2 == 0).then_some(AlignSelf::Center);
                r.align_content = (next_u64() % 2 == 0).then_some(AlignContent::FlexStart);
                r.justify_content = (next_u64() % 2 == 0).then_some(JustifyContent::End);
                r.flex_direction = (next_u64() % 2 == 0).then_some(FlexDirection::Column);
                r.flex_wrap = (next_u64() % 2 == 0).then_some(FlexWrap::WrapReverse);
                r.flex_grow = (next_u64() % 2 == 0).then(|| (next_u64() % 5) as f32);
                r.flex_shrink = (next_u64() % 2 == 0).then(|| (next_u64() % 3) as f32);
                r.flex_basis = pick_length(next_u64());
                r.grid_cols = (next_u64() % 3 == 0).then_some(GridTemplate {
                    repeat: 4,
                    min_size: GridTemplateMinSize::MinContent,
                });
                r.grid_rows = (next_u64() % 3 == 0).then_some(GridTemplate {
                    repeat: 2,
                    min_size: GridTemplateMinSize::MaxContent,
                });
                if next_u64() % 2 == 0 {
                    r.background = Some(crate::red().into());
                    r.box_shadow = Some(vec![BoxShadow::new(px(1.), px(1.), crate::black())]);
                    r.text.color = Some(crate::blue());
                }
            }

            let expected = Style::default().refined(r.clone());
            let actual = Style::for_layout(&r);

            assert_eq!(actual.display, expected.display, "case {case}");
            assert_eq!(actual.overflow, expected.overflow, "case {case}");
            assert_eq!(
                actual.scrollbar_width, expected.scrollbar_width,
                "case {case}"
            );
            assert_eq!(actual.position, expected.position, "case {case}");
            assert_eq!(actual.inset, expected.inset, "case {case}");
            assert_eq!(actual.margin, expected.margin, "case {case}");
            assert_eq!(actual.padding, expected.padding, "case {case}");
            assert_eq!(actual.border_widths, expected.border_widths, "case {case}");
            assert_eq!(actual.size, expected.size, "case {case}");
            assert_eq!(actual.min_size, expected.min_size, "case {case}");
            assert_eq!(actual.max_size, expected.max_size, "case {case}");
            assert_eq!(actual.aspect_ratio, expected.aspect_ratio, "case {case}");
            assert_eq!(actual.gap, expected.gap, "case {case}");
            assert_eq!(actual.align_items, expected.align_items, "case {case}");
            assert_eq!(actual.align_self, expected.align_self, "case {case}");
            assert_eq!(actual.align_content, expected.align_content, "case {case}");
            assert_eq!(
                actual.justify_content, expected.justify_content,
                "case {case}"
            );
            assert_eq!(
                actual.flex_direction, expected.flex_direction,
                "case {case}"
            );
            assert_eq!(actual.flex_wrap, expected.flex_wrap, "case {case}");
            assert_eq!(actual.flex_grow, expected.flex_grow, "case {case}");
            assert_eq!(actual.flex_shrink, expected.flex_shrink, "case {case}");
            assert_eq!(actual.flex_basis, expected.flex_basis, "case {case}");
            assert_eq!(actual.grid_rows, expected.grid_rows, "case {case}");
            assert_eq!(actual.grid_cols, expected.grid_cols, "case {case}");
            assert_eq!(actual.grid_location, expected.grid_location, "case {case}");

            // Visual/text fields must not be cloned into the layout-only style.
            assert!(actual.background.is_none(), "case {case}");
            assert!(actual.box_shadow.is_empty(), "case {case}");
            assert!(!actual.text.is_some(), "case {case}");
        }
    }

    #[test]
    fn assign_refined_from_matches_refine_across_all_fields() {
        let mut seed: u64 = 0x7e57_571e_abcd_1234;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let families: [SharedString; 3] = [
            "Inter".into(),
            "IBM Plex Mono".into(),
            SharedString::from(String::from("OwnedFamily")),
        ];
        let features = [
            FontFeatures::default(),
            FontFeatures::disable_ligatures(),
            FontFeatures::default(),
        ];
        let fallbacks = [
            None,
            Some(FontFallbacks::from_fonts(vec!["Arial".into()])),
            Some(FontFallbacks::from_fonts(vec!["Georgia".into()])),
        ];
        let overflows = [
            None,
            Some(TextOverflow::Truncate("...".into())),
            Some(TextOverflow::TruncateStart("..".into())),
            Some(TextOverflow::TruncateMiddle("~".into())),
        ];
        let aligns = [TextAlign::Left, TextAlign::Center, TextAlign::Right];
        let whites = [WhiteSpace::Normal, WhiteSpace::Nowrap];
        let colors = [crate::black(), crate::red(), crate::blue(), crate::green()];

        let mut random_refinement = || TextStyleRefinement {
            color: (next_u64() % 2 == 0).then(|| colors[(next_u64() % 4) as usize]),
            font_family: (next_u64() % 2 == 0).then(|| families[(next_u64() % 3) as usize].clone()),
            font_features: (next_u64() % 2 == 0)
                .then(|| features[(next_u64() % 3) as usize].clone()),
            font_fallbacks: (next_u64() % 2 == 0)
                .then(|| fallbacks[(next_u64() % 3) as usize].clone())
                .flatten(),
            font_size: (next_u64() % 2 == 0).then(|| px((10 + next_u64() % 20) as f32).into()),
            line_height: (next_u64() % 2 == 0)
                .then(|| DefiniteLength::Fraction(1.0 + (next_u64() % 10) as f32 * 0.1)),
            font_weight: (next_u64() % 2 == 0)
                .then(|| FontWeight(300. + (next_u64() % 5) as f32 * 100.)),
            font_style: (next_u64() % 2 == 0).then(|| {
                if next_u64() % 2 == 0 {
                    FontStyle::Normal
                } else {
                    FontStyle::Italic
                }
            }),
            background_color: (next_u64() % 2 == 0).then(|| colors[(next_u64() % 4) as usize]),
            underline: (next_u64() % 2 == 0).then(|| UnderlineStyle {
                color: Some(colors[(next_u64() % 4) as usize]),
                thickness: px(1.5),
                wavy: next_u64() % 2 == 0,
            }),
            strikethrough: (next_u64() % 2 == 0).then(|| StrikethroughStyle {
                color: Some(colors[(next_u64() % 4) as usize]),
                thickness: px(1.),
            }),
            white_space: (next_u64() % 2 == 0).then(|| whites[(next_u64() % 2) as usize]),
            text_overflow: (next_u64() % 2 == 0)
                .then(|| overflows[(next_u64() % 4) as usize].clone())
                .flatten(),
            text_align: (next_u64() % 2 == 0).then(|| aligns[(next_u64() % 3) as usize]),
            line_clamp: (next_u64() % 2 == 0).then(|| (next_u64() % 5 + 1) as usize),
        };

        let mut reused = TextStyle::default();
        for case in 0..500 {
            let base = TextStyle::default().refined(random_refinement());
            let refinement = random_refinement();
            let expected = base.clone().refined(refinement.clone());
            reused.assign_refined_from(&base, &refinement);
            assert_eq!(reused, expected, "case {case}");
            assert!(
                reused.matches_refined(&base, &refinement),
                "matches_refined true case {case}"
            );
            // Perturb individual fields and confirm matches_refined detects mismatches.
            let mut perturbed = reused.clone();
            perturbed.color = if perturbed.color == crate::red() {
                crate::blue()
            } else {
                crate::red()
            };
            assert!(!perturbed.matches_refined(&base, &refinement));
            let mut perturbed = reused.clone();
            perturbed.font_size = px(99.).into();
            assert!(!perturbed.matches_refined(&base, &refinement));
            let mut perturbed = reused.clone();
            perturbed.text_align = match perturbed.text_align {
                TextAlign::Left => TextAlign::Right,
                _ => TextAlign::Left,
            };
            assert!(!perturbed.matches_refined(&base, &refinement));
            let mut perturbed = reused.clone();
            perturbed.font_family = "UnmatchedFamily".into();
            assert!(!perturbed.matches_refined(&base, &refinement));
            let mut perturbed = reused.clone();
            perturbed.line_clamp = Some(perturbed.line_clamp.unwrap_or(0) + 1);
            assert!(!perturbed.matches_refined(&base, &refinement));
        }

        // Clearing optional fields from a populated reused slot must not retain stale values.
        let populated = TextStyle::default().refined(TextStyleRefinement {
            font_fallbacks: fallbacks[1].clone(),
            text_overflow: overflows[1].clone(),
            background_color: Some(crate::red()),
            underline: Some(UnderlineStyle {
                thickness: px(2.),
                ..Default::default()
            }),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(2.),
                ..Default::default()
            }),
            line_clamp: Some(3),
            ..Default::default()
        });
        reused.assign_refined_from(&populated, &TextStyleRefinement::default());
        assert_eq!(reused, populated);
        let bare = TextStyle::default();
        reused.assign_refined_from(&bare, &TextStyleRefinement::default());
        assert_eq!(reused, bare);
        assert!(reused.font_fallbacks.is_none());
        assert!(reused.text_overflow.is_none());
        assert!(reused.line_clamp.is_none());
    }

    /// Degenerate dimensions (zero, negative, NaN, infinite) must yield an
    /// empty rect at the bounds origin instead of NaN or infinite bounds.
    fn assert_empty_at_origin(bounds: Bounds<Pixels>, origin: Point<Pixels>, context: &str) {
        assert_eq!(
            bounds.origin, origin,
            "{context}: expected origin {origin:?}, got {:?}",
            bounds.origin
        );
        assert_eq!(
            bounds.size,
            size(px(0.), px(0.)),
            "{context}: expected zero size, got {:?}",
            bounds.size
        );
    }

    #[test]
    fn object_fit_zero_image_dimensions_yield_empty_bounds() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(100.)));
        let fits = [
            ("Fill", ObjectFit::Fill),
            ("Contain", ObjectFit::Contain),
            ("Cover", ObjectFit::Cover),
            ("ScaleDown", ObjectFit::ScaleDown),
            ("None", ObjectFit::None),
        ];

        for (name, fit) in fits {
            let result = fit.get_bounds(bounds, size(DevicePixels(0), DevicePixels(0)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image=(0,0)"));

            let result = fit.get_bounds(bounds, size(DevicePixels(0), DevicePixels(100)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image=(0,100)"));

            let result = fit.get_bounds(bounds, size(DevicePixels(100), DevicePixels(0)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image=(100,0)"));
        }
    }

    #[test]
    fn object_fit_zero_bounds_dimensions_yield_empty_bounds() {
        let fits = [
            ("Fill", ObjectFit::Fill),
            ("Contain", ObjectFit::Contain),
            ("Cover", ObjectFit::Cover),
            ("ScaleDown", ObjectFit::ScaleDown),
            ("None", ObjectFit::None),
        ];
        let image_size = size(DevicePixels(100), DevicePixels(100));

        for (name, fit) in fits {
            let bounds = Bounds::new(point(px(10.), px(20.)), size(px(0.), px(0.)));
            let result = fit.get_bounds(bounds, image_size);
            assert_empty_at_origin(result, bounds.origin, &format!("{name} bounds=(0,0)"));

            let bounds = Bounds::new(point(px(10.), px(20.)), size(px(0.), px(100.)));
            let result = fit.get_bounds(bounds, image_size);
            assert_empty_at_origin(result, bounds.origin, &format!("{name} bounds=(0,100)"));

            let bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(0.)));
            let result = fit.get_bounds(bounds, image_size);
            assert_empty_at_origin(result, bounds.origin, &format!("{name} bounds=(100,0)"));
        }
    }

    #[test]
    fn object_fit_negative_device_pixels_are_clamped_to_zero() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(100.)));
        let fits = [
            ("Fill", ObjectFit::Fill),
            ("Contain", ObjectFit::Contain),
            ("Cover", ObjectFit::Cover),
            ("ScaleDown", ObjectFit::ScaleDown),
            ("None", ObjectFit::None),
        ];

        for (name, fit) in fits {
            // Negative dimensions must behave identically to zero dimensions,
            // not wrap around to huge positive values via u32 conversion.
            let negative = fit.get_bounds(bounds, size(DevicePixels(-10), DevicePixels(100)));
            let zero = fit.get_bounds(bounds, size(DevicePixels(0), DevicePixels(100)));
            assert_eq!(
                negative, zero,
                "{name}: DevicePixels(-10) should clamp to 0, not wrap via u32"
            );

            let negative = fit.get_bounds(bounds, size(DevicePixels(100), DevicePixels(-10)));
            let zero = fit.get_bounds(bounds, size(DevicePixels(100), DevicePixels(0)));
            assert_eq!(
                negative, zero,
                "{name}: DevicePixels(-10) height should clamp to 0"
            );

            let negative = fit.get_bounds(bounds, size(DevicePixels(-10), DevicePixels(-10)));
            let zero = fit.get_bounds(bounds, size(DevicePixels(0), DevicePixels(0)));
            assert_eq!(
                negative, zero,
                "{name}: both negative should clamp to (0,0)"
            );
        }
    }

    #[test]
    fn object_fit_non_finite_dimensions_yield_empty_bounds() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(100.)));
        let fits = [
            ("Fill", ObjectFit::Fill),
            ("Contain", ObjectFit::Contain),
            ("Cover", ObjectFit::Cover),
            ("ScaleDown", ObjectFit::ScaleDown),
            ("None", ObjectFit::None),
        ];

        for (name, fit) in fits {
            let result = fit.fit(bounds, size(px(f32::NAN), px(100.)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image width NaN"));

            let result = fit.fit(bounds, size(px(100.), px(f32::NAN)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image height NaN"));

            let result = fit.fit(bounds, size(px(f32::INFINITY), px(100.)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image width inf"));

            let result = fit.fit(bounds, size(px(100.), px(f32::INFINITY)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image height inf"));

            let result = fit.fit(bounds, size(px(f32::NEG_INFINITY), px(100.)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image width -inf"));

            let nan_bounds = Bounds::new(point(px(10.), px(20.)), size(px(f32::NAN), px(100.)));
            let result = fit.fit(nan_bounds, size(px(100.), px(100.)));
            assert_empty_at_origin(
                result,
                nan_bounds.origin,
                &format!("{name} bounds width NaN"),
            );

            let inf_bounds =
                Bounds::new(point(px(10.), px(20.)), size(px(100.), px(f32::INFINITY)));
            let result = fit.fit(inf_bounds, size(px(100.), px(100.)));
            assert_empty_at_origin(
                result,
                inf_bounds.origin,
                &format!("{name} bounds height inf"),
            );
        }
    }

    #[test]
    fn object_fit_negative_pixels_dimensions_yield_empty_bounds() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(100.)));
        let fits = [
            ("Fill", ObjectFit::Fill),
            ("Contain", ObjectFit::Contain),
            ("Cover", ObjectFit::Cover),
            ("ScaleDown", ObjectFit::ScaleDown),
            ("None", ObjectFit::None),
        ];

        for (name, fit) in fits {
            let result = fit.fit(bounds, size(px(-10.), px(100.)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image width -10"));

            let result = fit.fit(bounds, size(px(100.), px(-10.)));
            assert_empty_at_origin(result, bounds.origin, &format!("{name} image height -10"));

            let neg_bounds = Bounds::new(point(px(10.), px(20.)), size(px(-10.), px(100.)));
            let result = fit.fit(neg_bounds, size(px(100.), px(100.)));
            assert_empty_at_origin(
                result,
                neg_bounds.origin,
                &format!("{name} bounds width -10"),
            );

            let neg_bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(-10.)));
            let result = fit.fit(neg_bounds, size(px(100.), px(100.)));
            assert_empty_at_origin(
                result,
                neg_bounds.origin,
                &format!("{name} bounds height -10"),
            );
        }
    }

    #[test]
    fn object_fit_valid_dimensions_unchanged() {
        // Verify the fix doesn't change behavior for valid inputs.
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(100.)));

        // Contain: 200x100 image in 100x100 bounds -> 100x50 centered vertically.
        let result =
            ObjectFit::Contain.get_bounds(bounds, size(DevicePixels(200), DevicePixels(100)));
        assert_eq!(result.size, size(px(100.), px(50.)));
        assert_eq!(result.origin, point(px(0.), px(25.)));

        // Cover: 200x100 image in 100x100 bounds -> 200x100 centered horizontally.
        let result =
            ObjectFit::Cover.get_bounds(bounds, size(DevicePixels(200), DevicePixels(100)));
        assert_eq!(result.size, size(px(200.), px(100.)));
        assert_eq!(result.origin, point(px(-50.), px(0.)));

        // Fill: always returns bounds.
        let result = ObjectFit::Fill.get_bounds(bounds, size(DevicePixels(200), DevicePixels(100)));
        assert_eq!(result, bounds);

        // None: returns image size at bounds origin.
        let result = ObjectFit::None.get_bounds(bounds, size(DevicePixels(200), DevicePixels(100)));
        assert_eq!(result.size, size(px(200.), px(100.)));
        assert_eq!(result.origin, point(px(0.), px(0.)));

        // ScaleDown: image smaller than bounds -> original size centered.
        let result =
            ObjectFit::ScaleDown.get_bounds(bounds, size(DevicePixels(50), DevicePixels(50)));
        assert_eq!(result.size, size(px(50.), px(50.)));
        assert_eq!(result.origin, point(px(25.), px(25.)));

        // ScaleDown: image larger than bounds -> scales down like Contain.
        let result =
            ObjectFit::ScaleDown.get_bounds(bounds, size(DevicePixels(200), DevicePixels(100)));
        assert_eq!(result.size, size(px(100.), px(50.)));
        assert_eq!(result.origin, point(px(0.), px(25.)));
    }
}

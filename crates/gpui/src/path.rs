mod winding;

#[cfg(test)]
pub(crate) use winding::BINNED_PATHS;
pub(crate) use winding::PathTiles;

use anyhow::{Error, bail};
use etagere::euclid::{Point2D, Vector2D};
use lyon_path::geom::{Angle, CubicBezierSegment, QuadraticBezierSegment, SvgArc};
use lyon_path::math::{Transform, Vector, vector};
use lyon_path::traits::SvgPathBuilder;
use lyon_path::{ArcFlags, Event, FillRule, LineCap, LineJoin, Polygon};

use crate::{Bounds, Pixels, Point, ScaledPixels, point, px};
use gpui_util::canonical_float_bits;
use smallvec::SmallVec;
use std::{
    cell::RefCell,
    f32::consts::FRAC_PI_4,
    hash::{Hash, Hasher},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

/// Style of the PathBuilder
pub enum PathStyle {
    /// Stroke style
    Stroke(StrokeOptions),
    /// Fill style
    Fill(FillOptions),
}

/// How to stroke a path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StrokeOptions {
    /// Width of the stroke.
    pub line_width: f32,
    /// Shape of the ends of open subpaths and dashes.
    pub line_cap: LineCap,
    /// Shape of corners.
    pub line_join: LineJoin,
    /// How long a miter join may get, as a multiple of the line width,
    /// before it is beveled instead.
    pub miter_limit: f32,
}

impl Default for StrokeOptions {
    fn default() -> Self {
        Self {
            line_width: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 4.0,
        }
    }
}

/// How to fill a path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FillOptions {
    /// How overlapping contours combine into the filled region.
    pub fill_rule: FillRule,
}

impl Default for FillOptions {
    fn default() -> Self {
        Self {
            fill_rule: FillRule::EvenOdd,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum PathVerb {
    Begin,
    Line,
    Quadratic,
    Cubic,
    EndClose,
    EndOpen,
}

struct InlinePathBuilder {
    verbs: SmallVec<[PathVerb; 16]>,
    points: SmallVec<[Point<f32>; 16]>,
    first_position: Point<f32>,
    current_position: Point<f32>,
    curve_hint: usize,
    is_empty: bool,
    need_moveto: bool,
}

impl Default for InlinePathBuilder {
    fn default() -> Self {
        Self {
            verbs: SmallVec::new(),
            points: SmallVec::new(),
            first_position: Point::default(),
            current_position: Point::default(),
            curve_hint: 0,
            is_empty: true,
            need_moveto: true,
        }
    }
}

impl InlinePathBuilder {
    #[inline(always)]
    fn end_if_needed(&mut self) {
        if !self.need_moveto {
            if self.current_position != self.first_position {
                self.curve_hint += 1;
            }
            self.verbs.push(PathVerb::EndOpen);
            self.need_moveto = true;
        }
    }

    #[inline(always)]
    fn begin_if_needed(&mut self, default: Point<f32>) -> bool {
        if self.need_moveto {
            if self.is_empty {
                self.move_to(default);
                return true;
            }
            self.move_to(self.first_position);
        }
        false
    }

    #[inline(always)]
    fn move_to(&mut self, to: Point<f32>) {
        self.end_if_needed();
        self.verbs.push(PathVerb::Begin);
        self.points.push(to);
        self.is_empty = false;
        self.need_moveto = false;
        self.first_position = to;
        self.current_position = to;
    }

    #[inline(always)]
    fn line_to(&mut self, to: Point<f32>) {
        if self.begin_if_needed(to) {
            return;
        }
        if to != self.current_position {
            self.curve_hint += 1;
        }
        self.current_position = to;
        self.verbs.push(PathVerb::Line);
        self.points.push(to);
    }

    #[inline(always)]
    fn quadratic_bezier_to(&mut self, ctrl: Point<f32>, to: Point<f32>) {
        if self.begin_if_needed(to) {
            return;
        }
        self.curve_hint += 2;
        self.current_position = to;
        self.verbs.push(PathVerb::Quadratic);
        self.points.push(ctrl);
        self.points.push(to);
    }

    #[inline(always)]
    fn cubic_bezier_to(&mut self, ctrl1: Point<f32>, ctrl2: Point<f32>, to: Point<f32>) {
        if self.begin_if_needed(to) {
            return;
        }
        self.curve_hint += 4;
        self.current_position = to;
        self.verbs.push(PathVerb::Cubic);
        self.points.push(ctrl1);
        self.points.push(ctrl2);
        self.points.push(to);
    }

    #[inline(always)]
    fn close(&mut self) {
        if self.need_moveto {
            return;
        }
        if self.current_position != self.first_position {
            self.curve_hint += 1;
        }
        self.current_position = self.first_position;
        self.need_moveto = true;
        self.verbs.push(PathVerb::EndClose);
    }

    fn add_polygon(&mut self, points: &[Point<Pixels>], closed: bool) {
        let Some((&first, rest)) = points.split_first() else {
            return;
        };
        let extra_verbs = 1 + rest.len() + usize::from(closed);
        self.verbs.reserve(extra_verbs);
        self.points.reserve(points.len());
        self.move_to(point(first.x.0, first.y.0));
        for &p in rest {
            self.line_to(point(p.x.0, p.y.0));
        }
        if closed {
            self.close();
        }
    }

    #[inline(always)]
    fn current_position(&self) -> lyon_path::math::Point {
        lyon_path::math::point(self.current_position.x, self.current_position.y)
    }

    fn fill_outline(mut self, transform: Option<Transform>) -> Result<Vec<PathCurve>, Error> {
        self.end_if_needed();
        match transform {
            Some(t) => self.fill_outline_mapped(|p| {
                let tp = t.transform_point(lyon_path::math::point(p.x, p.y));
                point(tp.x, tp.y)
            }),
            None => self.fill_outline_mapped(|p| p),
        }
    }

    #[inline(always)]
    fn fill_outline_mapped(
        self,
        map_point: impl Fn(Point<f32>) -> Point<f32>,
    ) -> Result<Vec<PathCurve>, Error> {
        let mut output = Outline::with_capacity(self.curve_hint);
        let mut pts = self.points.iter();
        for verb in self.verbs {
            match verb {
                PathVerb::Begin => {
                    let p = map_point(*pts.next().expect("Begin point"));
                    output.move_to(p);
                }
                PathVerb::Line => {
                    let to = map_point(*pts.next().expect("Line point"));
                    output.line_to(to);
                }
                PathVerb::Quadratic => {
                    let ctrl = map_point(*pts.next().expect("Quadratic ctrl"));
                    let to = map_point(*pts.next().expect("Quadratic to"));
                    output.curve_to(to, ctrl);
                }
                PathVerb::Cubic => {
                    let ctrl1 = map_point(*pts.next().expect("Cubic ctrl1"));
                    let ctrl2 = map_point(*pts.next().expect("Cubic ctrl2"));
                    let to = map_point(*pts.next().expect("Cubic to"));
                    output.cubic_to(to, ctrl1, ctrl2);
                }
                PathVerb::EndClose | PathVerb::EndOpen => output.close(),
            }
        }
        output.into_curves()
    }

    fn build_stroke(
        mut self,
        transform: Option<Transform>,
        options: &StrokeOptions,
        dash_array: Option<&[Pixels]>,
    ) -> Result<Path, Error> {
        self.end_if_needed();
        let mut pts = self.points.iter();
        let verb_count = self.verbs.len();
        let point_count = self.points.len();
        build_stroke_from_segments(verb_count, point_count, options, dash_array, |sink| {
            for verb in self.verbs {
                match verb {
                    PathVerb::Begin => {
                        let p = transform_f32_point(*pts.next().expect("Begin point"), transform)?;
                        sink.move_to(p.x, p.y);
                    }
                    PathVerb::Line => {
                        let p = transform_f32_point(*pts.next().expect("Line point"), transform)?;
                        sink.line_to(p.x, p.y);
                    }
                    PathVerb::Quadratic => {
                        let c =
                            transform_f32_point(*pts.next().expect("Quadratic ctrl"), transform)?;
                        let p = transform_f32_point(*pts.next().expect("Quadratic to"), transform)?;
                        sink.quad_to(c.x, c.y, p.x, p.y);
                    }
                    PathVerb::Cubic => {
                        let c1 = transform_f32_point(*pts.next().expect("Cubic ctrl1"), transform)?;
                        let c2 = transform_f32_point(*pts.next().expect("Cubic ctrl2"), transform)?;
                        let p = transform_f32_point(*pts.next().expect("Cubic to"), transform)?;
                        sink.cubic_to(c1.x, c1.y, c2.x, c2.y, p.x, p.y);
                    }
                    PathVerb::EndClose => sink.close(),
                    PathVerb::EndOpen => {}
                }
            }
            Ok(())
        })
    }
}

enum BuilderStorage {
    Inline(InlinePathBuilder),
    Lyon(Box<lyon_path::builder::WithSvg<lyon_path::BuilderImpl>>),
}

/// A [`Path`] builder.
pub struct PathBuilder {
    raw: BuilderStorage,
    transform: Option<lyon_path::math::Transform>,
    /// PathStyle of the PathBuilder
    pub style: PathStyle,
    dash_array: Option<Vec<Pixels>>,
}

impl From<lyon_path::Builder> for PathBuilder {
    fn from(builder: lyon_path::Builder) -> Self {
        Self {
            raw: BuilderStorage::Lyon(Box::new(builder.with_svg())),
            ..Default::default()
        }
    }
}

impl From<lyon_path::builder::WithSvg<lyon_path::BuilderImpl>> for PathBuilder {
    fn from(raw: lyon_path::builder::WithSvg<lyon_path::BuilderImpl>) -> Self {
        Self {
            raw: BuilderStorage::Lyon(Box::new(raw)),
            ..Default::default()
        }
    }
}

impl From<lyon_path::math::Point> for Point<Pixels> {
    fn from(p: lyon_path::math::Point) -> Self {
        point(px(p.x), px(p.y))
    }
}

impl From<Point<Pixels>> for lyon_path::math::Point {
    fn from(p: Point<Pixels>) -> Self {
        lyon_path::math::point(p.x.0, p.y.0)
    }
}

impl From<Point<Pixels>> for Vector {
    fn from(p: Point<Pixels>) -> Self {
        vector(p.x.0, p.y.0)
    }
}

impl From<Point<Pixels>> for Point2D<f32, Pixels> {
    fn from(p: Point<Pixels>) -> Self {
        Point2D::new(p.x.0, p.y.0)
    }
}

impl Default for PathBuilder {
    fn default() -> Self {
        Self {
            raw: BuilderStorage::Inline(InlinePathBuilder::default()),
            style: PathStyle::Fill(FillOptions::default()),
            transform: None,
            dash_array: None,
        }
    }
}

impl PathBuilder {
    /// Creates a new [`PathBuilder`] to build a Stroke path.
    pub fn stroke(width: Pixels) -> Self {
        Self {
            style: PathStyle::Stroke(StrokeOptions {
                line_width: width.0,
                ..Default::default()
            }),
            ..Self::default()
        }
    }

    /// Creates a new [`PathBuilder`] to build a Fill path.
    pub fn fill() -> Self {
        Self::default()
    }

    /// Sets the style of the [`PathBuilder`].
    pub fn with_style(self, style: PathStyle) -> Self {
        Self { style, ..self }
    }

    /// Sets the dash array of the [`PathBuilder`]. Fills ignore it.
    ///
    /// [MDN](https://developer.mozilla.org/en-US/docs/Web/SVG/Reference/Attribute/stroke-dasharray)
    pub fn dash_array(mut self, dash_array: &[Pixels]) -> Self {
        // If an odd number of values is provided, then the list of values is repeated to yield an even number of values.
        // Thus, 5,3,2 is equivalent to 5,3,2,5,3,2.
        let array = if dash_array.len() % 2 == 1 {
            let mut new_dash_array = dash_array.to_vec();
            new_dash_array.extend_from_slice(dash_array);
            new_dash_array
        } else {
            dash_array.to_vec()
        };

        self.dash_array = Some(array);
        self
    }

    /// Move the current point to the given point.
    #[inline]
    pub fn move_to(&mut self, to: Point<Pixels>) {
        match &mut self.raw {
            BuilderStorage::Inline(raw) => raw.move_to(point(to.x.0, to.y.0)),
            BuilderStorage::Lyon(raw) => {
                raw.move_to(to.into());
            }
        }
    }

    /// Draw a straight line from the current point to the given point.
    #[inline]
    pub fn line_to(&mut self, to: Point<Pixels>) {
        match &mut self.raw {
            BuilderStorage::Inline(raw) => raw.line_to(point(to.x.0, to.y.0)),
            BuilderStorage::Lyon(raw) => {
                raw.line_to(to.into());
            }
        }
    }

    /// Draw a curve from the current point to the given point, using the given control point.
    #[inline]
    pub fn curve_to(&mut self, to: Point<Pixels>, ctrl: Point<Pixels>) {
        match &mut self.raw {
            BuilderStorage::Inline(raw) => {
                raw.quadratic_bezier_to(point(ctrl.x.0, ctrl.y.0), point(to.x.0, to.y.0));
            }
            BuilderStorage::Lyon(raw) => {
                raw.quadratic_bezier_to(ctrl.into(), to.into());
            }
        }
    }

    /// Adds a cubic Bézier to the [`Path`] given its two control points
    /// and its end point.
    #[inline]
    pub fn cubic_bezier_to(
        &mut self,
        to: Point<Pixels>,
        control_a: Point<Pixels>,
        control_b: Point<Pixels>,
    ) {
        match &mut self.raw {
            BuilderStorage::Inline(raw) => raw.cubic_bezier_to(
                point(control_a.x.0, control_a.y.0),
                point(control_b.x.0, control_b.y.0),
                point(to.x.0, to.y.0),
            ),
            BuilderStorage::Lyon(raw) => {
                raw.cubic_bezier_to(control_a.into(), control_b.into(), to.into());
            }
        }
    }

    #[inline]
    fn current_position(&self) -> lyon_path::math::Point {
        match &self.raw {
            BuilderStorage::Inline(raw) => raw.current_position(),
            BuilderStorage::Lyon(raw) => raw.current_position(),
        }
    }

    /// Adds an elliptical arc.
    pub fn arc_to(
        &mut self,
        radii: Point<Pixels>,
        x_rotation: Pixels,
        large_arc: bool,
        sweep: bool,
        to: Point<Pixels>,
    ) {
        let arc = SvgArc {
            from: self.current_position(),
            to: to.into(),
            radii: radii.into(),
            x_rotation: Angle::degrees(x_rotation.into()),
            flags: ArcFlags { large_arc, sweep },
        };
        if arc.is_straight_line() {
            self.line_to(arc.to.into());
            return;
        }
        // Begins the path here if this is its first segment.
        self.line_to(arc.from.into());
        // `WithSvg::arc_to` starts at the wrong angle when the radii differ, and its
        // pieces of an eighth of a turn bulge out of large arcs.
        let to = arc.to;
        let arc = arc.to_arc();
        let sweep = arc.sweep_angle.radians;
        let pieces = arc_pieces(arc.radii.x.max(arc.radii.y), sweep);
        let stretch = (sweep / pieces as f32 / 2.0).cos().recip();
        for piece in 1..=pieces {
            // The tangents at both ends meet above the middle of the piece.
            let middle = arc.sample((piece as f32 - 0.5) / pieces as f32);
            let ctrl = arc.center + (middle - arc.center) * stretch;
            // Rounding can leave the last curve's end next to the requested point.
            let end = if piece == pieces {
                to
            } else {
                arc.sample(piece as f32 / pieces as f32)
            };
            self.curve_to(end.into(), ctrl.into());
        }
    }

    /// Equivalent to `arc_to` in relative coordinates.
    pub fn relative_arc_to(
        &mut self,
        radii: Point<Pixels>,
        x_rotation: Pixels,
        large_arc: bool,
        sweep: bool,
        to: Point<Pixels>,
    ) {
        let to = self.current_position() + Vector::from(to);
        self.arc_to(radii, x_rotation, large_arc, sweep, to.into());
    }

    /// Adds a polygon.
    pub fn add_polygon(&mut self, points: &[Point<Pixels>], closed: bool) {
        match &mut self.raw {
            BuilderStorage::Inline(raw) => raw.add_polygon(points, closed),
            BuilderStorage::Lyon(raw) => {
                let points = points.iter().copied().map(|p| p.into()).collect::<Vec<_>>();
                raw.add_polygon(Polygon {
                    points: points.as_ref(),
                    closed,
                });
            }
        }
    }

    /// Close the current sub-path.
    #[inline]
    pub fn close(&mut self) {
        match &mut self.raw {
            BuilderStorage::Inline(raw) => raw.close(),
            BuilderStorage::Lyon(raw) => raw.close(),
        }
    }

    /// Applies a transform to the path.
    #[inline]
    pub fn transform(&mut self, transform: Transform) {
        if let Some(previous) = self.transform {
            self.transform = Some(previous.then(&transform));
        } else {
            self.transform = Some(transform);
        }
    }

    /// Applies a translation to the path.
    #[inline]
    pub fn translate(&mut self, to: Point<Pixels>) {
        if let Some(transform) = self.transform {
            self.transform = Some(transform.then_translate(Vector2D::new(to.x.0, to.y.0)));
        } else {
            self.transform = Some(Transform::translation(to.x.0, to.y.0))
        }
    }

    /// Applies a scale to the path.
    #[inline]
    pub fn scale(&mut self, scale: f32) {
        if let Some(transform) = self.transform {
            self.transform = Some(transform.then_scale(scale, scale));
        } else {
            self.transform = Some(Transform::scale(scale, scale));
        }
    }

    /// Applies a rotation to the path.
    ///
    /// The `angle` is in degrees value in the range 0.0 to 360.0.
    #[inline]
    pub fn rotate(&mut self, angle: f32) {
        let radians = angle.to_radians();
        if let Some(transform) = self.transform {
            self.transform = Some(transform.then_rotate(Angle::radians(radians)));
        } else {
            self.transform = Some(Transform::rotation(Angle::radians(radians)));
        }
    }

    /// Builds into a [`Path`].
    pub fn build(self) -> Result<Path, Error> {
        match self.raw {
            BuilderStorage::Inline(raw) => match self.style {
                PathStyle::Stroke(options) => {
                    raw.build_stroke(self.transform, &options, self.dash_array.as_deref())
                }
                PathStyle::Fill(options) => Ok(Path::from_curves(
                    raw.fill_outline(self.transform)?,
                    options.fill_rule,
                )),
            },
            BuilderStorage::Lyon(raw) => {
                let path = raw.build();
                match self.style {
                    PathStyle::Stroke(options) => build_stroke_from_lyon(
                        &path,
                        self.transform,
                        &options,
                        self.dash_array.as_deref(),
                    ),
                    PathStyle::Fill(options) => Ok(Path::from_curves(
                        Self::fill_outline(&path, self.transform)?,
                        options.fill_rule,
                    )),
                }
            }
        }
    }

    /// The closed contours to fill, and the rule to fill them by.
    #[cfg(test)]
    fn outline(self) -> Result<(Vec<PathCurve>, FillRule), Error> {
        let path = self.build()?;
        let fill_rule = if path.data.even_odd {
            FillRule::EvenOdd
        } else {
            FillRule::NonZero
        };
        Ok((path.data.curves.to_vec(), fill_rule))
    }

    fn stroke_skia_path(
        skia_path: Option<tiny_skia_path::Path>,
        options: &StrokeOptions,
        dash_array: Option<&[Pixels]>,
    ) -> Result<Vec<PathCurve>, Error> {
        let outline = skia_path
            .and_then(|skia_path| match dash_array {
                Some(dash_array) => {
                    let array = dash_array.iter().map(|length| length.0).collect();
                    match tiny_skia_path::StrokeDash::new(array, 0.0) {
                        Some(dash) => skia_path.dash(&dash, STROKE_RESOLUTION_SCALE),
                        // An invalid dash array strokes undashed, as in SVG.
                        None => Some(skia_path),
                    }
                }
                None => Some(skia_path),
            })
            .and_then(|skia_path| {
                skia_path.stroke(
                    &tiny_skia_path::Stroke {
                        width: options.line_width,
                        miter_limit: options.miter_limit,
                        line_cap: match options.line_cap {
                            LineCap::Butt => tiny_skia_path::LineCap::Butt,
                            LineCap::Square => tiny_skia_path::LineCap::Square,
                            LineCap::Round => tiny_skia_path::LineCap::Round,
                        },
                        line_join: match options.line_join {
                            LineJoin::Miter => tiny_skia_path::LineJoin::Miter,
                            LineJoin::MiterClip => tiny_skia_path::LineJoin::MiterClip,
                            LineJoin::Round => tiny_skia_path::LineJoin::Round,
                            LineJoin::Bevel => tiny_skia_path::LineJoin::Bevel,
                        },
                        dash: None,
                    },
                    STROKE_RESOLUTION_SCALE,
                )
            });
        let Some(outline) = outline else {
            return Ok(Vec::new());
        };

        let mut output = Outline::with_capacity(outline.verbs().len().saturating_mul(2));
        let at = |p: tiny_skia_path::Point| point(p.x, p.y);
        for segment in outline.segments() {
            match segment {
                tiny_skia_path::PathSegment::MoveTo(p) => output.move_to(at(p)),
                tiny_skia_path::PathSegment::LineTo(p) => output.line_to(at(p)),
                tiny_skia_path::PathSegment::QuadTo(ctrl, p) => output.curve_to(at(p), at(ctrl)),
                tiny_skia_path::PathSegment::CubicTo(ctrl1, ctrl2, p) => {
                    output.cubic_to(at(p), at(ctrl1), at(ctrl2))
                }
                tiny_skia_path::PathSegment::Close => output.close(),
            }
        }
        output.into_curves()
    }

    /// Convert a lyon path into a fill, closing every subpath.
    fn fill_outline(
        path: &lyon_path::Path,
        transform: Option<Transform>,
    ) -> Result<Vec<PathCurve>, Error> {
        let mut output = Outline::with_capacity(path.iter().size_hint().0);
        let at = |p: lyon_path::math::Point| {
            let p = match transform {
                Some(t) => t.transform_point(p),
                None => p,
            };
            point(p.x, p.y)
        };
        for event in path.iter() {
            match event {
                Event::Begin { at: p } => output.move_to(at(p)),
                Event::Line { to, .. } => output.line_to(at(to)),
                Event::Quadratic { ctrl, to, .. } => output.curve_to(at(to), at(ctrl)),
                Event::Cubic {
                    ctrl1, ctrl2, to, ..
                } => output.cubic_to(at(to), at(ctrl1), at(ctrl2)),
                Event::End { .. } => output.close(),
            }
        }
        output.into_curves()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathCurve {
    pub p0: Point<f32>,
    pub p1: Point<f32>,
    pub a: Point<f32>,
    pub b: Point<f32>,
    pub sign: f32,
    pub pad: u32, // align to 8 bytes
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathTile {
    pub paint: u32,
    pub curve_start: u32,
    pub curve_count: u32,
    pub backdrop: i32,
    pub top_left: Point<f32>,
    pub bottom_right: Point<f32>,
    pub reference: Point<f32>,
    pub curves_top_left: Point<f32>,
    pub curves_bottom_right: Point<f32>,
}

impl Hash for PathCurve {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let Self {
            p0,
            p1,
            a,
            b,
            sign,
            pad,
        } = self;
        for point in [p0, p1, a, b] {
            hash_point(point, state);
        }
        canonical_float_bits(*sign).hash(state);
        pad.hash(state);
    }
}

impl Hash for PathTile {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let Self {
            paint,
            curve_start,
            curve_count,
            backdrop,
            top_left,
            bottom_right,
            reference,
            curves_top_left,
            curves_bottom_right,
        } = self;
        paint.hash(state);
        curve_start.hash(state);
        curve_count.hash(state);
        backdrop.hash(state);
        for point in [
            top_left,
            bottom_right,
            reference,
            curves_top_left,
            curves_bottom_right,
        ] {
            hash_point(point, state);
        }
    }
}

fn hash_point<H: Hasher>(point: &Point<f32>, state: &mut H) {
    let Point { x, y } = point;
    canonical_float_bits(*x).hash(state);
    canonical_float_bits(*y).hash(state);
}

/// A filled path, ready to paint. Build one with [`PathBuilder`].
#[derive(Clone, Debug)]
pub struct Path {
    data: Arc<PathData>,
}

#[derive(Debug)]
#[repr(C)]
struct PathData {
    /// Closed contours of monotone curves, in logical pixels.
    curves: Box<[PathCurve]>,
    /// The top left and the bottom right corner of the box around the curves.
    corners: [Point<f32>; 2],
    even_odd: bool,
    /// Avoids lazily initializing `last_tiles`'s `Mutex` on unique paths that never cache tiles.
    has_cached_tiles: AtomicBool,
    // Буферами владеют только отрисованные кадры. Сам контур их не удерживает.
    last_tiles: Mutex<LastTiles>,
}

/// The tiles that painted frames still hold, one entry for each mask.
#[derive(Debug, Default)]
struct LastTiles {
    entries: SmallVec<[PaintedTiles; 1]>,
    /// The entry after the one found last. A frame paints through the same masks in the same
    /// order as the frame before it, so the search starts here.
    next: usize,
}

#[derive(Debug)]
struct PaintedTiles {
    scale: f32,
    mask: Bounds<ScaledPixels>,
    complete: bool,
    tiles: Weak<PathTiles>,
}

/// What painted frames still hold of a path at one scale.
enum Painted {
    /// The tiles for the same mask.
    Same(Arc<PathTiles>),
    /// All tiles of the path, for another mask.
    Whole(Arc<PathTiles>),
    /// A part of the tiles, for another mask.
    Part,
    Nothing,
}

/// All tiles of the path that this frame paints through one mask after another.
struct WholePath {
    data: Weak<PathData>,
    scale: f32,
    tiles: PathTiles,
}

thread_local! {
    static WHOLE_PATH: RefCell<Option<WholePath>> = const { RefCell::new(None) };
}

/// Releases what is only needed while a frame is painted.
pub(crate) fn finish_frame() {
    WHOLE_PATH.take();
}

impl LastTiles {
    fn find(&mut self, scale: f32, mask: Bounds<ScaledPixels>) -> Painted {
        let mut painted = Painted::Nothing;
        for index in (self.next..self.entries.len()).chain(0..self.next) {
            let entry = &self.entries[index];
            if entry.scale != scale {
                continue;
            }
            if entry.mask == mask {
                if let Some(tiles) = entry.tiles.upgrade() {
                    self.next = index + 1;
                    return Painted::Same(tiles);
                }
            } else if !matches!(painted, Painted::Whole(_))
                && let Some(tiles) = entry.tiles.upgrade()
            {
                painted = if entry.complete {
                    Painted::Whole(tiles)
                } else {
                    Painted::Part
                };
            }
        }
        painted
    }

    /// Forgets the tiles that no frame holds anymore, so the list doesn't grow from frame to frame.
    fn insert(&mut self, painted: PaintedTiles) {
        self.entries.retain(|entry| entry.tiles.strong_count() > 0);
        self.next = self.next.min(self.entries.len());
        self.entries.push(painted);
    }
}

impl Path {
    fn curves_corners(curves: &[PathCurve]) -> [Point<f32>; 2] {
        // The extents of a monotone curve are those of its endpoints, and p0.y <= p1.y.
        if let Some(first) = curves.first() {
            let mut min_x = if first.p0.x < first.p1.x {
                first.p0.x
            } else {
                first.p1.x
            };
            let mut max_x = if first.p0.x > first.p1.x {
                first.p0.x
            } else {
                first.p1.x
            };
            let mut min_y = first.p0.y;
            let mut max_y = first.p1.y;
            for curve in &curves[1..] {
                let (lo_x, hi_x) = if curve.p0.x < curve.p1.x {
                    (curve.p0.x, curve.p1.x)
                } else {
                    (curve.p1.x, curve.p0.x)
                };
                if lo_x < min_x {
                    min_x = lo_x;
                }
                if hi_x > max_x {
                    max_x = hi_x;
                }
                if curve.p0.y < min_y {
                    min_y = curve.p0.y;
                }
                if curve.p1.y > max_y {
                    max_y = curve.p1.y;
                }
            }
            [point(min_x, min_y), point(max_x, max_y)]
        } else {
            [Point::default(); 2]
        }
    }

    fn from_boxed_curves(
        curves: Box<[PathCurve]>,
        corners: [Point<f32>; 2],
        fill_rule: FillRule,
    ) -> Self {
        Self {
            data: Arc::new(PathData {
                corners,
                curves,
                even_odd: matches!(fill_rule, FillRule::EvenOdd),
                has_cached_tiles: AtomicBool::new(false),
                last_tiles: Mutex::default(),
            }),
        }
    }

    fn from_curves(curves: Vec<PathCurve>, fill_rule: FillRule) -> Self {
        let corners = Self::curves_corners(&curves);
        Self::from_boxed_curves(curves.into_boxed_slice(), corners, fill_rule)
    }

    pub(crate) fn even_odd(&self) -> bool {
        self.data.even_odd
    }

    #[cfg(test)]
    pub(crate) fn remembered_masks(&self) -> usize {
        let last = self.data.last_tiles.lock();
        last.unwrap_or_else(|error| error.into_inner())
            .entries
            .len()
    }

    /// Bin the curves into tiles in device pixels, for painting at the given
    /// display scale.
    pub(crate) fn bin(&self, scale: f32) -> PathTiles {
        winding::bin(&self.data.curves, self.data.even_odd, scale)
    }

    pub(crate) fn visible_tiles(&self, scale: f32, mask: Bounds<ScaledPixels>) -> Arc<PathTiles> {
        // The scene drops a path that is outside its mask, so there are no tiles to find again in
        // the next frame.
        let [min, max] = self
            .data
            .corners
            .map(|corner| corner.map(|p| ScaledPixels(p * scale)));
        if let Some(tiles) = PathTiles::outside(Bounds::from_corners(min, max), mask) {
            return Arc::new(tiles);
        }

        // Один контур могут рисовать в разных окнах. При занятом кэше проще
        // пересчитать тайлы независимо, чем останавливать отрисовку.
        // `Relaxed` is sound: a `true` read still synchronizes through `last_tiles.try_lock()`,
        // and a `false` read simply takes the existing uncached fallback.
        let painted = if self.data.has_cached_tiles.load(Ordering::Relaxed) {
            match self.data.last_tiles.try_lock() {
                Ok(mut last) => last.find(scale, mask),
                Err(_) => Painted::Nothing,
            }
        } else {
            Painted::Nothing
        };
        let (tiles, total) = match painted {
            Painted::Same(tiles) => return tiles,
            // Сужение и расширение маски безопасны, пока обе оставляют
            // исходный набор тайлов целиком. Проверяем его вне блокировки.
            Painted::Whole(tiles) if tiles.all_visible(mask) => return tiles,
            Painted::Whole(tiles) => (tiles.visible(mask), tiles.tiles().len()),
            // The path is painted through several masks, and each shows a part of the same tiles.
            Painted::Part => WHOLE_PATH.with_borrow_mut(|whole| {
                let is_this = |whole: &WholePath| {
                    std::ptr::eq(whole.data.as_ptr(), Arc::as_ptr(&self.data))
                        && whole.scale == scale
                };
                let whole = match whole.take().filter(is_this) {
                    Some(this) => whole.insert(this),
                    None => whole.insert(WholePath {
                        data: Arc::downgrade(&self.data),
                        scale,
                        tiles: self.bin(scale),
                    }),
                };
                (whole.tiles.visible(mask), whole.tiles.tiles().len())
            }),
            Painted::Nothing => {
                let mut tiles = self.bin(scale);
                let total = tiles.tiles().len();
                if !tiles.all_visible(mask) {
                    tiles.retain_visible(mask);
                }
                (tiles, total)
            }
        };
        let tiles = Arc::new(tiles);
        if Arc::strong_count(&self.data) > 1
            && let Ok(mut last) = self.data.last_tiles.try_lock()
        {
            last.insert(PaintedTiles {
                scale,
                mask,
                complete: tiles.tiles().len() == total,
                tiles: Arc::downgrade(&tiles),
            });
            self.data.has_cached_tiles.store(true, Ordering::Relaxed);
        }
        tiles
    }
}

/// A path's contours as monotone curves, collected by [`PathBuilder`].
#[derive(Default)]
struct Outline {
    curves: Vec<PathCurve>,
    start: Point<f32>,
    current: Point<f32>,
    non_finite: bool,
}

impl Outline {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            curves: Vec::with_capacity(capacity),
            ..Self::default()
        }
    }

    /// Whether segments through these points can be added.
    fn accepts(&mut self, points: &[Point<f32>]) -> bool {
        self.non_finite |= !points
            .iter()
            .all(|point| point.x.is_finite() && point.y.is_finite());
        !self.non_finite
    }

    /// Close the current contour and start a new one at the given point.
    fn move_to(&mut self, to: Point<f32>) {
        if !self.accepts(&[to]) {
            return;
        }
        self.close();
        self.start = to;
        self.current = to;
    }

    fn line_to(&mut self, to: Point<f32>) {
        if self.accepts(&[to]) && to != self.current {
            self.curves.push(PathCurve::line(self.current, to));
            self.current = to;
        }
    }

    fn curve_to(&mut self, to: Point<f32>, ctrl: Point<f32>) {
        if !self.accepts(&[to, ctrl]) || (to == self.current && ctrl == self.current) {
            return;
        }
        PathCurve::push_monotone(&mut self.curves, self.current, ctrl, to);
        self.current = to;
    }

    fn cubic_to(&mut self, to: Point<f32>, ctrl1: Point<f32>, ctrl2: Point<f32>) {
        /// Maximum error, in logical pixels.
        const TOLERANCE: f32 = 0.05;
        if !self.accepts(&[to, ctrl1, ctrl2]) {
            return;
        }
        let lyon_point = |p: Point<f32>| lyon_path::math::point(p.x, p.y);
        let cubic = CubicBezierSegment {
            from: lyon_point(self.current),
            ctrl1: lyon_point(ctrl1),
            ctrl2: lyon_point(ctrl2),
            to: lyon_point(to),
        };
        cubic.for_each_quadratic_bezier(TOLERANCE, &mut |quadratic| {
            self.curve_to(
                point(quadratic.to.x, quadratic.to.y),
                point(quadratic.ctrl.x, quadratic.ctrl.y),
            );
        });
    }

    /// Close the current contour with a straight line back to its start.
    fn close(&mut self) {
        let start = self.start;
        self.line_to(start);
    }

    /// The curves, with every contour closed.
    fn into_curves(mut self) -> Result<Vec<PathCurve>, Error> {
        if self.non_finite {
            bail!("path has a non-finite point");
        }
        self.close();
        Ok(self.curves)
    }
}

impl PathCurve {
    fn new(p0: Point<f32>, ctrl: Point<f32>, p1: Point<f32>, sign: f32) -> Self {
        Self {
            p0,
            p1,
            a: point(p0.x - 2.0 * ctrl.x + p1.x, p0.y - 2.0 * ctrl.y + p1.y),
            b: point(2.0 * (ctrl.x - p0.x), 2.0 * (ctrl.y - p0.y)),
            sign,
            pad: 0,
        }
    }

    /// A line, with exactly zero quadratic terms.
    fn line(from: Point<f32>, to: Point<f32>) -> Self {
        let (p0, p1, sign) = downward(from, to);
        Self {
            p0,
            p1,
            a: point(0.0, 0.0),
            b: point(p1.x - p0.x, p1.y - p0.y),
            sign,
            pad: 0,
        }
    }

    /// Split a quadratic segment at its extrema into xy-monotone curves.
    fn push_monotone(curves: &mut Vec<Self>, p0: Point<f32>, ctrl: Point<f32>, p1: Point<f32>) {
        let min_x = p0.x.min(p1.x);
        let max_x = p0.x.max(p1.x);
        let min_y = p0.y.min(p1.y);
        let max_y = p0.y.max(p1.y);
        if ctrl.x >= min_x && ctrl.x <= max_x && ctrl.y >= min_y && ctrl.y <= max_y {
            if p0 == p1 {
                return;
            }
            let (p0, p1, sign) = downward(p0, p1);
            curves.push(Self::new(p0, ctrl, p1, sign));
            return;
        }
        let curve = QuadraticBezierSegment {
            from: lyon_path::math::point(p0.x, p0.y),
            ctrl: lyon_path::math::point(ctrl.x, ctrl.y),
            to: lyon_path::math::point(p1.x, p1.y),
        };
        // Unlike `split_range`, this also clamps each piece's control point
        // back into its endpoint box when rounding pushes it out.
        curve.for_each_monotonic(&mut |monotone| {
            let from = point(monotone.from.x, monotone.from.y);
            let to = point(monotone.to.x, monotone.to.y);
            if from == to {
                return;
            }
            // Horizontal curves are kept: upward rays cross them.
            let (p0, p1, sign) = downward(from, to);
            let ctrl = point(monotone.ctrl.x, monotone.ctrl.y);
            curves.push(Self::new(p0, ctrl, p1, sign));
        });
    }
}

#[test]
fn quadratic_stays_monotone_at_rounded_extremum() {
    let mut curves = Vec::new();
    PathCurve::push_monotone(&mut curves, point(0., 0.), point(4., 3.), point(8., 1.));

    assert_eq!(curves.len(), 2);
    let first = curves[0];
    assert_eq!(first.p1, curves[1].p1);
    assert_eq!(2. * first.a.y + first.b.y, 0.);
}

fn downward(from: Point<f32>, to: Point<f32>) -> (Point<f32>, Point<f32>, f32) {
    if from.y > to.y {
        (to, from, -1.0)
    } else {
        (from, to, 1.0)
    }
}

/// Strokes are expanded in logical pixels. tiny-skia keeps offset curves
/// within `0.25 / STROKE_RESOLUTION_SCALE` of exact, a quarter device pixel at
/// 2x, and flattens curves to within `0.5 / STROKE_RESOLUTION_SCALE` to measure
/// dashes. Round joins and caps ignore it: their arcs are approximated to 0.25
/// logical pixels.
const STROKE_RESOLUTION_SCALE: f32 = 2.0;

/// How many quadratic curves an arc needs to stay within about a twentieth of a
/// logical pixel of exact, before the path is transformed.
fn arc_pieces(radius: f32, sweep: f32) -> usize {
    const TOLERANCE: f32 = 0.05;
    // A quadratic curve that touches both ends of an arc is about
    // `radius * (angle / 2)^4 / 8` away from it in the middle.
    let angle = 2.0 * (8.0 * TOLERANCE / radius).powf(0.25);
    // The lower limit bounds the work for a radius that no display can show.
    let angle = angle.clamp(1f32.to_radians(), FRAC_PI_4);
    ((sweep.abs() / angle).ceil() as usize).max(1)
}

const STROKE_CACHE_SETS: usize = 32;
const STROKE_CACHE_WAYS: usize = 2;
const STROKE_CACHE_MAX_VERBS: usize = 64;
const STROKE_CACHE_MAX_CURVES: usize = 256;
const STROKE_CACHE_MAX_DASH: usize = 16;
const STROKE_CACHE_MAX_COORD: f32 = 16_384.0;
const STROKE_CACHE_MAX_BYTES: usize = 128 * 1024;
const STROKE_CACHE_MAX_SCRATCH_VERBS: usize = 128;
const STROKE_CACHE_MAX_SCRATCH_COORDS: usize = 512;
const STROKE_CACHE_MAX_SCRATCH_DASH: usize = 32;

const VERB_MOVE: u8 = 0;
const VERB_LINE: u8 = 1;
const VERB_QUAD: u8 = 2;
const VERB_CUBIC: u8 = 3;
const VERB_CLOSE: u8 = 4;

struct StrokeKeySink {
    origin: Option<(f32, f32)>,
    verbs: Vec<u8>,
    abs_coords: Vec<f32>,
    cacheable: bool,
}

impl StrokeKeySink {
    fn new() -> Self {
        Self {
            origin: None,
            verbs: Vec::new(),
            abs_coords: Vec::new(),
            cacheable: true,
        }
    }

    fn reset(&mut self, verb_cap: usize, point_cap: usize, cacheable: bool) {
        self.origin = None;
        self.verbs.clear();
        self.abs_coords.clear();
        self.verbs.reserve(verb_cap);
        self.abs_coords.reserve(point_cap.saturating_mul(2));
        self.cacheable = cacheable;
    }

    #[inline(always)]
    fn push_point(&mut self, x: f32, y: f32) {
        self.abs_coords.push(x);
        self.abs_coords.push(y);
        if !self.cacheable {
            return;
        }
        let (ox, oy) = *self.origin.get_or_insert((x, y));
        let rx = x - ox;
        let ry = y - oy;
        if ox.abs() > STROKE_CACHE_MAX_COORD
            || oy.abs() > STROKE_CACHE_MAX_COORD
            || rx.abs() > STROKE_CACHE_MAX_COORD
            || ry.abs() > STROKE_CACHE_MAX_COORD
            || rx + ox != x
            || ry + oy != y
        {
            self.cacheable = false;
        }
    }

    #[inline(always)]
    fn push_verb(&mut self, verb: u8) {
        self.verbs.push(verb);
        if self.cacheable && self.verbs.len() > STROKE_CACHE_MAX_VERBS {
            self.cacheable = false;
        }
    }

    #[inline(always)]
    fn move_to(&mut self, x: f32, y: f32) {
        self.push_verb(VERB_MOVE);
        self.push_point(x, y);
    }

    #[inline(always)]
    fn line_to(&mut self, x: f32, y: f32) {
        self.push_verb(VERB_LINE);
        self.push_point(x, y);
    }

    #[inline(always)]
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.push_verb(VERB_QUAD);
        self.push_point(cx, cy);
        self.push_point(x, y);
    }

    #[inline(always)]
    fn cubic_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        self.push_verb(VERB_CUBIC);
        self.push_point(c1x, c1y);
        self.push_point(c2x, c2y);
        self.push_point(x, y);
    }

    #[inline(always)]
    fn close(&mut self) {
        self.push_verb(VERB_CLOSE);
    }

    fn build_skia_path(verbs: &[u8], coords: &[f32]) -> Option<tiny_skia_path::Path> {
        let mut builder = tiny_skia_path::PathBuilder::with_capacity(verbs.len(), coords.len() / 2);
        let mut ci = 0usize;
        for &verb in verbs {
            match verb {
                VERB_MOVE => {
                    builder.move_to(coords[ci], coords[ci + 1]);
                    ci += 2;
                }
                VERB_LINE => {
                    builder.line_to(coords[ci], coords[ci + 1]);
                    ci += 2;
                }
                VERB_QUAD => {
                    builder.quad_to(coords[ci], coords[ci + 1], coords[ci + 2], coords[ci + 3]);
                    ci += 4;
                }
                VERB_CUBIC => {
                    builder.cubic_to(
                        coords[ci],
                        coords[ci + 1],
                        coords[ci + 2],
                        coords[ci + 3],
                        coords[ci + 4],
                        coords[ci + 5],
                    );
                    ci += 6;
                }
                VERB_CLOSE => builder.close(),
                _ => {}
            }
        }
        builder.finish()
    }
}

struct StrokeCacheEntry {
    hash: u64,
    line_width_bits: u32,
    miter_limit_bits: u32,
    cap_join: u16,
    last_used: u64,
    approx_bytes: usize,
    dash_bits: Box<[u32]>,
    verbs: Box<[u8]>,
    rel_coords_bits: Box<[u32]>,
    curves: Box<[PathCurve]>,
    corners: [Point<f32>; 2],
}

impl StrokeCacheEntry {
    fn matches(
        &self,
        hash: u64,
        line_width_bits: u32,
        miter_limit_bits: u32,
        cap_join: u16,
        dash_bits: &[u32],
        verbs: &[u8],
        rel_coords_bits: &[u32],
    ) -> bool {
        self.hash == hash
            && self.line_width_bits == line_width_bits
            && self.miter_limit_bits == miter_limit_bits
            && self.cap_join == cap_join
            && self.dash_bits.as_ref() == dash_bits
            && self.verbs.as_ref() == verbs
            && self.rel_coords_bits.as_ref() == rel_coords_bits
    }

    fn instantiate(&self, ox: f32, oy: f32) -> Option<Path> {
        translate_stroke_curves(&self.curves, self.corners, ox, oy)
    }
}

fn translate_stroke_curves(
    curves: &[PathCurve],
    corners: [Point<f32>; 2],
    ox: f32,
    oy: f32,
) -> Option<Path> {
    if curves.is_empty() {
        return Some(Path::from_boxed_curves(
            Box::new([]),
            [Point::default(); 2],
            FillRule::NonZero,
        ));
    }
    if ox == 0.0 && oy == 0.0 {
        return Some(Path::from_boxed_curves(
            curves.into(),
            corners,
            FillRule::NonZero,
        ));
    }
    let translated_corners = [
        point(corners[0].x + ox, corners[0].y + oy),
        point(corners[1].x + ox, corners[1].y + oy),
    ];
    if !translated_corners[0].x.is_finite()
        || !translated_corners[0].y.is_finite()
        || !translated_corners[1].x.is_finite()
        || !translated_corners[1].y.is_finite()
        || (corners[0].x != corners[1].x && translated_corners[0].x == translated_corners[1].x)
        || (corners[0].y != corners[1].y && translated_corners[0].y == translated_corners[1].y)
    {
        return None;
    }
    let mut translated = Vec::with_capacity(curves.len());
    for curve in curves {
        let p0 = point(curve.p0.x + ox, curve.p0.y + oy);
        let p1 = point(curve.p1.x + ox, curve.p1.y + oy);
        if !p0.x.is_finite() || !p0.y.is_finite() || !p1.x.is_finite() || !p1.y.is_finite() {
            return None;
        }
        let dx = (curve.p1.x - curve.p0.x).abs();
        let dy = (curve.p1.y - curve.p0.y).abs();
        if p0 == p1 {
            if dx > 1e-5 || dy > 1e-5 {
                return None;
            }
            continue;
        }
        if p0.y > p1.y || (p0.x == p1.x && dx > 1e-5) || (p0.y == p1.y && dy > 1e-5) {
            return None;
        }
        translated.push(PathCurve { p0, p1, ..*curve });
    }
    if translated.is_empty() {
        return None;
    }
    Some(Path::from_boxed_curves(
        translated.into_boxed_slice(),
        translated_corners,
        FillRule::NonZero,
    ))
}

struct StrokeCache {
    sets: [[Option<StrokeCacheEntry>; STROKE_CACHE_WAYS]; STROKE_CACHE_SETS],
    total_bytes: usize,
    seq: u64,
    sink: StrokeKeySink,
    rel_coords_scratch: Vec<f32>,
    rel_bits_scratch: Vec<u32>,
    dash_scratch: Vec<u32>,
}

impl StrokeCache {
    fn new() -> Self {
        Self {
            sets: std::array::from_fn(|_| [None, None]),
            total_bytes: 0,
            seq: 0,
            sink: StrokeKeySink::new(),
            rel_coords_scratch: Vec::new(),
            rel_bits_scratch: Vec::new(),
            dash_scratch: Vec::new(),
        }
    }

    fn clear(&mut self) {
        for set in &mut self.sets {
            for slot in set {
                *slot = None;
            }
        }
        self.total_bytes = 0;
        self.sink.verbs = Vec::new();
        self.sink.abs_coords = Vec::new();
        self.rel_coords_scratch = Vec::new();
        self.rel_bits_scratch = Vec::new();
        self.dash_scratch = Vec::new();
    }

    fn trim_scratch(&mut self) {
        if self.sink.verbs.capacity() > STROKE_CACHE_MAX_SCRATCH_VERBS {
            self.sink.verbs = Vec::new();
        } else {
            self.sink.verbs.clear();
        }
        if self.sink.abs_coords.capacity() > STROKE_CACHE_MAX_SCRATCH_COORDS {
            self.sink.abs_coords = Vec::new();
        } else {
            self.sink.abs_coords.clear();
        }
        if self.rel_coords_scratch.capacity() > STROKE_CACHE_MAX_SCRATCH_COORDS {
            self.rel_coords_scratch = Vec::new();
        } else {
            self.rel_coords_scratch.clear();
        }
        if self.rel_bits_scratch.capacity() > STROKE_CACHE_MAX_SCRATCH_COORDS {
            self.rel_bits_scratch = Vec::new();
        } else {
            self.rel_bits_scratch.clear();
        }
        if self.dash_scratch.capacity() > STROKE_CACHE_MAX_SCRATCH_DASH {
            self.dash_scratch = Vec::new();
        } else {
            self.dash_scratch.clear();
        }
    }

    fn insert(&mut self, set_ix: usize, entry: StrokeCacheEntry) {
        if entry.approx_bytes > STROKE_CACHE_MAX_BYTES / 2 {
            return;
        }
        let set = &mut self.sets[set_ix];
        let victim = if set[0].is_none() {
            0
        } else if set[1].is_none() {
            1
        } else if set[0].as_ref().unwrap().last_used <= set[1].as_ref().unwrap().last_used {
            0
        } else {
            1
        };
        if let Some(old) = set[victim].take() {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
        }
        self.total_bytes += entry.approx_bytes;
        set[victim] = Some(entry);
        while self.total_bytes > STROKE_CACHE_MAX_BYTES {
            let mut oldest: Option<(usize, usize, u64)> = None;
            for (si, set) in self.sets.iter().enumerate() {
                for (wi, slot) in set.iter().enumerate() {
                    if let Some(item) = slot
                        && oldest.is_none_or(|(_, _, seq)| item.last_used < seq)
                    {
                        oldest = Some((si, wi, item.last_used));
                    }
                }
            }
            let Some((si, wi, _)) = oldest else {
                break;
            };
            if let Some(evicted) = self.sets[si][wi].take() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
            }
        }
    }
}

thread_local! {
    static STROKE_CACHE: RefCell<StrokeCache> = RefCell::new(StrokeCache::new());
}

/// Releases cached stroked path outlines held on the current thread.
pub(crate) fn clear_stroke_cache() {
    STROKE_CACHE.with_borrow_mut(StrokeCache::clear);
}

#[inline(always)]
fn stroke_cap_join_key(options: &StrokeOptions) -> u16 {
    let cap = match options.line_cap {
        LineCap::Butt => 0u16,
        LineCap::Square => 1u16,
        LineCap::Round => 2u16,
    };
    let join = match options.line_join {
        LineJoin::Miter => 0u16,
        LineJoin::MiterClip => 1u16,
        LineJoin::Round => 2u16,
        LineJoin::Bevel => 3u16,
    };
    cap | (join << 8)
}

fn hash_stroke_key(
    line_width_bits: u32,
    miter_limit_bits: u32,
    cap_join: u16,
    dash_bits: &[u32],
    verbs: &[u8],
    rel_coords_bits: &[u32],
) -> u64 {
    let mut hasher = gpui_util::collections::FxHasher::default();
    line_width_bits.hash(&mut hasher);
    miter_limit_bits.hash(&mut hasher);
    cap_join.hash(&mut hasher);
    dash_bits.hash(&mut hasher);
    verbs.hash(&mut hasher);
    rel_coords_bits.hash(&mut hasher);
    hasher.finish()
}

#[inline(always)]
fn transform_f32_point(p: Point<f32>, transform: Option<Transform>) -> Result<Point<f32>, Error> {
    let p = match transform {
        Some(t) => {
            let tp = t.transform_point(lyon_path::math::point(p.x, p.y));
            point(tp.x, tp.y)
        }
        None => p,
    };
    if p.x.is_finite() && p.y.is_finite() {
        Ok(p)
    } else {
        bail!("path has a non-finite point");
    }
}

#[inline(always)]
fn transform_lyon_point(
    p: lyon_path::math::Point,
    transform: Option<Transform>,
) -> Result<(f32, f32), Error> {
    let p = match transform {
        Some(t) => t.transform_point(p),
        None => p,
    };
    if p.x.is_finite() && p.y.is_finite() {
        Ok((p.x, p.y))
    } else {
        bail!("path has a non-finite point");
    }
}

fn build_stroke_from_lyon(
    path: &lyon_path::Path,
    transform: Option<Transform>,
    options: &StrokeOptions,
    dash_array: Option<&[Pixels]>,
) -> Result<Path, Error> {
    let point_count = path.iter().size_hint().0;
    build_stroke_from_segments(point_count, point_count, options, dash_array, |sink| {
        for event in path.iter() {
            match event {
                Event::Begin { at } => {
                    let (x, y) = transform_lyon_point(at, transform)?;
                    sink.move_to(x, y);
                }
                Event::Line { to, .. } => {
                    let (x, y) = transform_lyon_point(to, transform)?;
                    sink.line_to(x, y);
                }
                Event::Quadratic { ctrl, to, .. } => {
                    let (cx, cy) = transform_lyon_point(ctrl, transform)?;
                    let (x, y) = transform_lyon_point(to, transform)?;
                    sink.quad_to(cx, cy, x, y);
                }
                Event::Cubic {
                    ctrl1, ctrl2, to, ..
                } => {
                    let (c1x, c1y) = transform_lyon_point(ctrl1, transform)?;
                    let (c2x, c2y) = transform_lyon_point(ctrl2, transform)?;
                    let (x, y) = transform_lyon_point(to, transform)?;
                    sink.cubic_to(c1x, c1y, c2x, c2y, x, y);
                }
                Event::End { close, .. } => {
                    if close {
                        sink.close();
                    }
                }
            }
        }
        Ok(())
    })
}

fn build_stroke_from_segments(
    verb_cap: usize,
    point_cap: usize,
    options: &StrokeOptions,
    dash_array: Option<&[Pixels]>,
    fill: impl FnOnce(&mut StrokeKeySink) -> Result<(), Error>,
) -> Result<Path, Error> {
    STROKE_CACHE.with_borrow_mut(|cache| {
        let style_cacheable = dash_array.is_none_or(|d| d.len() <= STROKE_CACHE_MAX_DASH)
            && options.line_width.is_finite()
            && options.miter_limit.is_finite();
        cache.sink.reset(verb_cap, point_cap, style_cacheable);
        let result = (|| {
            fill(&mut cache.sink)?;
            let cacheable = cache.sink.cacheable && cache.sink.origin.is_some();
            if !cacheable {
                let skia =
                    StrokeKeySink::build_skia_path(&cache.sink.verbs, &cache.sink.abs_coords);
                let curves = PathBuilder::stroke_skia_path(skia, options, dash_array)?;
                return Ok(Path::from_curves(curves, FillRule::NonZero));
            }

            let (ox, oy) = cache.sink.origin.unwrap();
            cache.rel_coords_scratch.clear();
            cache.rel_bits_scratch.clear();
            cache
                .rel_coords_scratch
                .reserve(cache.sink.abs_coords.len());
            cache.rel_bits_scratch.reserve(cache.sink.abs_coords.len());
            for pair in cache.sink.abs_coords.chunks_exact(2) {
                let rx = pair[0] - ox;
                let ry = pair[1] - oy;
                cache.rel_coords_scratch.push(rx);
                cache.rel_coords_scratch.push(ry);
                cache.rel_bits_scratch.push(canonical_float_bits(rx));
                cache.rel_bits_scratch.push(canonical_float_bits(ry));
            }

            let line_width_bits = canonical_float_bits(options.line_width);
            let miter_limit_bits = canonical_float_bits(options.miter_limit);
            let cap_join = stroke_cap_join_key(options);
            cache.dash_scratch.clear();
            if let Some(dash) = dash_array {
                cache
                    .dash_scratch
                    .extend(dash.iter().map(|length| canonical_float_bits(length.0)));
            }
            let hash = hash_stroke_key(
                line_width_bits,
                miter_limit_bits,
                cap_join,
                &cache.dash_scratch,
                &cache.sink.verbs,
                &cache.rel_bits_scratch,
            );
            let set_ix = (hash as usize) & (STROKE_CACHE_SETS - 1);
            cache.seq = cache.seq.wrapping_add(1);
            let seq = cache.seq;
            for slot in &mut cache.sets[set_ix] {
                if let Some(entry) = slot
                    && entry.matches(
                        hash,
                        line_width_bits,
                        miter_limit_bits,
                        cap_join,
                        &cache.dash_scratch,
                        &cache.sink.verbs,
                        &cache.rel_bits_scratch,
                    )
                {
                    entry.last_used = seq;
                    if let Some(path) = entry.instantiate(ox, oy) {
                        return Ok(path);
                    }
                    let skia =
                        StrokeKeySink::build_skia_path(&cache.sink.verbs, &cache.sink.abs_coords);
                    let curves = PathBuilder::stroke_skia_path(skia, options, dash_array)?;
                    return Ok(Path::from_curves(curves, FillRule::NonZero));
                }
            }

            let skia = StrokeKeySink::build_skia_path(&cache.sink.verbs, &cache.rel_coords_scratch);
            let curves = PathBuilder::stroke_skia_path(skia, options, dash_array)?;
            let corners = Path::curves_corners(&curves);
            let Some(result) = translate_stroke_curves(&curves, corners, ox, oy) else {
                let skia =
                    StrokeKeySink::build_skia_path(&cache.sink.verbs, &cache.sink.abs_coords);
                let curves = PathBuilder::stroke_skia_path(skia, options, dash_array)?;
                return Ok(Path::from_curves(curves, FillRule::NonZero));
            };
            if curves.len() <= STROKE_CACHE_MAX_CURVES {
                let curves_box = curves.into_boxed_slice();
                let dash_bits = cache.dash_scratch.as_slice().into();
                let verbs = cache.sink.verbs.as_slice().into();
                let rel_coords_bits = cache.rel_bits_scratch.as_slice().into();
                let approx_bytes = std::mem::size_of::<StrokeCacheEntry>()
                    + curves_box.len() * std::mem::size_of::<PathCurve>()
                    + cache.sink.verbs.len()
                    + cache.rel_bits_scratch.len() * 4
                    + cache.dash_scratch.len() * 4;
                let entry = StrokeCacheEntry {
                    hash,
                    line_width_bits,
                    miter_limit_bits,
                    cap_join,
                    last_used: seq,
                    approx_bytes,
                    dash_bits,
                    verbs,
                    rel_coords_bits,
                    curves: curves_box,
                    corners,
                };
                cache.insert(set_ix, entry);
            }
            Ok(result)
        })();
        cache.trim_scratch();
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Points along every curve of the path's outline.
    fn outline_points(builder: PathBuilder) -> Vec<Point<f32>> {
        let (curves, _) = builder.outline().unwrap();
        curves
            .iter()
            .flat_map(|curve| {
                (0..=8).map(|step| {
                    let t = step as f32 / 8.0;
                    point(
                        (curve.a.x * t + curve.b.x) * t + curve.p0.x,
                        (curve.a.y * t + curve.b.y) * t + curve.p0.y,
                    )
                })
            })
            .collect()
    }

    #[test]
    fn transform_applies_after_earlier_transforms() {
        let mut builder = PathBuilder::fill();
        builder.add_polygon(
            &[
                point(px(0.), px(0.)),
                point(px(1.), px(0.)),
                point(px(1.), px(1.)),
            ],
            true,
        );
        builder.translate(point(px(10.), px(0.)));
        builder.transform(Transform::scale(2., 2.));

        let points = outline_points(builder);
        let left = points.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let right = points.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        assert_eq!((left, right), (20., 22.));
    }

    #[test]
    fn elliptical_arcs_follow_the_requested_ellipse() {
        let (center_x, center_y) = (200.0, 150.0);
        let (radius_x, radius_y) = (80.0, 30.0);
        for rotation in [0.0f32, 30.0, 90.0, 215.0] {
            let (sin, cos) = rotation.to_radians().sin_cos();
            let on_ellipse = |degrees: f32| {
                let (y, x) = degrees.to_radians().sin_cos();
                let (x, y) = (radius_x * x, radius_y * y);
                point(
                    px(center_x + cos * x - sin * y),
                    px(center_y + sin * x + cos * y),
                )
            };
            for start in [0.0, 40.0, 130.0, 250.0] {
                for relative in [false, true] {
                    // Two arcs that go all the way around.
                    let (from, to) = (on_ellipse(start), on_ellipse(start + 100.0));
                    let radii = point(px(radius_x), px(radius_y));
                    let mut builder = PathBuilder::fill();
                    builder.move_to(from);
                    if relative {
                        builder.relative_arc_to(radii, px(rotation), false, true, to - from);
                        builder.relative_arc_to(radii, px(rotation), true, true, from - to);
                    } else {
                        builder.arc_to(radii, px(rotation), false, true, to);
                        builder.arc_to(radii, px(rotation), true, true, from);
                    }

                    let mut extent = 0.0f32;
                    for p in outline_points(builder) {
                        let (x, y) = (p.x - center_x, p.y - center_y);
                        let x_on_axis = cos * x + sin * y;
                        let y_on_axis = cos * y - sin * x;
                        let distance = (x_on_axis / radius_x).hypot(y_on_axis / radius_y);
                        assert!(
                            (distance - 1.0).abs() < 0.01,
                            "rotation {rotation}, start {start}: {p:?} is off the ellipse"
                        );
                        extent = extent.max(x_on_axis.abs());
                    }
                    assert!(extent > radius_x * 0.99, "extent {extent}");
                }
            }
        }
    }

    #[test]
    fn cubic_curves_stay_on_their_circle() {
        // Vector graphics draw a circle as four cubic curves.
        const HANDLE: f32 = 0.552_284_8;
        for radius in [4.0f32, 10.0, 24.0, 100.0, 1000.0] {
            let at = |x: f32, y: f32| point(px(x * radius), px(y * radius));
            let mut builder = PathBuilder::fill();
            builder.move_to(at(1., 0.));
            for (x, y) in [(1.0f32, 0.0f32), (0., 1.), (-1., 0.), (0., -1.)] {
                let (to_x, to_y) = (-y, x);
                builder.cubic_bezier_to(
                    at(to_x, to_y),
                    at(x + to_x * HANDLE, y + to_y * HANDLE),
                    at(to_x + x * HANDLE, to_y + y * HANDLE),
                );
            }

            let farthest = outline_points(builder)
                .into_iter()
                .map(|p| (p.x.hypot(p.y) - radius).abs())
                .fold(0.0, f32::max);
            // The cubic curves are up to 0.03% of the radius off the circle themselves.
            let limit = 0.05 + 0.0003 * radius;
            assert!(
                farthest < limit,
                "radius {radius}: {farthest} off the circle"
            );
        }
    }

    #[test]
    fn large_arcs_stay_on_their_circle() {
        for (radius, height) in [
            (24.0f32, 24.0f32),
            (100.0, 100.0),
            (400.0, 400.0),
            (2000.0, 2000.0),
            (2000.0, 100.0),
        ] {
            let radii = point(px(radius), px(height));
            let (left, right) = (point(px(-radius), px(0.)), point(px(radius), px(0.)));
            let mut builder = PathBuilder::fill();
            builder.move_to(right);
            builder.arc_to(radii, px(0.), false, true, left);
            builder.arc_to(radii, px(0.), false, true, right);

            let farthest = outline_points(builder)
                .into_iter()
                .map(|p| ((p.x / radius).hypot(p.y / height) - 1.0).abs() * radius)
                .fold(0.0, f32::max);
            assert!(
                farthest < 0.06,
                "radii {radius} and {height}: {farthest} off the arc"
            );
        }
    }

    /// An arc that stops just short of the requested point leaves a tiny
    /// closing edge, whose joins stick out of the stroke.
    #[test]
    fn stroked_circle_closes_without_a_spike() {
        let (center_x, center_y, radius, width) = (640.0, 480.0, 24.0, 8.0);
        let (sin, cos) = 5.0f32.to_radians().sin_cos();
        let from = point(px(center_x + radius * cos), px(center_y + radius * sin));
        let to = point(px(center_x - radius * cos), px(center_y - radius * sin));
        let radii = point(px(radius), px(radius));
        let mut builder = PathBuilder::stroke(px(width));
        builder.move_to(from);
        builder.arc_to(radii, px(0.), false, true, to);
        builder.arc_to(radii, px(0.), false, true, from);
        builder.close();

        let outer = outline_points(builder)
            .into_iter()
            .map(|p| (p.x - center_x).hypot(p.y - center_y))
            .fold(0.0, f32::max);
        assert!((outer - (radius + width / 2.0)).abs() < 0.2, "{outer}");
    }

    #[test]
    fn stroked_path_rejects_non_finite_points() {
        const HUGE: f32 = f32::MAX;
        let cases: [(&str, fn(PathBuilder) -> PathBuilder); 9] = [
            ("move inf", |mut b| {
                b.move_to(point(px(HUGE), px(0.)));
                b.line_to(point(px(10.), px(0.)));
                b.scale(2.);
                b
            }),
            ("single move inf", |mut b| {
                b.move_to(point(px(HUGE), px(0.)));
                b.scale(2.);
                b
            }),
            ("overwritten move inf", |mut b| {
                b.move_to(point(px(HUGE), px(0.)));
                b.move_to(point(px(0.), px(0.)));
                b.line_to(point(px(10.), px(0.)));
                b.scale(2.);
                b
            }),
            ("line inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.line_to(point(px(HUGE), px(0.)));
                b.scale(2.);
                b
            }),
            ("quad ctrl inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.curve_to(point(px(10.), px(0.)), point(px(HUGE), px(5.)));
                b.scale(2.);
                b
            }),
            ("quad to inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.curve_to(point(px(HUGE), px(0.)), point(px(5.), px(5.)));
                b.scale(2.);
                b
            }),
            ("cubic ctrl1 inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.cubic_bezier_to(
                    point(px(10.), px(0.)),
                    point(px(HUGE), px(5.)),
                    point(px(8.), px(5.)),
                );
                b.scale(2.);
                b
            }),
            ("cubic ctrl2 inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.cubic_bezier_to(
                    point(px(10.), px(0.)),
                    point(px(3.), px(5.)),
                    point(px(HUGE), px(5.)),
                );
                b.scale(2.);
                b
            }),
            ("cubic to inf", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.cubic_bezier_to(
                    point(px(HUGE), px(0.)),
                    point(px(3.), px(5.)),
                    point(px(8.), px(5.)),
                );
                b.scale(2.);
                b
            }),
        ];

        for (label, build_path) in cases {
            let Err(fill_err) = build_path(PathBuilder::fill()).build() else {
                panic!("{label}: fill should fail");
            };
            let Err(stroke_err) = build_path(PathBuilder::stroke(px(2.))).build() else {
                panic!("{label}: stroke should fail");
            };
            assert_eq!(stroke_err.to_string(), fill_err.to_string(), "{label}");
        }

        let nan_cases: [(&str, fn(PathBuilder) -> PathBuilder); 4] = [
            ("move nan", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.translate(point(px(f32::NAN), px(0.)));
                b
            }),
            ("line nan", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.line_to(point(px(10.), px(0.)));
                b.translate(point(px(f32::NAN), px(0.)));
                b
            }),
            ("quad nan", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.curve_to(point(px(10.), px(0.)), point(px(5.), px(5.)));
                b.translate(point(px(f32::NAN), px(0.)));
                b
            }),
            ("cubic nan", |mut b| {
                b.move_to(point(px(0.), px(0.)));
                b.cubic_bezier_to(
                    point(px(10.), px(0.)),
                    point(px(3.), px(5.)),
                    point(px(8.), px(5.)),
                );
                b.translate(point(px(f32::NAN), px(0.)));
                b
            }),
        ];

        for (label, build_path) in nan_cases {
            let Err(fill_err) = build_path(PathBuilder::fill()).build() else {
                panic!("{label}: fill should fail");
            };
            let Err(stroke_err) = build_path(PathBuilder::stroke(px(2.))).build() else {
                panic!("{label}: stroke should fail");
            };
            assert_eq!(stroke_err.to_string(), fill_err.to_string(), "{label}");
        }

        let (empty, _) = PathBuilder::stroke(px(2.)).outline().unwrap();
        assert!(empty.is_empty());
        let mut single_move = PathBuilder::stroke(px(2.));
        single_move.move_to(point(px(1.), px(2.)));
        assert!(single_move.outline().unwrap().0.is_empty());
    }

    #[test]
    fn empty_dash_result_produces_empty_stroke() {
        let stroked_line = |length: f32, line_cap: LineCap, dash: &[Pixels]| {
            let mut builder = PathBuilder::default()
                .with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: 4.,
                    line_cap,
                    ..Default::default()
                }))
                .dash_array(dash);
            builder.move_to(point(px(0.), px(0.)));
            builder.line_to(point(px(length), px(0.)));
            builder.outline().unwrap().0
        };

        assert!(stroked_line(25., LineCap::Butt, &[px(0.), px(10.)]).is_empty());
        assert!(!stroked_line(25., LineCap::Round, &[px(0.), px(10.)]).is_empty());
        assert!(!stroked_line(25., LineCap::Square, &[px(0.), px(10.)]).is_empty());

        assert!(stroked_line(100., LineCap::Butt, &[px(0.), px(1e-5)]).is_empty());
        assert!(stroked_line(2_000_002., LineCap::Butt, &[px(1.), px(1.)]).is_empty());
    }

    #[test]
    fn invalid_dash_array_strokes_undashed() {
        let stroked_line = |dash: Option<&[Pixels]>| {
            let mut builder = PathBuilder::stroke(px(4.));
            if let Some(dash) = dash {
                builder = builder.dash_array(dash);
            }
            builder.move_to(point(px(0.), px(0.)));
            builder.line_to(point(px(40.), px(0.)));
            builder.outline().unwrap().0
        };

        let solid = stroked_line(None);
        assert!(!solid.is_empty());

        for invalid in [
            &[][..],
            &[px(0.)][..],
            &[px(0.), px(0.)][..],
            &[px(-2.), px(5.)][..],
            &[px(f32::NAN), px(5.)][..],
        ] {
            assert_eq!(stroked_line(Some(invalid)), solid, "dash {invalid:?}");
        }
    }

    #[test]
    fn inline_builder_matches_lyon_builder_across_commands_and_transforms() {
        let compare = |label: &str, build: &dyn Fn(&mut PathBuilder), transform: bool| {
            for mode in ["fill", "fill-nonzero", "stroke", "stroke-dashed"] {
                let configure = |mut b: PathBuilder| {
                    b = match mode {
                        "fill" => b.with_style(PathStyle::Fill(FillOptions {
                            fill_rule: FillRule::EvenOdd,
                        })),
                        "fill-nonzero" => b.with_style(PathStyle::Fill(FillOptions {
                            fill_rule: FillRule::NonZero,
                        })),
                        "stroke" => b.with_style(PathStyle::Stroke(StrokeOptions {
                            line_width: 3.0,
                            line_cap: LineCap::Round,
                            line_join: LineJoin::Bevel,
                            miter_limit: 4.0,
                        })),
                        "stroke-dashed" => b
                            .with_style(PathStyle::Stroke(StrokeOptions {
                                line_width: 2.5,
                                ..Default::default()
                            }))
                            .dash_array(&[px(5.0), px(3.0), px(2.0)]),
                        _ => unreachable!(),
                    };
                    build(&mut b);
                    if transform {
                        b.translate(point(px(12.5), px(-4.25)));
                        b.rotate(27.0);
                        b.scale(1.5);
                        b.transform(Transform::scale(0.8, 1.2));
                    }
                    b
                };

                let inline = configure(PathBuilder::default());
                let lyon = configure(PathBuilder::from(lyon_path::Path::builder()));
                let inline_out = inline.outline().unwrap();
                let lyon_out = lyon.outline().unwrap();
                assert_eq!(inline_out, lyon_out, "{label} ({mode}, tx={transform})");

                let inline_path = Path::from_curves(inline_out.0, inline_out.1);
                let lyon_path = Path::from_curves(lyon_out.0, lyon_out.1);
                assert_eq!(
                    inline_path.data.corners, lyon_path.data.corners,
                    "{label} corners ({mode}, tx={transform})"
                );
            }
        };

        compare("empty", &|_| {}, false);
        compare("empty", &|_| {}, true);

        compare(
            "line_to on empty builder",
            &|b| {
                b.line_to(point(px(10.), px(20.)));
                b.line_to(point(px(30.), px(40.)));
            },
            false,
        );
        compare(
            "curve_to on empty builder",
            &|b| {
                b.curve_to(point(px(20.), px(10.)), point(px(10.), px(0.)));
                b.curve_to(point(px(40.), px(30.)), point(px(30.), px(10.)));
            },
            false,
        );
        compare(
            "cubic_bezier_to on empty builder",
            &|b| {
                b.cubic_bezier_to(
                    point(px(20.), px(20.)),
                    point(px(5.), px(0.)),
                    point(px(15.), px(20.)),
                );
                b.line_to(point(px(35.), px(5.)));
            },
            false,
        );
        compare(
            "commands after close and consecutive moves",
            &|b| {
                b.move_to(point(px(5.), px(5.)));
                b.line_to(point(px(25.), px(5.)));
                b.line_to(point(px(25.), px(25.)));
                b.close();
                b.close();
                b.line_to(point(px(0.), px(30.)));
                b.move_to(point(px(40.), px(40.)));
                b.move_to(point(px(50.), px(50.)));
                b.curve_to(point(px(70.), px(60.)), point(px(60.), px(40.)));
                b.close();
                b.cubic_bezier_to(
                    point(px(90.), px(80.)),
                    point(px(65.), px(70.)),
                    point(px(80.), px(50.)),
                );
            },
            true,
        );
        compare(
            "arcs and polygons spilling inline storage",
            &|b| {
                b.add_polygon(&[], true);
                b.add_polygon(&[point(px(1.), px(2.))], true);
                b.add_polygon(&[point(px(3.), px(4.)), point(px(8.), px(9.))], false);
                let mut ring = Vec::with_capacity(24);
                for i in 0..24 {
                    let angle = std::f32::consts::TAU * i as f32 / 24.0;
                    ring.push(point(
                        px(50.0 + 30.0 * angle.cos()),
                        px(50.0 + 20.0 * angle.sin()),
                    ));
                }
                b.add_polygon(&ring, true);
                b.move_to(point(px(100.), px(10.)));
                b.arc_to(
                    point(px(25.), px(15.)),
                    px(35.),
                    true,
                    false,
                    point(px(130.), px(40.)),
                );
                b.relative_arc_to(
                    point(px(20.), px(20.)),
                    px(0.),
                    false,
                    true,
                    point(px(-20.), px(30.)),
                );
                b.close();
                // Starts where the closed contour started.
                b.relative_arc_to(
                    point(px(15.), px(10.)),
                    px(0.),
                    false,
                    true,
                    point(px(20.), px(-5.)),
                );
            },
            true,
        );
    }

    #[test]
    fn visible_tiles_reuses_cached_tiles_after_clones_drop() {
        let mut builder = PathBuilder::fill();
        builder.add_polygon(
            &[
                point(px(4.), px(4.)),
                point(px(44.), px(4.)),
                point(px(44.), px(44.)),
                point(px(4.), px(44.)),
            ],
            true,
        );
        let path = builder.build().unwrap();
        let mask = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            crate::size(ScaledPixels(200.), ScaledPixels(200.)),
        );

        BINNED_PATHS.set(0);
        // Unique path: does not populate `last_tiles` or set `has_cached_tiles`.
        let first = path.visible_tiles(1.0, mask);
        assert_eq!(BINNED_PATHS.get(), 1);
        assert_eq!(path.remembered_masks(), 0);
        assert!(!path.data.has_cached_tiles.load(Ordering::Relaxed));
        drop(first);

        // Clone raises strong_count > 1 so `visible_tiles` caches tiles and flips the flag.
        let clone = path.clone();
        let cached = path.visible_tiles(1.0, mask);
        assert_eq!(BINNED_PATHS.get(), 2);
        assert_eq!(path.remembered_masks(), 1);
        assert!(path.data.has_cached_tiles.load(Ordering::Relaxed));

        // Dropping the clone returns strong_count to 1, yet the cached tiles must still hit.
        drop(clone);
        let hit = path.visible_tiles(1.0, mask);
        assert_eq!(BINNED_PATHS.get(), 2);
        assert!(Arc::ptr_eq(&cached, &hit));

        // Once no frame holds the tiles anymore, the next paint re-bins identically.
        drop(cached);
        drop(hit);
        let rebuilt = path.visible_tiles(1.0, mask);
        assert_eq!(BINNED_PATHS.get(), 3);
        assert_eq!(*rebuilt, path.bin(1.0));
    }

    fn stroke_cache_stats() -> (usize, usize) {
        STROKE_CACHE.with_borrow(|cache| {
            let count = cache
                .sets
                .iter()
                .flat_map(|set| set.iter())
                .filter(|slot| slot.is_some())
                .count();
            (count, cache.total_bytes)
        })
    }

    #[test]
    fn stroke_cache_reuses_translated_outlines_and_respects_style() {
        clear_stroke_cache();
        assert_eq!(stroke_cache_stats(), (0, 0));

        let build_icon = |ox: f32, oy: f32, options: StrokeOptions, dash: Option<&[Pixels]>| {
            let mut b = PathBuilder::default().with_style(PathStyle::Stroke(options));
            if let Some(dash) = dash {
                b = b.dash_array(dash);
            }
            b.move_to(point(px(ox), px(oy)));
            b.line_to(point(px(ox + 12.0), px(oy + 4.0)));
            b.curve_to(
                point(px(ox + 20.0), px(oy + 16.0)),
                point(px(ox + 18.0), px(oy + 6.0)),
            );
            b.close();
            b.build().unwrap()
        };

        let base_opts = StrokeOptions {
            line_width: 2.0,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            miter_limit: 4.0,
        };
        let first = build_icon(10.0, 20.0, base_opts, None);
        assert_eq!(stroke_cache_stats().0, 1);

        let dx = 137.5;
        let dy = -42.25;
        let shifted = build_icon(10.0 + dx, 20.0 + dy, base_opts, None);
        assert_eq!(stroke_cache_stats().0, 1);
        assert_eq!(first.data.curves.len(), shifted.data.curves.len());
        for (a, b) in first.data.curves.iter().zip(shifted.data.curves.iter()) {
            assert!((a.p0.x + dx - b.p0.x).abs() < 1e-4);
            assert!((a.p0.y + dy - b.p0.y).abs() < 1e-4);
            assert!((a.p1.x + dx - b.p1.x).abs() < 1e-4);
            assert!((a.p1.y + dy - b.p1.y).abs() < 1e-4);
            assert_eq!(a.a, b.a);
            assert_eq!(a.b, b.b);
            assert_eq!(a.sign, b.sign);
        }
        assert!((first.data.corners[0].x + dx - shifted.data.corners[0].x).abs() < 1e-4);
        assert!((first.data.corners[0].y + dy - shifted.data.corners[0].y).abs() < 1e-4);
        assert!((first.data.corners[1].x + dx - shifted.data.corners[1].x).abs() < 1e-4);
        assert!((first.data.corners[1].y + dy - shifted.data.corners[1].y).abs() < 1e-4);

        // Style changes must not collide with the cached entry.
        let thicker = build_icon(
            10.0,
            20.0,
            StrokeOptions {
                line_width: 4.0,
                ..base_opts
            },
            None,
        );
        assert_ne!(first.data.corners, thicker.data.corners);
        let butt_cap = build_icon(
            10.0,
            20.0,
            StrokeOptions {
                line_cap: LineCap::Butt,
                ..base_opts
            },
            None,
        );
        let bevel_join = build_icon(
            10.0,
            20.0,
            StrokeOptions {
                line_join: LineJoin::Bevel,
                ..base_opts
            },
            None,
        );
        let dashed = build_icon(10.0, 20.0, base_opts, Some(&[px(4.0), px(2.0)]));
        assert_ne!(first.data.curves.len(), dashed.data.curves.len());
        let _ = (butt_cap, bevel_join);
        assert_eq!(stroke_cache_stats().0, 5);

        clear_stroke_cache();
        assert_eq!(stroke_cache_stats(), (0, 0));
    }

    #[test]
    fn stroke_cache_handles_empty_uncacheable_and_budget_eviction() {
        clear_stroke_cache();

        // Single move_to produces empty curves; corners must stay at origin rather than (ox, oy).
        let mut single_move = PathBuilder::stroke(px(2.0));
        single_move.move_to(point(px(120.0), px(240.0)));
        let empty = single_move.build().unwrap();
        assert!(empty.data.curves.is_empty());
        assert_eq!(empty.data.corners, [Point::default(); 2]);

        // Exceeding STROKE_CACHE_MAX_VERBS spills to abs_coords cleanly and skips caching.
        clear_stroke_cache();
        let mut long_inline = PathBuilder::stroke(px(2.0));
        let mut long_lyon = PathBuilder::from(lyon_path::Path::builder()).with_style(
            PathStyle::Stroke(StrokeOptions {
                line_width: 2.0,
                ..Default::default()
            }),
        );
        long_inline.move_to(point(px(10.0), px(10.0)));
        long_lyon.move_to(point(px(10.0), px(10.0)));
        for i in 1..=(STROKE_CACHE_MAX_VERBS + 10) {
            let p = point(px(10.0 + i as f32 * 3.0), px(10.0 + (i % 5) as f32 * 4.0));
            long_inline.line_to(p);
            long_lyon.line_to(p);
        }
        let inline_path = long_inline.build().unwrap();
        let lyon_path = long_lyon.build().unwrap();
        assert_eq!(inline_path.data.curves, lyon_path.data.curves);
        assert_eq!(inline_path.data.corners, lyon_path.data.corners);
        assert_eq!(stroke_cache_stats().0, 0);

        // Exceeding STROKE_CACHE_MAX_COORD spills to abs_coords cleanly.
        let mut far = PathBuilder::stroke(px(2.0));
        far.move_to(point(px(20_000.0), px(10.0)));
        far.line_to(point(px(20_040.0), px(30.0)));
        let far_path = far.build().unwrap();
        assert!(!far_path.data.curves.is_empty());
        assert!(far_path.data.corners[0].x >= 19_990.0);
        assert_eq!(stroke_cache_stats().0, 0);

        // Exceeding STROKE_CACHE_MAX_DASH bypasses caching without error.
        let long_dash = vec![px(2.0); STROKE_CACHE_MAX_DASH + 2];
        let mut dashed = PathBuilder::stroke(px(2.0)).dash_array(&long_dash);
        dashed.move_to(point(px(0.0), px(0.0)));
        dashed.line_to(point(px(50.0), px(0.0)));
        assert!(!dashed.build().unwrap().data.curves.is_empty());
        assert_eq!(stroke_cache_stats().0, 0);

        // Filling many distinct stroked polygons stays within STROKE_CACHE_MAX_BYTES.
        for i in 0..200u32 {
            let mut b = PathBuilder::stroke(px(2.0));
            let sides = 8 + (i % 12);
            let r = 10.0 + (i as f32) * 0.5;
            for s in 0..sides {
                let a = std::f32::consts::TAU * s as f32 / sides as f32;
                let p = point(px(r * a.cos()), px(r * a.sin()));
                if s == 0 {
                    b.move_to(p);
                } else {
                    b.line_to(p);
                }
            }
            b.close();
            let _ = b.build().unwrap();
            assert!(stroke_cache_stats().1 <= STROKE_CACHE_MAX_BYTES);
        }
        clear_stroke_cache();
        assert_eq!(stroke_cache_stats(), (0, 0));
    }

    #[test]
    fn stroke_cache_preserves_nearby_endpoints() {
        clear_stroke_cache();

        let build = |end_x: f32| {
            let mut b = PathBuilder::stroke(px(2.0));
            b.move_to(point(px(10.0), px(20.0)));
            b.line_to(point(px(end_x), px(24.0)));
            b.build().unwrap()
        };

        let first = build(22.0);
        let nearby = build(22.00005);
        assert_eq!(stroke_cache_stats().0, 2);
        assert_ne!(first.data.curves, nearby.data.curves);

        clear_stroke_cache();
        let uncached_nearby = build(22.00005);
        assert_eq!(nearby.data.curves, uncached_nearby.data.curves);
        assert_eq!(nearby.data.corners, uncached_nearby.data.corners);

        clear_stroke_cache();
    }

    #[test]
    fn stroke_fallback_preserves_original_absolute_points_with_large_offset_and_long_dash() {
        clear_stroke_cache();

        // `(0.001_f32 - 10_000.0) + 10_000.0 != 0.001_f32`, so any relative round-trip would drift.
        let p0 = point(px(10_000.0), px(10_000.0));
        let p1 = point(px(0.001), px(0.002));
        let p2 = point(px(5.125), px(0.003));
        assert_ne!((p1.x.0 - p0.x.0) + p0.x.0, p1.x.0);

        let long_dash: Vec<Pixels> = (0..(STROKE_CACHE_MAX_DASH + 4))
            .map(|i| px(if i % 2 == 0 { 6.0 } else { 3.0 }))
            .collect();
        let options = StrokeOptions {
            line_width: 2.5,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 4.0,
        };

        let mut builder = PathBuilder::default()
            .with_style(PathStyle::Stroke(options))
            .dash_array(&long_dash);
        builder.move_to(p0);
        builder.line_to(p1);
        builder.line_to(p2);
        let actual = builder.build().unwrap();
        assert_eq!(stroke_cache_stats().0, 0);

        let mut raw = tiny_skia_path::PathBuilder::new();
        raw.move_to(p0.x.0, p0.y.0);
        raw.line_to(p1.x.0, p1.y.0);
        raw.line_to(p2.x.0, p2.y.0);
        let expected_curves =
            PathBuilder::stroke_skia_path(raw.finish(), &options, Some(&long_dash)).unwrap();
        let expected = Path::from_curves(expected_curves, FillRule::NonZero);

        assert_eq!(actual.data.curves, expected.data.curves);
        assert_eq!(actual.data.corners, expected.data.corners);
    }

    #[test]
    fn stroke_cache_bounds_scratch_memory_after_large_paths() {
        clear_stroke_cache();

        let assert_scratch_bounded = || {
            STROKE_CACHE.with_borrow(|cache| {
                assert!(cache.sink.verbs.capacity() <= STROKE_CACHE_MAX_SCRATCH_VERBS);
                assert!(cache.sink.abs_coords.capacity() <= STROKE_CACHE_MAX_SCRATCH_COORDS);
                assert!(cache.rel_coords_scratch.capacity() <= STROKE_CACHE_MAX_SCRATCH_COORDS);
                assert!(cache.rel_bits_scratch.capacity() <= STROKE_CACHE_MAX_SCRATCH_COORDS);
                assert!(cache.dash_scratch.capacity() <= STROKE_CACHE_MAX_SCRATCH_DASH);
            });
        };

        let mut huge = PathBuilder::stroke(px(2.0));
        huge.move_to(point(px(0.0), px(0.0)));
        for i in 1..=2_000 {
            huge.line_to(point(px(i as f32 * 2.0), px((i % 7) as f32 * 3.0)));
        }
        assert!(!huge.build().unwrap().data.curves.is_empty());
        assert_scratch_bounded();

        // Also ensure failing large paths release oversized scratch buffers.
        let mut failing = PathBuilder::stroke(px(2.0));
        failing.move_to(point(px(0.0), px(0.0)));
        for i in 1..=2_000 {
            failing.line_to(point(px(i as f32), px(1.0)));
        }
        failing.line_to(point(px(f32::NAN), px(0.0)));
        assert!(failing.build().is_err());
        assert_scratch_bounded();

        clear_stroke_cache();
    }

    #[test]
    fn stroke_cache_falls_back_when_normalization_rounds_input_points() {
        clear_stroke_cache();

        let options = StrokeOptions {
            line_width: 2.0,
            ..Default::default()
        };
        let direct = |end_x: f32| {
            let mut raw = tiny_skia_path::PathBuilder::new();
            raw.move_to(10_000.0, 0.0);
            raw.line_to(end_x, 0.0);
            let curves = PathBuilder::stroke_skia_path(raw.finish(), &options, None).unwrap();
            Path::from_curves(curves, FillRule::NonZero)
        };
        let build = |end_x: f32| {
            let mut b = PathBuilder::default().with_style(PathStyle::Stroke(options));
            b.move_to(point(px(10_000.0), px(0.0)));
            b.line_to(point(px(end_x), px(0.0)));
            b.build().unwrap()
        };

        let p1 = build(0.0001);
        let p2 = build(0.0002);
        let expected1 = direct(0.0001);
        let expected2 = direct(0.0002);

        assert_eq!(stroke_cache_stats().0, 0);
        assert_eq!(p1.data.curves, expected1.data.curves);
        assert_eq!(p1.data.corners, expected1.data.corners);
        assert_eq!(p2.data.curves, expected2.data.curves);
        assert_eq!(p2.data.corners, expected2.data.corners);
        assert_ne!(p1.data.corners[0].x, 0.0);
        assert_ne!(p2.data.corners[0].x, 0.0);
        assert_ne!(p1.data.curves, p2.data.curves);
    }

    #[test]
    fn stroke_cache_falls_back_when_outline_translation_collapses_edges() {
        clear_stroke_cache();

        let options = StrokeOptions {
            line_width: 0.0005,
            line_cap: LineCap::Butt,
            ..Default::default()
        };
        let build_at = |y: f32| {
            let mut b = PathBuilder::default().with_style(PathStyle::Stroke(options));
            b.move_to(point(px(0.0), px(y)));
            b.line_to(point(px(10.0), px(y)));
            b.build().unwrap()
        };
        let mut raw = tiny_skia_path::PathBuilder::new();
        raw.move_to(0.0, 10_000.0);
        raw.line_to(10.0, 10_000.0);
        let expected_curves = PathBuilder::stroke_skia_path(raw.finish(), &options, None).unwrap();
        let expected = Path::from_curves(expected_curves, FillRule::NonZero);

        // Cold miss at y = 10_000 must fall back to direct stroking and not keep collapsed caps.
        let cold = build_at(10_000.0);
        assert_eq!(stroke_cache_stats().0, 0);
        assert_eq!(cold.data.curves, expected.data.curves);
        assert_eq!(cold.data.corners, expected.data.corners);

        // Prime the cache at y = 10.0, then verify a cache lookup at y = 10_000 still falls back.
        let small_y = build_at(10.0);
        assert_eq!(stroke_cache_stats().0, 1);
        assert!(small_y.data.curves.len() > expected.data.curves.len());

        let warm = build_at(10_000.0);
        assert_eq!(warm.data.curves, expected.data.curves);
        assert_eq!(warm.data.corners, expected.data.corners);

        clear_stroke_cache();
    }

    #[test]
    fn push_monotone_matches_lyon_across_monotone_and_non_monotone_quads() {
        let cases = [
            // Monotone upward & downward
            (point(0.0, 0.0), point(3.0, 2.0), point(8.0, 6.0)),
            (point(8.0, 6.0), point(3.0, 2.0), point(0.0, 0.0)),
            // Boundary-clamped monotone (ctrl on endpoint box edges)
            (point(1.0, 2.0), point(1.0, 9.0), point(7.0, 9.0)),
            // Horizontal & vertical
            (point(0.0, 5.0), point(4.0, 5.0), point(8.0, 5.0)),
            (point(5.0, 0.0), point(5.0, 4.0), point(5.0, 8.0)),
            // Non-monotone in y, x, and both
            (point(0.0, 0.0), point(4.0, 6.0), point(8.0, 1.0)),
            (point(0.0, 0.0), point(-3.0, 4.0), point(2.0, 8.0)),
            (point(0.0, 0.0), point(-4.0, 10.0), point(6.0, 2.0)),
            // Degenerate p0 == p1 with ctrl == p0 vs ctrl != p0
            (point(2.0, 3.0), point(2.0, 3.0), point(2.0, 3.0)),
            (point(2.0, 3.0), point(5.0, 7.0), point(2.0, 3.0)),
        ];
        for (p0, ctrl, p1) in cases {
            let mut fast = Vec::new();
            PathCurve::push_monotone(&mut fast, p0, ctrl, p1);

            let mut expected = Vec::new();
            let seg = QuadraticBezierSegment {
                from: lyon_path::math::point(p0.x, p0.y),
                ctrl: lyon_path::math::point(ctrl.x, ctrl.y),
                to: lyon_path::math::point(p1.x, p1.y),
            };
            seg.for_each_monotonic(&mut |m| {
                let from = point(m.from.x, m.from.y);
                let to = point(m.to.x, m.to.y);
                if from == to {
                    return;
                }
                let (p0, p1, sign) = downward(from, to);
                expected.push(PathCurve::new(p0, point(m.ctrl.x, m.ctrl.y), p1, sign));
            });
            assert_eq!(fast, expected, "quad ({p0:?}, {ctrl:?}, {p1:?})");
        }
    }
}

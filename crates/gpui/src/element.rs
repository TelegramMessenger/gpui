//! Elements are the workhorses of GPUI. They are responsible for laying out and painting all of
//! the contents of a window. Elements form a tree and are laid out according to the web layout
//! standards as implemented by [taffy](https://github.com/DioxusLabs/taffy). Most of the time,
//! you won't need to interact with this module or these APIs directly. Elements provide their
//! own APIs and GPUI, or other element implementation, uses the APIs in this module to convert
//! that element tree into the pixels you see on the screen.
//!
//! # Element Basics
//!
//! Elements are constructed by calling [`Render::render()`] on the root view of the window,
//! which recursively constructs the element tree from the current state of the application,.
//! These elements are then laid out by Taffy, and painted to the screen according to their own
//! implementation of [`Element::paint()`]. Before the start of the next frame, the entire element
//! tree and any callbacks they have registered with GPUI are dropped and the process repeats.
//!
//! But some state is too simple and voluminous to store in every view that needs it, e.g.
//! whether a hover has been started or not. For this, GPUI provides the [`Element::PrepaintState`], associated type.
//!
//! # Implementing your own elements
//!
//! Elements are intended to be the low level, imperative API to GPUI. They are responsible for upholding,
//! or breaking, GPUI's features as they deem necessary. As an example, most GPUI elements are expected
//! to stay in the bounds that their parent element gives them. But with [`Window::with_content_mask`],
//! you can ignore this restriction and paint anywhere inside of the window's bounds. This is useful for overlays
//! and popups and anything else that shows up 'on top' of other elements.
//! With great power, comes great responsibility.
//!
//! However, most of the time, you won't need to implement your own elements. GPUI provides a number of
//! elements that should cover most common use cases out of the box and it's recommended that you use those
//! to construct `components`, using the [`RenderOnce`] trait and the `#[derive(IntoElement)]` macro. Only implement
//! elements when you need to take manual control of the layout and painting process, such as when using
//! your own custom layout algorithm or rendering a code editor.

#[cfg(any(feature = "inspector", debug_assertions))]
use crate::InspectorElementPath;
use crate::{
    A11ySubtreeBuilder, App, AvailableSpace, Bounds, Context, Div, DivFrameState, ElementId,
    FocusHandle, InspectorElementId, LayoutId, Pixels, Point, SharedString, Size, Stateful, Style,
    StyledText, Svg, Window, arena::ArenaBox, key_dispatch::DispatchNodeId, util::FluentBuilder,
    window::try_with_active_element_arena,
};
use gpui_util::collections::FxHasher;
use std::{
    any::Any,
    fmt::{self, Debug, Display},
    panic,
    sync::Arc,
};

/// Implemented by types that participate in laying out and painting the contents of a window.
/// Elements form a tree and are laid out according to web-based layout rules, as implemented by Taffy.
/// You can create custom elements by implementing this trait, see the module-level documentation
/// for more details.
pub trait Element: 'static + Sized {
    /// The type of state returned from [`Element::request_layout`]. A mutable reference to this state is subsequently
    /// provided to [`Element::prepaint`] and [`Element::paint`].
    type RequestLayoutState: 'static;

    /// The type of state returned from [`Element::prepaint`]. A mutable reference to this state is subsequently
    /// provided to [`Element::paint`].
    type PrepaintState: 'static;

    /// If this element has a unique identifier, return it here. This is used to track elements across frames, and
    /// will cause a GlobalElementId to be passed to the request_layout, prepaint, and paint methods.
    ///
    /// The global id can in turn be used to access state that's connected to an element with the same id across
    /// frames. This id must be unique among children of the first containing element with an id.
    fn id(&self) -> Option<ElementId>;

    /// Source location where this element was constructed, used to disambiguate elements in the
    /// inspector and navigate to their source code.
    fn source_location(&self) -> Option<&'static panic::Location<'static>>;

    /// Before an element can be painted, we need to know where it's going to be and how big it is.
    /// Use this method to request a layout from Taffy and initialize the element's state.
    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState);

    /// After laying out an element, we need to commit its bounds to the current frame for hitbox
    /// purposes. The state argument is the same state that was returned from [`Element::request_layout()`].
    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState;

    /// Once layout has been completed, this method will be called to paint the element to the screen.
    /// The state argument is the same state that was returned from [`Element::request_layout()`].
    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    );

    /// Returns the accessible role for this element, if any.
    /// Elements that return `None` are not included in the accessibility tree.
    ///
    /// Note: inclusion in accessibility tree requires non-`None` [`id`][Element::id].
    ///
    /// See the [accessibility guide](https://gpui.rs/docs/app/accessibility/) for an overview.
    fn a11y_role(&self) -> Option<accesskit::Role> {
        None
    }

    /// Write accessibility properties to the given node.
    /// Called only when `a11y_role()` returns `Some`.
    ///
    /// See the [accessibility guide](https://gpui.rs/docs/app/accessibility/) for an overview.
    fn write_a11y_info(&self, _node: &mut accesskit::Node) {}

    /// Add synthetic child nodes to an [`Element`] that has an
    /// [`.id()`][Element::id] and a [`.role()`][Element::a11y_role].
    ///
    /// Some elements may want to inject accessibility nodes that do not
    /// correspond to any GPUI element. For example, a custom text field element
    /// may want to inject synthetic child nodes for the text content.
    ///
    /// See [Synthetic children](https://gpui.rs/docs/app/accessibility/#synthetic-children) in
    /// the accessibility guide for more detail.
    fn a11y_synthetic_children(
        &mut self,
        _prepaint: &mut Self::PrepaintState,
        _builder: &mut A11ySubtreeBuilder,
    ) {
    }

    /// Convert this element into a dynamically-typed [`AnyElement`].
    fn into_any(self) -> AnyElement {
        AnyElement::new_please_call_into_any_to_avoid_double_box(self)
    }
}

impl<T: Element> IntoElement for T {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// Implemented by any type that can be converted into an element.
pub trait IntoElement: Sized {
    /// The specific type of element into which the implementing type is converted.
    /// Useful for converting other types into elements automatically, like Strings
    type Element: Element;

    /// Convert self into a type that implements [`Element`].
    fn into_element(self) -> Self::Element;

    /// Convert self into a dynamically-typed [`AnyElement`].
    fn into_any_element(self) -> AnyElement {
        self.into_element().into_any()
    }
}

impl<T: IntoElement> FluentBuilder for T {}

/// An object that can be drawn to the screen. This is the trait that distinguishes "views" from
/// other entities. Views are `Entity`'s which `impl Render` and drawn to the screen.
pub trait Render: 'static + Sized {
    /// Render this view into an element tree.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement;
}

impl Render for Empty {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// You can derive [`IntoElement`] on any type that implements this trait.
/// It is used to construct reusable `components` out of plain data. Think of
/// components as a recipe for a certain pattern of elements. RenderOnce allows
/// you to invoke this pattern, without breaking the fluent builder pattern of
/// the element APIs.
pub trait RenderOnce: 'static {
    /// Render this component into an element tree. Note that this method
    /// takes ownership of self, as compared to [`Render::render()`] method
    /// which takes a mutable reference.
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement;
}

/// This is a helper trait to provide a uniform interface for constructing elements that
/// can accept any number of any kind of child elements
pub trait ParentElement {
    /// Extend this element's children with the given child elements.
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>);

    /// Add a single child element to this element.
    fn child(mut self, child: impl IntoElement) -> Self
    where
        Self: Sized,
    {
        self.extend(std::iter::once(child.into_any_element()));
        self
    }

    /// Add multiple child elements to this element.
    fn children(mut self, children: impl IntoIterator<Item = impl IntoElement>) -> Self
    where
        Self: Sized,
    {
        self.extend(children.into_iter().map(|child| child.into_any_element()));
        self
    }
}

/// A globally unique identifier for an element, used to track state across frames.
///
/// The hash of the id path is computed once, when the id is built. Every
/// element with an id is looked up in the element-state maps of two frames
/// and recorded as accessed on every frame it is drawn, and each of those
/// hashes the whole path — every ancestor's id, string names byte by byte —
/// so on a deep tree the hashing alone was a visible share of a frame.
#[derive(Clone, Debug)]
pub struct GlobalElementId {
    ids: Arc<[ElementId]>,
    hash: PathHash,
}

/// The hash of an element id path. Every path hash is folded from [`PathHash::EMPTY`] with
/// [`PathHash::extend`], one id at a time, so the window can keep the hash of each prefix
/// of its id stack and never re-hash a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PathHash(u64);

impl PathHash {
    /// The hash of an empty id path.
    pub(crate) const EMPTY: Self = Self(0);

    /// The hash of this path with `id` appended.
    pub(crate) fn extend(self, id: &ElementId) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hasher = FxHasher::with_seed(self.0 as usize);
        id.hash(&mut hasher);
        Self(hasher.finish())
    }

    /// For places without room for the whole hash, where a rare collision does no harm.
    #[inline]
    pub(crate) fn lower_half(self) -> u32 {
        self.0 as u32
    }

    /// Distinguishes layout scopes at different record nesting depths (e.g., a cached
    /// view's outer placeholder box in its parent vs. its inner root element).
    #[inline]
    pub(crate) fn mix_depth(self, depth: usize) -> Self {
        if depth == 0 {
            self
        } else {
            Self(
                self.0
                    .wrapping_add((depth as u64).wrapping_mul(0x9e3779b97f4a7c15)),
            )
        }
    }
}

impl GlobalElementId {
    pub(crate) fn new(ids: &[ElementId]) -> Self {
        let hash = ids.iter().fold(PathHash::EMPTY, PathHash::extend);
        Self::with_hash(ids, hash)
    }

    /// `ids` with its hash already known, as the window's id stack keeps it.
    pub(crate) fn with_hash(ids: &[ElementId], hash: PathHash) -> Self {
        debug_assert_eq!(hash, ids.iter().fold(PathHash::EMPTY, PathHash::extend));
        Self {
            ids: Arc::from(ids),
            hash,
        }
    }

    fn push_id(&self, window: &mut Window) {
        if let Some(id) = self.last() {
            window
                .element_id_stack
                .push_with_hash(id.clone(), self.hash);
        }
        debug_assert_eq!(&**self, &*window.element_id_stack);
    }

    pub(crate) fn accesskit_node_id(&self) -> accesskit::NodeId {
        accesskit::NodeId(self.hash.0)
    }
}

/// An ID path with its hash. A map of [`GlobalElementId`]s can be searched for any such path,
/// without building the ID, which copies the whole path.
pub(crate) trait ElementPath {
    fn ids_and_hash(&self) -> (&[ElementId], PathHash);
}

impl ElementPath for GlobalElementId {
    fn ids_and_hash(&self) -> (&[ElementId], PathHash) {
        (&self.ids, self.hash)
    }
}

impl<'a> std::borrow::Borrow<dyn ElementPath + 'a> for GlobalElementId {
    fn borrow(&self) -> &(dyn ElementPath + 'a) {
        self
    }
}

impl std::hash::Hash for dyn ElementPath + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // The same as for a `GlobalElementId`.
        let (_, hash) = self.ids_and_hash();
        state.write_u64(hash.0);
    }
}

impl PartialEq for dyn ElementPath + '_ {
    fn eq(&self, other: &Self) -> bool {
        let ((ids, hash), (other_ids, other_hash)) = (self.ids_and_hash(), other.ids_and_hash());
        hash == other_hash && ids == other_ids
    }
}

impl Eq for dyn ElementPath + '_ {}

impl Default for GlobalElementId {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl std::ops::Deref for GlobalElementId {
    type Target = [ElementId];

    fn deref(&self) -> &Self::Target {
        &self.ids
    }
}

impl PartialEq for GlobalElementId {
    fn eq(&self, other: &Self) -> bool {
        let Self { ids, hash } = self;
        *hash == other.hash && (Arc::ptr_eq(ids, &other.ids) || *ids == other.ids)
    }
}

impl Eq for GlobalElementId {}

impl std::hash::Hash for GlobalElementId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let Self { ids: _, hash } = self;
        state.write_u64(hash.0);
    }
}

impl Display for GlobalElementId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, element_id) in self.ids.iter().enumerate() {
            if i > 0 {
                write!(f, ".")?;
            }
            write!(f, "{}", element_id)?;
        }
        Ok(())
    }
}

trait ElementObject {
    fn inner_element(&mut self) -> &mut dyn Any;

    fn request_layout(&mut self, window: &mut Window, cx: &mut App) -> LayoutId;

    fn prepaint(&mut self, window: &mut Window, cx: &mut App);

    fn paint(&mut self, window: &mut Window, cx: &mut App);

    fn is_pure_visual(&self) -> bool;

    fn is_pure_inline_visual(&self) -> bool;

    fn layout_as_root(
        &mut self,
        available_space: Size<AvailableSpace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Size<Pixels>;
}

/// A wrapper around an implementer of [`Element`] that allows it to be drawn in a window.
///
/// Keeping `global_id`, `inspector_id`, `request_layout`, and `prepaint` in separate slots
/// alongside the small copyable [`DrawPhase`] lets phase transitions mutate state in place
/// instead of moving the whole phase enum out and back via `mem::take`.
pub struct Drawable<E: Element> {
    /// The drawn element.
    pub element: E,
    phase: DrawPhase,
    global_id: Option<GlobalElementId>,
    inspector_id: Option<InspectorElementId>,
    request_layout: Option<E::RequestLayoutState>,
    prepaint: Option<E::PrepaintState>,
}

#[derive(Clone, Copy, Default)]
enum DrawPhase {
    #[default]
    Start,
    RequestLayout {
        layout_id: LayoutId,
    },
    LayoutComputed {
        layout_id: LayoutId,
        available_space: Size<AvailableSpace>,
    },
    Prepaint {
        node_id: DispatchNodeId,
        bounds: Bounds<Pixels>,
    },
    PrepaintSkipped {
        layout_id: LayoutId,
        element_offset: Point<Pixels>,
    },
    Painted,
}

/// A wrapper around an implementer of [`Element`] that allows it to be drawn in a window.
impl<E: Element> Drawable<E> {
    pub(crate) fn new(element: E) -> Self {
        Drawable {
            element,
            phase: DrawPhase::Start,
            global_id: None,
            inspector_id: None,
            request_layout: None,
            prepaint: None,
        }
    }

    /// Whether the element can track focus or handle keys or actions. Any type that isn't listed
    /// here might, because it gets the window in every phase.
    #[inline]
    fn needs_dispatch_node(element: &E) -> bool {
        #[inline]
        fn downcast<T: 'static>(element: &dyn Any) -> Option<&T> {
            element.downcast_ref().or_else(|| {
                element
                    .downcast_ref::<Stateful<T>>()
                    .map(|stateful| &stateful.element)
            })
        }

        let element: &dyn Any = element;
        if let Some(div) = downcast::<Div>(element) {
            div.needs_dispatch_node()
        } else if let Some(svg) = downcast::<Svg>(element) {
            svg.needs_dispatch_node()
        } else {
            !(element.is::<SharedString>()
                || element.is::<&'static str>()
                || element.is::<StyledText>()
                || element.is::<Empty>())
        }
    }

    /// Whether this element and all of its descendants can only emit clipped visual
    /// primitives during `paint` (no element or inspector IDs, no listeners, no callbacks,
    /// no hitboxes, and no custom paint side effects).
    #[inline]
    fn is_pure_visual(&self) -> bool {
        if self.global_id.is_some() || self.inspector_id.is_some() {
            return false;
        }
        let element: &dyn Any = &self.element;
        if element.is::<Div>() {
            self.request_layout
                .as_ref()
                .and_then(|state| (state as &dyn Any).downcast_ref::<DivFrameState>())
                .is_some_and(DivFrameState::is_pure_visual)
        } else {
            element.is::<SharedString>()
                || element.is::<&'static str>()
                || element.is::<StyledText>()
                || element.is::<Empty>()
        }
    }

    /// Whether this element and all of its descendants are pure inline visual elements:
    /// they never read `window.text_style()` / `window.text_align()` during `prepaint` or
    /// `paint`, have no element/inspector IDs, hooks, hitboxes, or callbacks, and expose
    /// no prepaint state to external callers (notably excluding [`StyledText`]).
    #[inline]
    fn is_pure_inline_visual(&self) -> bool {
        if self.global_id.is_some() || self.inspector_id.is_some() {
            return false;
        }
        let element: &dyn Any = &self.element;
        if element.is::<Div>() {
            self.request_layout
                .as_ref()
                .and_then(|state| (state as &dyn Any).downcast_ref::<DivFrameState>())
                .is_some_and(DivFrameState::is_pure_inline_visual)
        } else {
            element.is::<SharedString>() || element.is::<&'static str>() || element.is::<Empty>()
        }
    }

    fn request_layout(&mut self, window: &mut Window, cx: &mut App) -> LayoutId {
        match self.phase {
            DrawPhase::Start => {
                let global_id = self
                    .element
                    .id()
                    .map(|element_id| prepare_element_id(element_id, window));

                let inspector_id;
                #[cfg(any(feature = "inspector", debug_assertions))]
                {
                    inspector_id = if window.inspector_enabled() {
                        self.element
                            .source_location()
                            .map(|source| prepare_inspector_id(source, window))
                    } else {
                        None
                    };
                }
                #[cfg(not(any(feature = "inspector", debug_assertions)))]
                {
                    inspector_id = None;
                }

                let (layout_id, request_layout) = self.element.request_layout(
                    global_id.as_ref(),
                    inspector_id.as_ref(),
                    window,
                    cx,
                );

                if global_id.is_some() {
                    window.element_id_stack.pop();
                }

                self.global_id = global_id;
                self.inspector_id = inspector_id;
                self.request_layout = Some(request_layout);
                self.phase = DrawPhase::RequestLayout { layout_id };
                layout_id
            }
            DrawPhase::RequestLayout { .. }
            | DrawPhase::LayoutComputed { .. }
            | DrawPhase::Prepaint { .. }
            | DrawPhase::PrepaintSkipped { .. }
            | DrawPhase::Painted => panic!("must call request_layout only once"),
        }
    }

    pub(crate) fn prepaint(&mut self, window: &mut Window, cx: &mut App) {
        let layout_id = match self.phase {
            DrawPhase::RequestLayout { layout_id }
            | DrawPhase::LayoutComputed { layout_id, .. } => layout_id,
            DrawPhase::Start
            | DrawPhase::Prepaint { .. }
            | DrawPhase::PrepaintSkipped { .. }
            | DrawPhase::Painted => {
                panic!("must call request_layout before prepaint")
            }
        };

        // When prepainting directly into the root frame under an empty content clip, a
        // pure-inline-visual subtree cannot register hitboxes/focus/listeners, needs no
        // dispatch node, and has no externally observable prepaint state. If an ancestor
        // widens the clip during `paint`, `paint_inner` runs this prepaint lazily.
        if self.is_pure_inline_visual() && window.can_skip_pure_inline_prepaint(cx) {
            self.phase = DrawPhase::PrepaintSkipped {
                layout_id,
                element_offset: window.element_offset(),
            };
            return;
        }

        self.prepaint_inner(layout_id, window, cx);
    }

    fn prepaint_inner(&mut self, layout_id: LayoutId, window: &mut Window, cx: &mut App) {
        // Reset phase before calling into the element so a panic leaves the drawable unusable.
        self.phase = DrawPhase::Start;

        let global_id = self.global_id.as_ref();
        let inspector_id = self.inspector_id.as_ref();
        if let Some(id) = global_id {
            id.push_id(window);
        }

        let bounds = window.layout_bounds(layout_id);
        let mut pushed_a11y_node = false;
        if window.a11y.is_active() {
            if let Some(global_id) = global_id {
                if let Some(role) = self.element.a11y_role() {
                    let node_id = global_id.accesskit_node_id();
                    let mut node = accesskit::Node::new(role);
                    let scale = window.scale_factor();
                    node.set_bounds(a11y_device_rect(bounds, scale));
                    self.element.write_a11y_info(&mut node);
                    let content_mask = window.content_mask();
                    pushed_a11y_node = window.a11y.push_node(node_id, node, bounds, content_mask);
                    #[cfg(debug_assertions)]
                    if pushed_a11y_node {
                        let view = window
                            .a11y
                            .view_type_names
                            .get(&window.current_view())
                            .copied();
                        let source_location = self.element.source_location();
                        window.a11y.nodes.record_node_info(
                            node_id,
                            crate::window::a11y::debug::NodeDebugInfo {
                                synthetic: false,
                                view,
                                element_id: global_id.last().map(|id| format!("{id:?}")),
                                source_location,
                            },
                        );
                    }
                }
            }
        }

        let needs_node = Self::needs_dispatch_node(&self.element);
        let request_layout = self
            .request_layout
            .as_mut()
            .expect("request_layout state missing");
        let (node_id, mut prepaint) =
            window.prepaint_dispatch_node(layout_id, needs_node, |window| {
                self.element
                    .prepaint(global_id, inspector_id, bounds, request_layout, window, cx)
            });

        if pushed_a11y_node {
            if let Some(global_id) = global_id {
                #[cfg(debug_assertions)]
                let creator = crate::window::a11y::debug::NodeCreator {
                    view: window
                        .a11y
                        .view_type_names
                        .get(&window.current_view())
                        .copied(),
                    element_id: global_id.last().map(|id| format!("{id:?}")),
                    source_location: self.element.source_location(),
                };
                let mut builder =
                    A11ySubtreeBuilder::new(global_id.accesskit_node_id(), &mut window.a11y.nodes);
                #[cfg(debug_assertions)]
                {
                    builder = builder.with_creator(creator);
                }
                self.element
                    .a11y_synthetic_children(&mut prepaint, &mut builder);
            }
            window.a11y.nodes.pop();
        }

        if global_id.is_some() {
            window.element_id_stack.pop();
        }

        self.prepaint = Some(prepaint);
        self.phase = DrawPhase::Prepaint { node_id, bounds };
    }

    fn finish_skipped_prepaint(
        &mut self,
        layout_id: LayoutId,
        element_offset: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> (DispatchNodeId, Bounds<Pixels>) {
        let prev_phase = window
            .invalidator
            .swap_phase(crate::window::DrawPhase::Prepaint);
        window.with_absolute_element_offset(element_offset, |window| {
            self.prepaint_inner(layout_id, window, cx);
        });
        window.invalidator.set_phase(prev_phase);
        let DrawPhase::Prepaint { node_id, bounds } = self.phase else {
            unreachable!("pure-inline-visual lazy prepaint must produce Prepaint phase");
        };
        (node_id, bounds)
    }

    fn paint_inner(&mut self, window: &mut Window, cx: &mut App) {
        let (node_id, bounds) = match self.phase {
            DrawPhase::Prepaint { node_id, bounds } => {
                self.phase = DrawPhase::Painted;
                // When painting directly into the root scene under an empty content clip, a
                // pure-visual subtree cannot emit any visible primitive or run any callback.
                if self.is_pure_visual()
                    && window.rendered_frame.records.is_at_root()
                    && !window.rendered_frame.scene.composite_recording()
                    && window.content_mask().bounds.is_empty()
                {
                    return;
                }
                (node_id, bounds)
            }
            DrawPhase::PrepaintSkipped {
                layout_id,
                element_offset,
            } => {
                if window.rendered_frame.records.is_at_root()
                    && !window.rendered_frame.scene.composite_recording()
                    && window.content_mask().bounds.is_empty()
                {
                    self.phase = DrawPhase::Painted;
                    return;
                }
                let result = self.finish_skipped_prepaint(layout_id, element_offset, window, cx);
                self.phase = DrawPhase::Painted;
                result
            }
            DrawPhase::Start
            | DrawPhase::RequestLayout { .. }
            | DrawPhase::LayoutComputed { .. }
            | DrawPhase::Painted => panic!("must call prepaint before paint"),
        };

        let global_id = self.global_id.as_ref();
        let inspector_id = self.inspector_id.as_ref();
        let request_layout = self
            .request_layout
            .as_mut()
            .expect("request_layout state missing");
        let prepaint = self.prepaint.as_mut().expect("prepaint state missing");

        if let Some(id) = global_id {
            id.push_id(window);
        }

        window.paint_dispatch_node(node_id, |window| {
            self.element.paint(
                global_id,
                inspector_id,
                bounds,
                request_layout,
                prepaint,
                window,
                cx,
            );
        });

        if global_id.is_some() {
            window.element_id_stack.pop();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn paint(
        &mut self,
        window: &mut Window,
        cx: &mut App,
    ) -> (E::RequestLayoutState, E::PrepaintState) {
        if let DrawPhase::PrepaintSkipped {
            layout_id,
            element_offset,
        } = self.phase
        {
            self.finish_skipped_prepaint(layout_id, element_offset, window, cx);
        }
        self.paint_inner(window, cx);
        self.global_id = None;
        self.inspector_id = None;
        (
            self.request_layout
                .take()
                .expect("request_layout state missing"),
            self.prepaint.take().expect("prepaint state missing"),
        )
    }

    fn paint_in_place(&mut self, window: &mut Window, cx: &mut App) {
        self.paint_inner(window, cx);
        self.global_id = None;
        self.inspector_id = None;
        self.request_layout = None;
        self.prepaint = None;
    }

    pub(crate) fn layout_as_root(
        &mut self,
        available_space: Size<AvailableSpace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Size<Pixels> {
        if matches!(self.phase, DrawPhase::Start) {
            self.request_layout(window, cx);
        }

        let layout_id = match self.phase {
            DrawPhase::RequestLayout { layout_id } => {
                window.compute_layout(layout_id, available_space, cx);
                self.phase = DrawPhase::LayoutComputed {
                    layout_id,
                    available_space,
                };
                layout_id
            }
            DrawPhase::LayoutComputed {
                layout_id,
                available_space: prev_available_space,
            } => {
                if available_space != prev_available_space {
                    window.compute_layout(layout_id, available_space, cx);
                    self.phase = DrawPhase::LayoutComputed {
                        layout_id,
                        available_space,
                    };
                }
                layout_id
            }
            DrawPhase::Start
            | DrawPhase::Prepaint { .. }
            | DrawPhase::PrepaintSkipped { .. }
            | DrawPhase::Painted => {
                panic!("cannot measure after painting")
            }
        };

        window.layout_root_size(layout_id)
    }
}

impl<E> ElementObject for Drawable<E>
where
    E: Element,
    E::RequestLayoutState: 'static,
{
    fn inner_element(&mut self) -> &mut dyn Any {
        &mut self.element
    }

    #[inline]
    fn request_layout(&mut self, window: &mut Window, cx: &mut App) -> LayoutId {
        Drawable::request_layout(self, window, cx)
    }

    #[inline]
    fn prepaint(&mut self, window: &mut Window, cx: &mut App) {
        Drawable::prepaint(self, window, cx);
    }

    #[inline]
    fn paint(&mut self, window: &mut Window, cx: &mut App) {
        Drawable::paint_in_place(self, window, cx);
    }

    #[inline]
    fn is_pure_visual(&self) -> bool {
        Drawable::is_pure_visual(self)
    }

    #[inline]
    fn is_pure_inline_visual(&self) -> bool {
        Drawable::is_pure_inline_visual(self)
    }

    #[inline]
    fn layout_as_root(
        &mut self,
        available_space: Size<AvailableSpace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Size<Pixels> {
        Drawable::layout_as_root(self, available_space, window, cx)
    }
}

/// Out-of-line element data lives in the frame arena during draws and on the
/// heap when constructed outside a draw.
pub(crate) enum ElementBox<T: ?Sized> {
    Arena(ArenaBox<T>),
    Heap(Box<T>),
}

impl<T: 'static> ElementBox<T> {
    /// The initializer runs with the arena borrowed, so it must not build other elements.
    #[inline]
    pub(crate) fn new_with(init: impl FnOnce() -> T) -> Self {
        match try_with_active_element_arena(init, |arena, init| {
            if arena.fits_in_chunk::<T>() {
                Ok(Self::Arena(arena.alloc(init)))
            } else {
                Err(init)
            }
        }) {
            Ok(Ok(boxed)) => boxed,
            Ok(Err(init)) | Err(init) => Self::Heap(Box::new(init())),
        }
    }
}

/// Coerce the concrete value to a trait object after allocating it. The two
/// arms use different unsizing operations (`ArenaBox::map` vs `Box` coercion).
macro_rules! element_box {
    ($value:expr, $target:ty) => {{
        use $crate::element::ElementBox;
        let value = $value;
        match ElementBox::new_with(|| value) {
            ElementBox::Arena(value) => ElementBox::Arena(value.map::<$target>(|value| value)),
            ElementBox::Heap(value) => ElementBox::Heap(value),
        }
    }};
}
pub(crate) use element_box;

impl<T: ?Sized> std::ops::Deref for ElementBox<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        match self {
            Self::Arena(value) => value,
            Self::Heap(value) => value,
        }
    }
}

impl<T: ?Sized> std::ops::DerefMut for ElementBox<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        match self {
            Self::Arena(value) => value,
            Self::Heap(value) => value,
        }
    }
}

/// A dynamically typed element that can be used to store any element type.
pub struct AnyElement(ElementBox<dyn ElementObject>);

impl AnyElement {
    /// Boxes `element` into an `AnyElement`, erasing its concrete type.
    ///
    /// This always allocates and always adds a level of boxing, even when `element` is
    /// already an [`AnyElement`], which would nest one `AnyElement` inside another. Call
    /// [`Element::into_any`] instead; it skips the wrapper for `AnyElement` itself.
    fn new_please_call_into_any_to_avoid_double_box<E>(element: E) -> Self
    where
        E: 'static + Element,
        E::RequestLayoutState: Any,
    {
        // Built in place: this runs for every element of every frame.
        AnyElement(match ElementBox::new_with(|| Drawable::new(element)) {
            ElementBox::Arena(element) => {
                ElementBox::Arena(element.map(|element| element as &mut dyn ElementObject))
            }
            ElementBox::Heap(element) => ElementBox::Heap(element),
        })
    }

    /// Attempt to downcast a reference to the boxed element to a specific type.
    pub fn downcast_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.0.inner_element().downcast_mut::<T>()
    }

    /// Request the layout ID of the element stored in this `AnyElement`.
    /// Used for laying out child elements in a parent element.
    pub fn request_layout(&mut self, window: &mut Window, cx: &mut App) -> LayoutId {
        self.0.request_layout(window, cx)
    }

    /// Prepares the element to be painted by storing its bounds, giving it a chance to draw hitboxes and
    /// request autoscroll before the final paint pass is confirmed.
    pub fn prepaint(&mut self, window: &mut Window, cx: &mut App) -> Option<FocusHandle> {
        window.prepaint_and_find_focus(cx, |window, cx| self.0.prepaint(window, cx))
    }

    /// Paints the element stored in this `AnyElement`.
    pub fn paint(&mut self, window: &mut Window, cx: &mut App) {
        self.0.paint(window, cx);
    }

    #[inline]
    pub(crate) fn is_pure_visual(&self) -> bool {
        self.0.is_pure_visual()
    }

    #[inline]
    pub(crate) fn is_pure_inline_visual(&self) -> bool {
        self.0.is_pure_inline_visual()
    }

    /// Performs layout for this element within the given available space and returns the
    /// size it takes up, including its margins.
    pub fn layout_as_root(
        &mut self,
        available_space: Size<AvailableSpace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Size<Pixels> {
        self.0.layout_as_root(available_space, window, cx)
    }

    /// Prepaints this element at the given absolute origin.
    /// If any element in the subtree beneath this element is focused, its FocusHandle is returned.
    pub fn prepaint_at(
        &mut self,
        origin: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<FocusHandle> {
        window.with_absolute_element_offset(origin, |window| self.prepaint(window, cx))
    }

    /// Performs layout on this element in the available space, then prepaints it at the given absolute origin.
    /// If any element in the subtree beneath this element is focused, its FocusHandle is returned.
    pub fn prepaint_as_root(
        &mut self,
        origin: Point<Pixels>,
        available_space: Size<AvailableSpace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<FocusHandle> {
        self.layout_as_root(available_space, window, cx);
        window.with_absolute_element_offset(origin, |window| self.prepaint(window, cx))
    }
}

impl Element for AnyElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let layout_id = self.request_layout(window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.paint(window, cx);
    }

    fn into_any(self) -> AnyElement {
        self
    }
}

/// The empty element, which renders nothing.
pub struct Empty;

impl Element for Empty {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (
            window.request_layout(
                Style {
                    display: crate::Display::None,
                    ..Default::default()
                },
                None,
                cx,
            ),
            (),
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

#[inline(never)]
fn prepare_element_id(element_id: ElementId, window: &mut Window) -> GlobalElementId {
    window.element_id_stack.push(element_id);
    window.current_global_id()
}

#[cfg(any(feature = "inspector", debug_assertions))]
#[inline(never)]
fn prepare_inspector_id(
    source: &'static panic::Location<'static>,
    window: &mut Window,
) -> InspectorElementId {
    let path = InspectorElementPath {
        global_id: window.element_id_stack.global_id(),
        source_location: source,
    };
    window.build_inspector_element_id(path)
}

/// Converts logical bounds to device-pixel accessibility edges, rounding each edge.
/// Some accessibility bridges truncate node bounds to whole pixels, so an edge a hair
/// under a device pixel would otherwise land one pixel short.
fn a11y_device_rect(bounds: Bounds<Pixels>, scale: f32) -> accesskit::Rect {
    let edge = |value: f32| crate::util::round_to_device_pixel(value, scale) as f64;
    accesskit::Rect {
        x0: edge(bounds.origin.x.0),
        y0: edge(bounds.origin.y.0),
        x1: edge(bounds.origin.x.0 + bounds.size.width.0),
        y1: edge(bounds.origin.y.0 + bounds.size.height.0),
    }
}

#[cfg(test)]
mod global_element_id_tests {
    use super::*;
    use std::hash::{Hash, Hasher};

    fn path(depth: usize, leaf: u64) -> Vec<ElementId> {
        let mut ids: Vec<ElementId> = (0..depth as u64)
            .map(|level| ElementId::NamedInteger("some-container-element".into(), level))
            .collect();
        ids.push(ElementId::NamedInteger("leaf".into(), leaf));
        ids
    }

    fn fx_hash(value: &impl Hash) -> u64 {
        let mut hasher = FxHasher::default();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn equal_paths_are_equal_and_hash_alike() {
        let a = GlobalElementId::new(&path(8, 1));
        let b = GlobalElementId::new(&path(8, 1));
        let c = GlobalElementId::new(&path(8, 2));
        let shallower = GlobalElementId::new(&path(7, 1));
        assert_eq!(a, b);
        assert_eq!(fx_hash(&a), fx_hash(&b));
        assert_eq!(a.accesskit_node_id(), b.accesskit_node_id());
        assert_ne!(a, c);
        assert_ne!(a, shallower);
        assert_ne!(fx_hash(&a), fx_hash(&c));
        assert_eq!(&*a, path(8, 1).as_slice());
        assert_eq!(a.to_string(), b.to_string());
        assert_eq!(GlobalElementId::default(), GlobalElementId::new(&[]));
    }

    #[crate::test]
    fn changing_id_keeps_the_layout_path(cx: &mut crate::TestAppContext) {
        struct ChangingId([Option<ElementId>; 3]);

        impl Element for ChangingId {
            type RequestLayoutState = GlobalElementId;
            type PrepaintState = ();

            fn id(&self) -> Option<ElementId> {
                self.0[0].clone()
            }

            fn source_location(&self) -> Option<&'static panic::Location<'static>> {
                None
            }

            fn request_layout(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                window: &mut Window,
                cx: &mut App,
            ) -> (LayoutId, GlobalElementId) {
                self.0.rotate_left(1);
                let layout = window.request_layout(Style::default(), None, cx);
                (layout, window.element_id_stack.global_id())
            }

            fn prepaint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                path: &mut GlobalElementId,
                window: &mut Window,
                _: &mut App,
            ) {
                assert_eq!(window.element_id_stack.global_id(), *path);
                self.0.rotate_left(1);
            }

            fn paint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                path: &mut GlobalElementId,
                _: &mut (),
                window: &mut Window,
                _: &mut App,
            ) {
                assert_eq!(window.element_id_stack.global_id(), *path);
            }
        }

        use crate::{InteractiveElement as _, ParentElement as _, div, px, size};
        cx.add_empty_window().update(|window, cx| {
            for ids in [
                [None, Some(1), Some(2)],
                [Some(1), None, Some(2)],
                [Some(1), Some(2), None],
            ] {
                window.draw_element_for_test(
                    Point::default(),
                    size(px(100.), px(100.)).into(),
                    |_, _| {
                        div()
                            .id("parent")
                            .child(ChangingId(ids.map(|id| id.map(ElementId::Integer))))
                    },
                    cx,
                );
                assert_eq!(
                    window.element_id_stack.global_id(),
                    GlobalElementId::default()
                );
            }
        });
    }

    /// A window of `items` columns of `depth` nested stateful divs — the
    /// shape of a list of cards — drawn from scratch on every frame.
    struct DeepStatefulTree {
        items: usize,
        depth: usize,
    }

    impl crate::Render for DeepStatefulTree {
        fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
            use crate::{InteractiveElement as _, ParentElement as _, Styled as _, div, px};
            let depth = self.depth;
            div()
                .flex()
                .flex_wrap()
                .size_full()
                .children((0..self.items).map(move |item| {
                    let mut element = div().id(("leaf", item as u64)).size(px(2.));
                    for level in (0..depth).rev() {
                        element = div()
                            .id(("some-container-element", level as u64))
                            .child(element);
                    }
                    element.id(("item", item as u64)).size(px(4.))
                }))
        }
    }

    /// Frame cost of a tree of stateful elements: every one of them builds a
    /// `GlobalElementId` and looks its state up in two frames' maps.
    ///
    /// `cargo test -p gpui --release --lib global_element_id_tests::frame_cost -- --ignored --nocapture`
    #[crate::test]
    #[ignore = "prints timings; run by hand"]
    fn frame_cost(cx: &mut crate::TestAppContext) {
        use crate::AppContext as _;
        for (items, depth) in [(500, 4), (500, 12), (2000, 12)] {
            let window = cx.add_window(move |_, _| DeepStatefulTree { items, depth });
            let window = crate::AnyWindowHandle::from(window);
            let frame = |cx: &mut crate::TestAppContext| {
                cx.update_window(window, |_, window, cx| {
                    window.refresh();
                    let started = std::time::Instant::now();
                    window.draw(cx);
                    started.elapsed()
                })
                .unwrap()
            };
            for _ in 0..5 {
                frame(cx);
            }
            let mut samples: Vec<_> = (0..40).map(|_| frame(cx)).collect();
            samples.sort();
            let median = samples[samples.len() / 2];
            let stateful = items * (depth + 2);
            eprintln!(
                "{items} items x {depth} deep ({stateful} stateful elements): median frame {:.2} ms, {:.0} ns per stateful element",
                median.as_secs_f64() * 1e3,
                median.as_nanos() as f64 / stateful as f64,
            );
        }
    }

    /// `cargo test -p gpui --release --lib global_element_id_tests::hash_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "prints timings; run by hand"]
    fn hash_cost() {
        let ids = path(11, 7);
        let id = GlobalElementId::new(&ids);
        let n = 1_000_000u64;
        let mut acc = 0u64;
        let started = std::time::Instant::now();
        for _ in 0..n {
            acc ^= fx_hash(&std::hint::black_box(ids.as_slice()));
        }
        let walk = started.elapsed();
        let started = std::time::Instant::now();
        for _ in 0..n {
            acc ^= fx_hash(std::hint::black_box(&id));
        }
        let cached = started.elapsed();
        let started = std::time::Instant::now();
        for _ in 0..n {
            acc ^= GlobalElementId::new(std::hint::black_box(&ids)).hash.0;
        }
        let build = started.elapsed();
        eprintln!(
            "12-deep path: hash by walking ids {:.1} ns, cached {:.1} ns, build (clone + hash once) {:.1} ns [{acc}]",
            walk.as_nanos() as f64 / n as f64,
            cached.as_nanos() as f64 / n as f64,
            build.as_nanos() as f64 / n as f64,
        );
    }
}

#[cfg(test)]
mod a11y_rect_tests {
    use super::*;
    use crate::{
        Context, InteractiveElement as _, Render, StatefulInteractiveElement as _, Styled as _,
        TestAppContext, div, point, px, size,
    };

    #[test]
    fn edge_a_hair_under_a_device_pixel_rounds_to_it() {
        let scale = 2.625_f32;
        // The nearest f32 to 1038 / 2.625 multiplies back to exactly 1038; one step down does not.
        let x = f32::from_bits((1038.0_f32 / scale).to_bits() - 1);
        assert!(
            x * scale < 1038.0,
            "the test value must multiply to below 1038 in f32"
        );

        let rect = a11y_device_rect(
            Bounds {
                origin: point(px(x), px(0.)),
                size: size(px(10.), px(10.)),
            },
            scale,
        );
        assert_eq!(rect.x0, 1038.0);
    }

    #[test]
    fn ordinary_bounds_scale_to_device_pixels() {
        let rect = a11y_device_rect(
            Bounds {
                origin: point(px(10.), px(20.)),
                size: size(px(100.), px(50.)),
            },
            2.,
        );
        assert_eq!((rect.x0, rect.y0, rect.x1, rect.y1), (20., 40., 220., 140.));
    }

    /// A button placed and sized at `logical`. When `logical` times the scale lands a hair
    /// under a device pixel in f32, the left, right and bottom edges do too.
    struct HairUnderEdges {
        logical: f32,
    }

    impl Render for HairUnderEdges {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                div()
                    .id("edge")
                    .role(accesskit::Role::Button)
                    .ml(px(self.logical))
                    .w(px(self.logical))
                    .h(px(self.logical)),
            )
        }
    }

    #[crate::test]
    fn a11y_node_edges_round_to_device_pixels(cx: &mut TestAppContext) {
        // 786 / 2.625 is one of the device pixels whose nearest f32 multiplies back below it.
        let logical = 786.0_f32 / 2.625;
        let (_, mut cx) = cx.add_window_view(|_, _| HairUnderEdges { logical });
        cx.simulate_scale_factor_change(2.625);
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx);

            let update = window.last_a11y_tree_update().unwrap();
            let (_, node) = update
                .nodes
                .iter()
                .find(|(_, node)| node.role() == accesskit::Role::Button)
                .unwrap();
            let rect = node.bounds().unwrap();
            // Left edge 786, right edge 2 * 786, top 0, bottom 786, in device pixels.
            assert_eq!(
                (rect.x0, rect.y0, rect.x1, rect.y1),
                (786., 0., 1572., 786.)
            );
        });
    }
}

#[cfg(test)]
mod a11y_info_tests {
    use crate::{
        Context, ImageSource, InteractiveElement as _, IntoElement, ParentElement as _, Render,
        RenderImage, StatefulInteractiveElement, Styled as _, TestAppContext, Window, div, img,
        svg, uniform_list,
    };
    use std::sync::Arc;

    fn labeled<E: StatefulInteractiveElement>(element: E, label: &'static str) -> E {
        element
            .role(accesskit::Role::Group)
            .aria_label(label)
            .a11y_synthetic_children(move |builder| {
                let mut child = accesskit::Node::new(accesskit::Role::Label);
                child.set_label(format!("{label} child"));
                builder.push_child(builder.synthetic_node_id("child"), child);
            })
    }

    struct LabeledElements;

    impl Render for LabeledElements {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let image = ImageSource::Render(Arc::new(RenderImage::for_test(1, 1, 1)));
            let list = uniform_list("list", 1, |range, _, _| {
                range.map(|_| div().h_4()).collect::<Vec<_>>()
            });
            div()
                .size_full()
                .child(labeled(img(image).id("img").size_4(), "img"))
                .child(labeled(svg().id("svg").size_4(), "svg"))
                .child(labeled(list.id("list").h_4(), "uniform_list"))
        }
    }

    #[crate::test]
    fn img_svg_and_uniform_list_report_accessibility_info(cx: &mut TestAppContext) {
        let (_, mut cx) = cx.add_window_view(|_, _| LabeledElements);
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);

            let update = window.last_a11y_tree_update().unwrap();
            let mut labels: Vec<_> = update
                .nodes
                .iter()
                .filter_map(|(_, node)| node.label())
                .collect();
            labels.sort_unstable();
            assert_eq!(
                labels,
                [
                    "img",
                    "img child",
                    "svg",
                    "svg child",
                    "uniform_list",
                    "uniform_list child"
                ]
            );
        });
    }
}

#[cfg(test)]
mod any_element_storage_tests {
    use super::*;
    use crate::{Context, Render, TestAppContext, div};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    struct DropTrackingElement<const N: usize = 0> {
        _payload: [u8; N],
        painted: Option<Rc<Cell<bool>>>,
        dropped: Rc<Cell<bool>>,
    }

    impl<const N: usize> DropTrackingElement<N> {
        fn new(dropped: Rc<Cell<bool>>) -> Self {
            Self {
                _payload: [0; N],
                painted: None,
                dropped,
            }
        }
    }

    impl DropTrackingElement {
        fn with_paint_flag(painted: Rc<Cell<bool>>, dropped: Rc<Cell<bool>>) -> Self {
            Self {
                _payload: [],
                painted: Some(painted),
                dropped,
            }
        }
    }

    impl<const N: usize> Drop for DropTrackingElement<N> {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    impl<const N: usize> Element for DropTrackingElement<N> {
        type RequestLayoutState = ();
        type PrepaintState = ();

        fn id(&self) -> Option<ElementId> {
            None
        }

        fn source_location(&self) -> Option<&'static panic::Location<'static>> {
            None
        }

        fn request_layout(
            &mut self,
            _id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            window: &mut Window,
            cx: &mut App,
        ) -> (LayoutId, Self::RequestLayoutState) {
            (window.request_layout(Style::default(), None, cx), ())
        }

        fn prepaint(
            &mut self,
            _id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            _bounds: Bounds<Pixels>,
            _request_layout: &mut Self::RequestLayoutState,
            _window: &mut Window,
            _cx: &mut App,
        ) -> Self::PrepaintState {
        }

        fn paint(
            &mut self,
            _id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            _bounds: Bounds<Pixels>,
            _request_layout: &mut Self::RequestLayoutState,
            _prepaint: &mut Self::PrepaintState,
            _window: &mut Window,
            _cx: &mut App,
        ) {
            if let Some(painted) = &self.painted {
                painted.set(true);
            }
        }
    }

    fn arena_state(arena: &RefCell<crate::arena::Arena>) -> usize {
        arena.borrow().capacity()
    }

    fn thread_local_arena_state() -> usize {
        crate::window::ELEMENT_ARENA.with(arena_state)
    }

    #[test]
    fn any_element_preserves_arena_box_size() {
        assert_eq!(
            size_of::<AnyElement>(),
            size_of::<ArenaBox<dyn ElementObject>>()
        );
    }

    #[test]
    fn any_element_outside_draw_drops_without_retaining_thread_local_arena() {
        assert!(!crate::window::draw_in_progress());
        let arena_before = thread_local_arena_state();

        let direct_dropped = Rc::new(Cell::new(false));
        {
            let mut element =
                DropTrackingElement::<0>::new(direct_dropped.clone()).into_any_element();
            assert!(element.downcast_mut::<DropTrackingElement>().is_some());
            assert!(!direct_dropped.get());
        }
        assert!(
            direct_dropped.get(),
            "off-draw AnyElement must drop its wrapped element immediately"
        );

        let child_dropped = Rc::new(Cell::new(false));
        {
            let _parent = div().child(DropTrackingElement::<0>::new(child_dropped.clone()));
            assert!(!child_dropped.get());
        }
        assert!(
            child_dropped.get(),
            "off-draw child AnyElement must drop when its parent drops"
        );

        assert_eq!(thread_local_arena_state(), arena_before);
    }

    #[test]
    fn oversized_any_element_during_draw_spills_to_heap_while_normal_uses_arena() {
        const CHUNK_SIZE: usize = 1024;
        assert!(size_of::<Drawable<DropTrackingElement>>() < CHUNK_SIZE);
        assert!(size_of::<Drawable<DropTrackingElement<2048>>>() > CHUNK_SIZE);

        let arena = RefCell::new(crate::arena::Arena::new(CHUNK_SIZE));
        let before = arena_state(&arena);
        let scope = crate::window::ElementArenaScope::enter(&arena);

        let oversized_dropped = Rc::new(Cell::new(false));
        {
            let mut oversized =
                DropTrackingElement::<2048>::new(oversized_dropped.clone()).into_any_element();
            assert!(
                oversized
                    .downcast_mut::<DropTrackingElement<2048>>()
                    .is_some()
            );
            assert_eq!(
                arena_state(&arena),
                before,
                "oversized AnyElement must spill to heap instead of allocating an oversized arena chunk"
            );
        }
        assert!(
            oversized_dropped.get(),
            "heap-spilled oversized AnyElement must drop immediately"
        );

        let small_dropped = Rc::new(Cell::new(false));
        {
            let mut small = DropTrackingElement::<0>::new(small_dropped.clone()).into_any_element();
            assert!(small.downcast_mut::<DropTrackingElement>().is_some());
            assert_eq!(arena_state(&arena), CHUNK_SIZE);
        }
        assert!(
            !small_dropped.get(),
            "arena-backed AnyElement stays alive until the frame arena clears"
        );

        drop(scope);
        assert!(small_dropped.get());
    }

    struct PrebuiltElementView {
        element: Option<AnyElement>,
    }

    impl Render for PrebuiltElementView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.element.take().unwrap_or_else(|| Empty.into_any())
        }
    }

    #[crate::test]
    fn off_draw_any_element_renders_and_drops_cleanly(cx: &mut TestAppContext) {
        assert!(!crate::window::draw_in_progress());
        let arena_before = thread_local_arena_state();

        let painted = Rc::new(Cell::new(false));
        let dropped = Rc::new(Cell::new(false));
        let prebuilt = DropTrackingElement::with_paint_flag(painted.clone(), dropped.clone())
            .into_any_element();

        assert_eq!(thread_local_arena_state(), arena_before);

        let (_, cx) = &mut cx.add_window_view(|_, _| PrebuiltElementView {
            element: Some(prebuilt),
        });
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });

        assert!(painted.get());
        assert!(dropped.get());
        assert_eq!(thread_local_arena_state(), arena_before);
    }

    #[crate::test]
    fn empty_clip_skips_only_pure_visual_subtrees_and_preserves_all_guards(
        cx: &mut TestAppContext,
    ) {
        use crate::{
            AppContext as _, InteractiveElement as _, KeyDownEvent, Styled as _, canvas, px, red,
            size,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Guard 1 & 2: Pure-visual subtrees (plain Div, SharedString, &str, StyledText, Empty)
        // under an empty clip produce an identical empty scene, while the same subtree inside a
        // visible clip still paints.
        let paint_clipped = |cx: &mut TestAppContext, y_offset: f32| {
            let mut window = cx.add_empty_window();
            window.draw(
                crate::point(px(0.), px(0.)),
                size(px(100.), px(100.)),
                |_, _| {
                    div().size(px(100.)).overflow_hidden().child(
                        div()
                            .mt(px(y_offset))
                            .size(px(80.))
                            .overflow_hidden()
                            .child(
                                div()
                                    .size(px(60.))
                                    .bg(red())
                                    .underline()
                                    .child("static str")
                                    .child(SharedString::from("shared"))
                                    .child(StyledText::new("styled"))
                                    .child(Empty),
                            ),
                    )
                },
            );
            window.update(|window, _| {
                let scene = &window.rendered_frame.scene;
                (scene.quads.len(), scene.underlines.len())
            })
        };
        let (offscreen_quads, offscreen_underlines) = paint_clipped(cx, 200.);
        assert_eq!(offscreen_quads, 0);
        assert_eq!(offscreen_underlines, 0);
        let (visible_quads, visible_underlines) = paint_clipped(cx, 0.);
        assert!(visible_quads > 0, "visible pure-visual subtree must paint");
        assert!(
            visible_underlines > 0,
            "visible pure-visual text must paint"
        );

        // Guard 3: A Canvas paint callback inside an off-screen plain Div must still run,
        // also if that Div clips its children.
        for (name, wrapper) in [
            ("plain", div()),
            ("clipping", div().size(px(20.)).overflow_hidden()),
        ] {
            let canvas_paints = Rc::new(Cell::new(0usize));
            let canvas_paints_view = canvas_paints.clone();
            let mut window = cx.add_empty_window();
            window.draw(
                crate::point(px(0.), px(0.)),
                size(px(100.), px(100.)),
                move |_, _| {
                    div().size(px(100.)).overflow_hidden().child(
                        div()
                            .mt(px(200.))
                            .size(px(50.))
                            .overflow_hidden()
                            .child(wrapper.child(canvas(
                                |_, _, _| (),
                                move |_, _, _, _| {
                                    canvas_paints_view.set(canvas_paints_view.get() + 1);
                                },
                            ))),
                    )
                },
            );
            assert_eq!(
                canvas_paints.get(),
                1,
                "canvas callback inside a {name} div in an empty clip must still run"
            );
        }

        // Guard 4: A focusable Div with on_key_down inside an empty clip must not be skipped
        // so its keyboard listener still receives dispatched key events.
        let key_hits = Rc::new(Cell::new(0usize));
        {
            struct OffscreenKeyView {
                focus: FocusHandle,
                key_hits: Rc<Cell<usize>>,
            }
            impl Render for OffscreenKeyView {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    let hits = self.key_hits.clone();
                    div().size(px(100.)).overflow_hidden().child(
                        div()
                            .mt(px(200.))
                            .size(px(50.))
                            .overflow_hidden()
                            .child(div().child(div().track_focus(&self.focus).on_key_down(
                                move |_: &KeyDownEvent, _, _| {
                                    hits.set(hits.get() + 1);
                                },
                            ))),
                    )
                }
            }
            let hits_for_view = key_hits.clone();
            let (view, mut window_cx) = cx.add_window_view(|_, cx| OffscreenKeyView {
                focus: cx.focus_handle(),
                key_hits: hits_for_view,
            });
            window_cx.update(|window, cx| {
                let focus = view.read(cx).focus.clone();
                window.focus(&focus, cx);
                window.refresh();
                window.draw(cx).clear(cx);
            });
            window_cx.simulate_keystrokes("a");
        }
        assert_eq!(
            key_hits.get(),
            1,
            "focusable key listener inside empty clip must remain active"
        );

        // Guard 5: A Stateful<Div> (.id(...)) wrapping a callback inside an empty clip must not
        // be marked pure visual.
        let stateful_paints = Rc::new(Cell::new(0usize));
        {
            let paints = stateful_paints.clone();
            let mut window = cx.add_empty_window();
            window.draw(
                crate::point(px(0.), px(0.)),
                size(px(100.), px(100.)),
                move |_, _| {
                    div().size(px(100.)).overflow_hidden().child(
                        div().mt(px(200.)).size(px(50.)).overflow_hidden().child(
                            div().id("stateful-offscreen").child(canvas(
                                |_, _, _| (),
                                move |_, _, _, _| {
                                    paints.set(paints.get() + 1);
                                },
                            )),
                        ),
                    )
                },
            );
        }
        assert_eq!(stateful_paints.get(), 1);

        // Guard 6: A cached view that was recorded under an empty clip shows its quads once it
        // is scrolled into view.
        {
            struct CachedTile;
            impl Render for CachedTile {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    div().size(px(40.)).bg(red())
                }
            }
            struct ScrollHost {
                tile: crate::Entity<CachedTile>,
                offset: f32,
            }
            impl Render for ScrollHost {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    div().size(px(100.)).overflow_hidden().child(
                        div()
                            .mt(px(self.offset))
                            .size(px(40.))
                            .overflow_hidden()
                            .child(
                                self.tile
                                    .clone()
                                    .cached(crate::StyleRefinement::default().size(px(40.))),
                            ),
                    )
                }
            }
            let (host, mut window_cx) = cx.add_window_view(|_, cx| ScrollHost {
                tile: cx.new(|_| CachedTile),
                offset: 200.,
            });
            // Frame 1: tile is clipped off-screen while its cached record is recorded.
            window_cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                assert_eq!(window.rendered_frame.scene.quads.len(), 0);
            });
            // Frame 2: the host moves the tile on-screen without notifying it.
            window_cx.update(|window, cx| {
                host.update(cx, |host, cx| {
                    host.offset = 0.;
                    cx.notify();
                });
                window.draw(cx).clear(cx);
                assert_eq!(
                    window.rendered_frame.scene.quads.len(),
                    1,
                    "cached view recorded while clipped off-screen must still paint when scrolled in"
                );
            });
        }

        // Guard 7: Under an empty clip, `composite_recording() == false` takes the fast skip
        // (0 culled quads recorded), whereas `composite_recording() == true` must NOT skip.
        for record_composite in [false, true] {
            let mut window = cx.add_empty_window();
            let pure_flag = Rc::new(Cell::new(false));
            let pure_flag_for_canvas = pure_flag.clone();
            window.draw(
                crate::point(px(0.), px(0.)),
                size(px(100.), px(100.)),
                move |_, _| {
                    let pure_flag_for_canvas = pure_flag_for_canvas.clone();
                    canvas(
                        move |bounds, window, cx| {
                            let mut inner = div().size(px(40.)).bg(red()).into_any_element();
                            inner.prepaint_as_root(
                                bounds.origin,
                                size(
                                    AvailableSpace::Definite(px(40.)),
                                    AvailableSpace::Definite(px(40.)),
                                ),
                                window,
                                cx,
                            );
                            pure_flag_for_canvas.set(inner.is_pure_visual());
                            inner
                        },
                        move |_, mut inner, window, cx| {
                            window
                                .rendered_frame
                                .scene
                                .set_composite_recording(record_composite);
                            window.with_content_mask(
                                Some(crate::ContentMask {
                                    bounds: Bounds::default(),
                                }),
                                |window| {
                                    inner.paint(window, cx);
                                },
                            );
                        },
                    )
                    .size_full()
                },
            );
            assert!(pure_flag.get());
            let culled = window.update(|window, _| window.rendered_frame.scene.culled_primitives());
            assert_eq!(
                culled,
                usize::from(record_composite),
                "composite_recording={record_composite}: unexpected culled_primitives"
            );
        }

        // Guard 8: Drop timing of RequestLayoutState / PrepaintState inside AnyElement::paint
        // runs immediately during paint, before the next sibling paints.
        {
            struct DropCounter(Rc<AtomicUsize>);
            impl Drop for DropCounter {
                fn drop(&mut self) {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
            struct DropStateElement {
                drops: Rc<AtomicUsize>,
            }
            impl Element for DropStateElement {
                type RequestLayoutState = DropCounter;
                type PrepaintState = DropCounter;

                fn id(&self) -> Option<ElementId> {
                    None
                }
                fn source_location(&self) -> Option<&'static panic::Location<'static>> {
                    None
                }
                fn request_layout(
                    &mut self,
                    _: Option<&GlobalElementId>,
                    _: Option<&InspectorElementId>,
                    window: &mut Window,
                    cx: &mut App,
                ) -> (LayoutId, Self::RequestLayoutState) {
                    (
                        window.request_layout(Style::default(), None, cx),
                        DropCounter(self.drops.clone()),
                    )
                }
                fn prepaint(
                    &mut self,
                    _: Option<&GlobalElementId>,
                    _: Option<&InspectorElementId>,
                    _: Bounds<Pixels>,
                    _: &mut Self::RequestLayoutState,
                    _: &mut Window,
                    _: &mut App,
                ) -> Self::PrepaintState {
                    DropCounter(self.drops.clone())
                }
                fn paint(
                    &mut self,
                    _: Option<&GlobalElementId>,
                    _: Option<&InspectorElementId>,
                    _: Bounds<Pixels>,
                    _: &mut Self::RequestLayoutState,
                    _: &mut Self::PrepaintState,
                    _: &mut Window,
                    _: &mut App,
                ) {
                }
            }

            let drops = Rc::new(AtomicUsize::new(0));
            let seen_before_second_sibling = Rc::new(Cell::new(usize::MAX));
            let drops_for_first = drops.clone();
            let drops_for_second = drops;
            let seen_for_second = seen_before_second_sibling.clone();
            let mut window = cx.add_empty_window();
            window.draw(
                crate::point(px(0.), px(0.)),
                size(px(100.), px(100.)),
                move |_, _| {
                    div()
                        .child(DropStateElement {
                            drops: drops_for_first,
                        })
                        .child(canvas(
                            |_, _, _| (),
                            move |_, _, _, _| {
                                seen_for_second.set(drops_for_second.load(Ordering::Relaxed));
                            },
                        ))
                },
            );
            assert_eq!(
                seen_before_second_sibling.get(),
                2,
                "RequestLayoutState and PrepaintState must drop during AnyElement::paint"
            );
        }
    }
}

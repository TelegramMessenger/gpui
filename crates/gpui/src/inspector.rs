/// A unique identifier for an element that can be inspected.
#[derive(Debug, Eq, PartialEq, Hash, Clone)]
pub struct InspectorElementId {
    /// Stable part of the ID.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub path: std::rc::Rc<InspectorElementPath>,
    /// Disambiguates elements that have the same path.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub instance_id: usize,
}

impl Into<InspectorElementId> for &InspectorElementId {
    fn into(self) -> InspectorElementId {
        self.clone()
    }
}

#[cfg(any(feature = "inspector", debug_assertions))]
pub use conditional::*;

#[cfg(any(feature = "inspector", debug_assertions))]
mod conditional {
    use super::*;
    use crate::{AnyElement, App, Context, Empty, IntoElement, Render, Window};
    use gpui_util::collections::{FxHashMap, TypeIdHashMap};
    use std::{
        any::{Any, TypeId},
        collections::hash_map::Entry,
        rc::Rc,
    };

    /// `GlobalElementId` qualified by source location of element construction.
    #[derive(Debug, Eq, PartialEq, Hash)]
    pub struct InspectorElementPath {
        /// The path to the nearest ancestor element that has an `ElementId`.
        #[cfg(any(feature = "inspector", debug_assertions))]
        pub global_id: crate::GlobalElementId,
        /// Source location where this element was constructed.
        #[cfg(any(feature = "inspector", debug_assertions))]
        pub source_location: &'static std::panic::Location<'static>,
    }

    impl Clone for InspectorElementPath {
        fn clone(&self) -> Self {
            Self {
                global_id: self.global_id.clone(),
                source_location: self.source_location,
            }
        }
    }

    impl Into<InspectorElementPath> for &InspectorElementPath {
        fn into(self) -> InspectorElementPath {
            self.clone()
        }
    }

    /// Function set on `App` to render the inspector UI.
    pub type InspectorRenderer =
        Box<dyn Fn(&mut Inspector, &mut Window, &mut Context<Inspector>) -> AnyElement>;

    pub(crate) type SharedInspectorRenderer =
        Rc<dyn Fn(&mut Inspector, &mut Window, &mut Context<Inspector>) -> AnyElement>;

    /// Manages inspector state - which element is currently selected and whether the inspector is
    /// in picking mode.
    pub struct Inspector {
        active_element: Option<InspectedElement>,
        pub(crate) pick_depth: Option<f32>,
        renderers: TypeIdHashMap<(u64, InspectorElementRenderer)>,
    }

    struct InspectedElement {
        id: InspectorElementId,
        states: TypeIdHashMap<Box<dyn Any>>,
    }

    impl InspectedElement {
        fn new(id: InspectorElementId) -> Self {
            InspectedElement {
                id,
                states: Default::default(),
            }
        }
    }

    impl Inspector {
        pub(crate) fn new() -> Self {
            Self {
                active_element: None,
                pick_depth: Some(0.0),
                renderers: TypeIdHashMap::default(),
            }
        }

        pub(crate) fn select(&mut self, id: InspectorElementId, window: &mut Window) {
            self.set_active_element_id(id, window);
            self.pick_depth = None;
            // The hovered element is usually active already, but the highlight
            // painted while picking still has to be removed.
            window.refresh();
        }

        /// Returns whether another element became active, which resets the pick depth.
        pub(crate) fn hover(&mut self, id: InspectorElementId, window: &mut Window) -> bool {
            let changed = self.is_picking() && self.set_active_element_id(id, window);
            if changed {
                self.pick_depth = Some(0.0);
            }
            changed
        }

        pub(crate) fn set_active_element_id(
            &mut self,
            id: InspectorElementId,
            window: &mut Window,
        ) -> bool {
            let changed = Some(&id) != self.active_element_id();
            if changed {
                self.active_element = Some(InspectedElement::new(id));
                window.refresh();
            }
            changed
        }

        /// ID of the currently hovered or selected element.
        pub fn active_element_id(&self) -> Option<&InspectorElementId> {
            self.active_element.as_ref().map(|e| &e.id)
        }

        pub(crate) fn with_active_element_state<T: 'static, R>(
            &mut self,
            window: &mut Window,
            f: impl FnOnce(&mut Option<T>, &mut Window) -> R,
        ) -> R {
            let Some(active_element) = &mut self.active_element else {
                return f(&mut None, window);
            };

            let type_id = TypeId::of::<T>();
            let mut inspector_state = active_element
                .states
                .remove(&type_id)
                .map(|state| *state.downcast().unwrap());

            let result = f(&mut inspector_state, window);

            if let Some(inspector_state) = inspector_state {
                active_element
                    .states
                    .insert(type_id, Box::new(inspector_state));
            }

            result
        }

        /// Starts element picking mode, allowing the user to select elements by clicking.
        pub fn start_picking(&mut self) {
            self.pick_depth = Some(0.0);
        }

        /// Returns whether the inspector is currently in picking mode.
        pub fn is_picking(&self) -> bool {
            self.pick_depth.is_some()
        }

        /// Renders elements for all registered inspector states of the active inspector element.
        pub fn render_inspector_states(
            &mut self,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> Vec<AnyElement> {
            let mut elements = Vec::new();
            if let Some(active_element) = self.active_element.take() {
                for (type_id, state) in &active_element.states {
                    let Some((generation, factory)) = cx
                        .inspector_element_registry
                        .factories_by_type_id
                        .get(type_id)
                    else {
                        continue;
                    };
                    let generation = *generation;
                    let (_, renderer) = match self.renderers.entry(*type_id) {
                        Entry::Occupied(mut entry) => {
                            if entry.get().0 != generation {
                                let factory = factory.clone();
                                let renderer = factory(window, cx);
                                *entry.get_mut() = (generation, renderer);
                            }
                            entry.into_mut()
                        }
                        Entry::Vacant(entry) => {
                            let factory = factory.clone();
                            let renderer = factory(window, cx);
                            entry.insert((generation, renderer))
                        }
                    };
                    elements.push(renderer(
                        active_element.id.clone(),
                        state.as_ref(),
                        window,
                        cx,
                    ));
                }

                self.active_element = Some(active_element);
            }

            elements
        }
    }

    impl Render for Inspector {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if let Some(inspector_renderer) = cx.inspector_renderer.clone() {
                inspector_renderer(self, window, cx)
            } else {
                Empty.into_any_element()
            }
        }
    }

    type InspectorElementFactory = Rc<dyn Fn(&mut Window, &mut App) -> InspectorElementRenderer>;

    #[derive(Default)]
    pub(crate) struct InspectorElementRegistry {
        next_generation: u64,
        factories_by_type_id: FxHashMap<TypeId, (u64, InspectorElementFactory)>,
    }

    impl InspectorElementRegistry {
        pub(crate) fn register<T: 'static, R: IntoElement, F>(
            &mut self,
            factory: impl 'static + Fn(&mut Window, &mut App) -> F,
        ) where
            F: 'static + FnMut(InspectorElementId, &T, &mut Window, &mut App) -> R,
        {
            self.next_generation = self.next_generation.wrapping_add(1);
            let generation = self.next_generation;
            self.factories_by_type_id.insert(
                TypeId::of::<T>(),
                (
                    generation,
                    Rc::new(move |window, cx| {
                        let mut renderer = factory(window, cx);
                        Box::new(move |id, value, window, cx| {
                            let value = value
                                .downcast_ref()
                                .expect("registered inspector state type");
                            renderer(id, value, window, cx).into_any_element()
                        })
                    }),
                ),
            );
        }
    }

    type InspectorElementRenderer =
        Box<dyn FnMut(InspectorElementId, &dyn Any, &mut Window, &mut App) -> AnyElement>;

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::{AppContext as _, Entity, GlobalElementId, TestAppContext};
        use std::cell::{Cell, RefCell};

        struct TestInspectorState(u32);

        fn new_inspector_with_state(
            window: &mut Window,
            cx: &mut App,
            value: u32,
        ) -> Entity<Inspector> {
            let inspector = cx.new(|_| Inspector::new());
            let id = InspectorElementId {
                path: Rc::new(InspectorElementPath {
                    global_id: GlobalElementId::default(),
                    source_location: std::panic::Location::caller(),
                }),
                instance_id: 0,
            };
            inspector.update(cx, |inspector, _| {
                inspector.select(id, window);
                inspector.with_active_element_state::<TestInspectorState, _>(window, |state, _| {
                    *state = Some(TestInspectorState(value));
                });
            });
            inspector
        }

        #[gpui::test]
        fn reregistering_inspector_element_replaces_cached_renderer(cx: &mut TestAppContext) {
            let cx = cx.add_empty_window();
            let calls = Rc::new(RefCell::new(Vec::<(&'static str, u32)>::new()));
            let factory_a_calls = Rc::new(Cell::new(0usize));
            let factory_b_calls = Rc::new(Cell::new(0usize));

            let inspector = cx.update(|window, cx| {
                let calls_a = calls.clone();
                let factory_a_calls = factory_a_calls.clone();
                cx.register_inspector_element(move |_, _| {
                    factory_a_calls.set(factory_a_calls.get() + 1);
                    let calls = calls_a.clone();
                    move |_, state: &TestInspectorState, _: &mut Window, _: &mut App| {
                        calls.borrow_mut().push(("A", state.0));
                        Empty
                    }
                });

                let inspector = new_inspector_with_state(window, cx, 1);
                inspector.update(cx, |inspector, cx| {
                    assert_eq!(inspector.render_inspector_states(window, cx).len(), 1);
                    assert_eq!(inspector.render_inspector_states(window, cx).len(), 1);
                });
                inspector
            });

            assert_eq!(factory_a_calls.get(), 1);
            assert_eq!(calls.borrow().as_slice(), &[("A", 1), ("A", 1)]);

            cx.update(|window, cx| {
                let calls_b = calls.clone();
                let factory_b_calls = factory_b_calls.clone();
                cx.register_inspector_element(move |_, _| {
                    factory_b_calls.set(factory_b_calls.get() + 1);
                    let calls = calls_b.clone();
                    move |_, state: &TestInspectorState, _: &mut Window, _: &mut App| {
                        calls.borrow_mut().push(("B", state.0));
                        Empty
                    }
                });

                inspector.update(cx, |inspector, cx| {
                    assert_eq!(inspector.render_inspector_states(window, cx).len(), 1);
                    assert_eq!(inspector.render_inspector_states(window, cx).len(), 1);
                });
            });

            assert_eq!(factory_a_calls.get(), 1);
            assert_eq!(factory_b_calls.get(), 1);
            assert_eq!(
                calls.borrow().as_slice(),
                &[("A", 1), ("A", 1), ("B", 1), ("B", 1)]
            );
        }

        #[gpui::test]
        fn reentrant_register_inspector_element_inside_factory_is_preserved(
            cx: &mut TestAppContext,
        ) {
            let cx = cx.add_empty_window();
            let calls = Rc::new(RefCell::new(Vec::<(&'static str, u32)>::new()));
            let factory_b_calls = Rc::new(Cell::new(0usize));

            cx.update(|window, cx| {
                let calls_a = calls.clone();
                let calls_b = calls.clone();
                let factory_b_calls_outer = factory_b_calls.clone();
                cx.register_inspector_element(move |_, cx| {
                    let calls_b = calls_b.clone();
                    let factory_b_calls = factory_b_calls_outer.clone();
                    cx.register_inspector_element(move |_, _| {
                        factory_b_calls.set(factory_b_calls.get() + 1);
                        let calls_b = calls_b.clone();
                        move |_, state: &TestInspectorState, _: &mut Window, _: &mut App| {
                            calls_b.borrow_mut().push(("B", state.0));
                            Empty
                        }
                    });
                    let calls_a = calls_a.clone();
                    move |_, state: &TestInspectorState, _: &mut Window, _: &mut App| {
                        calls_a.borrow_mut().push(("A", state.0));
                        Empty
                    }
                });

                let inspector = new_inspector_with_state(window, cx, 7);
                inspector.update(cx, |inspector, cx| {
                    assert_eq!(inspector.render_inspector_states(window, cx).len(), 1);
                });
                assert_eq!(calls.borrow().as_slice(), &[("A", 7)]);

                inspector.update(cx, |inspector, cx| {
                    assert_eq!(inspector.render_inspector_states(window, cx).len(), 1);
                    assert_eq!(inspector.render_inspector_states(window, cx).len(), 1);
                });
                assert_eq!(factory_b_calls.get(), 1);
                assert_eq!(calls.borrow().as_slice(), &[("A", 7), ("B", 7), ("B", 7)]);

                let other_inspector = new_inspector_with_state(window, cx, 9);
                other_inspector.update(cx, |inspector, cx| {
                    assert_eq!(inspector.render_inspector_states(window, cx).len(), 1);
                });
                assert_eq!(factory_b_calls.get(), 2);
                assert_eq!(
                    calls.borrow().as_slice(),
                    &[("A", 7), ("B", 7), ("B", 7), ("B", 9)]
                );
            });
        }

        #[gpui::test]
        fn reentrant_set_inspector_renderer_is_preserved(cx: &mut TestAppContext) {
            let cx = cx.add_empty_window();
            let calls = Rc::new(RefCell::new(Vec::<&'static str>::new()));

            cx.update(|window, cx| {
                let calls_a = calls.clone();
                let calls_b = calls.clone();
                cx.set_inspector_renderer(Box::new(move |_, _, cx| {
                    calls_a.borrow_mut().push("A");
                    let calls_b = calls_b.clone();
                    cx.set_inspector_renderer(Box::new(move |_, _, _| {
                        calls_b.borrow_mut().push("B");
                        Empty.into_any_element()
                    }));
                    Empty.into_any_element()
                }));
                window.toggle_inspector(cx);
                window.draw(cx).clear(cx);
            });

            assert_eq!(calls.borrow().as_slice(), &["A"]);

            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });

            assert_eq!(calls.borrow().as_slice(), &["A", "B"]);
        }
    }
}

/// Provides definitions used by `#[derive_inspector_reflection]`.
#[cfg(any(feature = "inspector", debug_assertions))]
pub mod inspector_reflection {
    use std::any::Any;

    /// Reification of a function that has the signature `fn some_fn(T) -> T`. Provides the name,
    /// documentation, and ability to invoke the function.
    #[derive(Clone, Copy)]
    pub struct FunctionReflection<T> {
        /// The name of the function
        pub name: &'static str,
        /// The method
        pub function: fn(Box<dyn Any>) -> Box<dyn Any>,
        /// Documentation for the function
        pub documentation: Option<&'static str>,
        /// `PhantomData` for the type of the argument and result
        pub _type: std::marker::PhantomData<T>,
    }

    impl<T: 'static> FunctionReflection<T> {
        /// Invoke this method on a value and return the result.
        pub fn invoke(&self, value: T) -> T {
            let boxed = Box::new(value) as Box<dyn Any>;
            let result = (self.function)(boxed);
            *result
                .downcast::<T>()
                .expect("Type mismatch in reflection invoke")
        }
    }
}

const DEFAULT_FONT_SIZE: f32 = 16.0;

pub(crate) fn factor_for_font_size(computed_font_size: &str) -> Option<f32> {
    computed_font_size
        .strip_suffix("px")?
        .parse::<f32>()
        .ok()
        .filter(|size| size.is_finite() && *size > 0.0)
        .map(|size| size / DEFAULT_FONT_SIZE)
}

#[cfg(target_family = "wasm")]
pub(crate) use browser::WebTextScale;

#[cfg(target_family = "wasm")]
mod browser {
    use super::factor_for_font_size;
    use crate::reentrant_slot::ReentrantSlot;
    use gpui::ForegroundExecutor;
    use std::{
        cell::{Cell, RefCell},
        rc::{Rc, Weak},
    };
    use wasm_bindgen::prelude::*;

    type ChangeCallback = Box<dyn FnMut()>;

    pub(crate) struct WebTextScale {
        state: Rc<State>,
        probe: Option<web_sys::Element>,
        observer: Option<web_sys::ResizeObserver>,
        _observer_closure: Closure<dyn FnMut(js_sys::Array)>,
    }

    struct State {
        browser_window: web_sys::Window,
        factor: Cell<f32>,
        callback: RefCell<ReentrantSlot<ChangeCallback>>,
    }

    impl WebTextScale {
        pub(crate) fn new(
            browser_window: web_sys::Window,
            foreground_executor: ForegroundExecutor,
        ) -> Self {
            let probe = append_probe(&browser_window)
                .inspect_err(|error| log::warn!("failed to measure the text size: {error:?}"))
                .ok();
            let state = Rc::new(State {
                browser_window,
                factor: Cell::new(1.0),
                callback: RefCell::default(),
            });
            if let Some(probe) = &probe {
                state.measure(probe);
            }
            let observer_closure = Closure::new({
                let state = Rc::downgrade(&state);
                let probe = probe.clone();
                move |_: js_sys::Array| {
                    if let Some(state) = state.upgrade()
                        && let Some(probe) = &probe
                        && state.measure(probe)
                    {
                        notify(&foreground_executor, Rc::downgrade(&state));
                    }
                }
            });
            let observer =
                web_sys::ResizeObserver::new(observer_closure.as_ref().unchecked_ref()).ok();
            if let Some(observer) = &observer
                && let Some(probe) = &probe
            {
                observer.observe(probe);
            }
            Self {
                state,
                probe,
                observer,
                _observer_closure: observer_closure,
            }
        }

        pub(crate) fn factor(&self) -> f32 {
            self.state.factor.get()
        }

        pub(crate) fn on_change(&self, callback: ChangeCallback) {
            ReentrantSlot::set_in(&self.state.callback, slot, callback);
        }
    }

    impl Drop for WebTextScale {
        fn drop(&mut self) {
            if let Some(observer) = &self.observer {
                observer.disconnect();
            }
            if let Some(probe) = &self.probe {
                probe.remove();
            }
        }
    }

    impl State {
        fn measure(&self, probe: &web_sys::Element) -> bool {
            let factor = self
                .browser_window
                .get_computed_style(probe)
                .ok()
                .flatten()
                .and_then(|style| style.get_property_value("font-size").ok())
                .and_then(|size| factor_for_font_size(&size));
            factor.is_some_and(|factor| self.factor.replace(factor) != factor)
        }
    }

    fn append_probe(browser_window: &web_sys::Window) -> Result<web_sys::Element, JsValue> {
        let document = browser_window
            .document()
            .ok_or_else(|| JsValue::from_str("no document"))?;
        let root = document
            .document_element()
            .ok_or_else(|| JsValue::from_str("no document element"))?;
        let probe = document.create_element("div")?;
        probe.set_attribute("aria-hidden", "true")?;
        probe.set_attribute(
            "style",
            "position: fixed; left: 0; top: 0; width: 1em; height: 1em; \
             font: medium sans-serif; visibility: hidden; pointer-events: none",
        )?;
        root.append_child(&probe)?;
        Ok(probe)
    }

    fn notify(foreground_executor: &ForegroundExecutor, state: Weak<State>) {
        foreground_executor
            .spawn(async move {
                if let Some(state) = state.upgrade() {
                    ReentrantSlot::with_in(&state.callback, slot, |callback| callback());
                }
            })
            .detach();
    }

    fn slot(callback: &mut ReentrantSlot<ChangeCallback>) -> &mut ReentrantSlot<ChangeCallback> {
        callback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_factor_is_the_default_font_size_over_sixteen_pixels() {
        assert_eq!(factor_for_font_size("16px"), Some(1.0));
        assert_eq!(factor_for_font_size("20px"), Some(1.25));
        assert_eq!(factor_for_font_size("12px"), Some(0.75));
        for unusable in ["", "20", "medium", "0px", "-4px", "NaNpx", "infpx"] {
            assert_eq!(factor_for_font_size(unusable), None, "{unusable:?}");
        }
    }
}

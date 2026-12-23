use futures::channel::oneshot;
use gpui::{
    AppContext, Application, ApplicationHandle, Context, IntoElement, Render, Styled, Window,
    WindowHandle, WindowOptions, div, rgb,
};
use gpui_platform_web::{WebBackendPreference, WebPlatform};
use std::rc::Rc;
use wasm_bindgen::prelude::*;

fn main() {
    gpui_platform_web::init_logging();
}

struct Surface;

impl Render for Surface {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().bg(rgb(0xff3366))
    }
}

#[wasm_bindgen]
pub struct WebGpuWindow {
    app: ApplicationHandle,
    window: WindowHandle<Surface>,
}

#[wasm_bindgen]
impl WebGpuWindow {
    pub async fn mount() -> Result<WebGpuWindow, JsValue> {
        let platform = WebPlatform::new_with_backend(false, WebBackendPreference::WebGpu);
        let (ready, mounted) = oneshot::channel();
        let app = Application::with_platform(Rc::new(platform)).run_embedded(move |cx| {
            let window = cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| Surface));
            let _ = ready.send(window);
        });
        let window = mounted
            .await
            .map_err(|error| JsValue::from_str(&error.to_string()))?
            .await
            .map_err(|error| JsValue::from_str(&error.to_string()))?;
        Ok(Self { app, window })
    }

    pub fn unmount(&self) -> Result<(), JsValue> {
        self.app
            .update(|cx| {
                self.window
                    .update(cx, |_, window, _| window.remove_window())
            })
            .map_err(|error| JsValue::from_str(&error.to_string()))
    }
}

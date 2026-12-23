#[cfg(target_family = "wasm")]
use anyhow::Result;
use gpui::DisplayId;
#[cfg(target_family = "wasm")]
use gpui::{Bounds, Pixels, PlatformDisplay, Point, Size, px};
use uuid::Uuid;

fn display_uuid(id: DisplayId) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("gpui-web-display-{}", u64::from(id)).as_bytes(),
    )
}

#[cfg(target_family = "wasm")]
#[derive(Debug)]
pub struct WebDisplay {
    id: DisplayId,
    uuid: Uuid,
    browser_window: web_sys::Window,
}

// Safety: `web_sys::Window` is only accessed from the main thread. Displays
// are handed out as `Rc<dyn PlatformDisplay>` and read by GPUI on the
// foreground thread; background worker threads (when the `multithreaded`
// feature is enabled) never touch them.
#[cfg(target_family = "wasm")]
unsafe impl Send for WebDisplay {}
#[cfg(target_family = "wasm")]
unsafe impl Sync for WebDisplay {}

#[cfg(target_family = "wasm")]
impl WebDisplay {
    pub fn new(browser_window: web_sys::Window) -> Self {
        let id = DisplayId::new(1);
        WebDisplay {
            id,
            uuid: display_uuid(id),
            browser_window,
        }
    }

    fn screen_size(&self) -> Size<Pixels> {
        let Some(screen) = self.browser_window.screen().ok() else {
            return Size {
                width: px(1920.),
                height: px(1080.),
            };
        };

        let width = screen.width().unwrap_or(1920) as f32;
        let height = screen.height().unwrap_or(1080) as f32;

        Size {
            width: px(width),
            height: px(height),
        }
    }

    fn viewport_size(&self) -> Size<Pixels> {
        let width = self
            .browser_window
            .inner_width()
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(1920.0) as f32;
        let height = self
            .browser_window
            .inner_height()
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(1080.0) as f32;

        Size {
            width: px(width),
            height: px(height),
        }
    }
}

#[cfg(target_family = "wasm")]
impl PlatformDisplay for WebDisplay {
    // Browsers don't expose the refresh rate; it could only be estimated from
    // `requestAnimationFrame` cadence.
    fn refresh_interval(&self) -> Option<std::time::Duration> {
        None
    }

    fn id(&self) -> DisplayId {
        self.id
    }

    fn uuid(&self) -> Result<Uuid> {
        Ok(self.uuid)
    }

    fn bounds(&self) -> Bounds<Pixels> {
        let size = self.screen_size();
        Bounds {
            origin: Point::default(),
            size,
        }
    }

    fn visible_bounds(&self) -> Bounds<Pixels> {
        let size = self.viewport_size();
        Bounds {
            origin: Point::default(),
            size,
        }
    }

    fn default_bounds(&self) -> Bounds<Pixels> {
        let visible = self.visible_bounds();
        let width = visible.size.width * 0.75;
        let height = visible.size.height * 0.75;
        let origin_x = (visible.size.width - width) / 2.0;
        let origin_y = (visible.size.height - height) / 2.0;
        Bounds {
            origin: Point::new(origin_x, origin_y),
            size: Size { width, height },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_uuid_is_stable_across_instances() {
        let id = DisplayId::new(1);
        let first = display_uuid(id);
        let second = display_uuid(id);
        assert_eq!(first, second);
        assert!(!first.is_nil());
        assert_eq!(first.get_version(), Some(uuid::Version::Sha1));
        assert_eq!(first.get_variant(), uuid::Variant::RFC4122);
    }

    #[test]
    fn display_uuid_differs_for_distinct_ids() {
        assert_ne!(
            display_uuid(DisplayId::new(1)),
            display_uuid(DisplayId::new(2))
        );
    }
}

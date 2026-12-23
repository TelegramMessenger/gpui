use gpui::{Empty, WindowHandle, WindowId};

use super::*;

impl WaylandWindow {
    /// A window that is never drawn, because a test has no GPU.
    pub(in crate::linux::wayland) fn without_renderer(
        id: u64,
        globals: Globals,
        client: WaylandClientStatePtr,
    ) -> Self {
        let bounds = Bounds::new(Point::default(), size(px(800.), px(600.)));
        let params = WindowParams {
            window_bounds: WindowBounds::Windowed(bounds),
            titlebar: None,
            kind: WindowKind::Normal,
            is_movable: true,
            app_owns_titlebar_drag: false,
            is_resizable: true,
            is_minimizable: true,
            focus: true,
            show: true,
            icon: None,
            display_id: None,
            app_id: None,
            window_min_size: None,
        };
        let surface = globals.compositor.create_surface(&globals.qh, ());
        let surface_state =
            WaylandSurfaceState::new(&surface, &globals, &params, None, None, None).unwrap();
        let frame_ping = globals.frame_ping.clone();
        let state = WaylandWindowState {
            surface_state,
            parent: None,
            children: FxHashMap::default(),
            surface,
            title: String::new(),
            app_id: None,
            appearance: WindowAppearance::Light,
            kde_blur: None,
            background_effects: None,
            viewport: None,
            outputs: FxHashMap::default(),
            display: None,
            globals,
            renderer: None,
            bounds,
            scale: 1.0,
            input_handler: None,
            ime_focus: None,
            decorations: WindowDecorations::Client,
            background_appearance: WindowBackgroundAppearance::Opaque,
            fullscreen: false,
            maximized: false,
            visibility: WindowVisibility::Visible,
            tiling: Tiling::default(),
            window_bounds: bounds,
            client,
            handle: WindowHandle::<Empty>::new(WindowId::from(id)).into(),
            active: false,
            hovered: false,
            redraw_requested: false,
            presentation: PresentationState::Unpresented,
            pending_frame_callback: None,
            in_progress_configure: None,
            resize_throttle: false,
            in_progress_window_controls: None,
            window_controls: WindowControls::default(),
            client_inset: None,
            client_corner_radii: Corners::default(),
            accesskit_adapter: None,
        };
        Self(WaylandWindowStatePtr {
            state: Rc::new(RefCell::new(state)),
            callbacks: Rc::new(RefCell::new(Callbacks::default())),
            frame_loop: Rc::new(Cell::new(FrameLoop::Unconfigured)),
            frame_ping,
        })
    }
}

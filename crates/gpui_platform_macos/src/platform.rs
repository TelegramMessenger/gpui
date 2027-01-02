use crate::{
    AppleActivity, BoolExt, MacDisplay, MacKeyboardLayout, MacWindow, NSStringExt,
    events::key_to_menu_equivalent, is_gpui_window, main_thread_marker, ns_string,
    pasteboard::Pasteboard, renderer, set_active_window_cursor_style,
    system_notifications::NotificationCommand,
};
use anyhow::{Context as _, anyhow};
use block2::RcBlock;
use core_foundation::{
    runloop::{CFRunLoopGetMain, CFRunLoopRun, CFRunLoopStop},
    string::CFStringRef,
};
use ctor::ctor;
use dispatch2::DispatchQueue;
use futures::channel::oneshot;
use gpui::{
    Action, ActivationPolicy, ActivityGuard, AnyWindowHandle, ClipboardImagePreferences,
    ClipboardItem, ClipboardKind, CursorStyle, ForegroundExecutor, GraphicalEnvironment,
    HeadlessWindows, KeyBinding, Keymap, Menu, MenuItem, MenuRole, PathPromptOptions, Platform,
    PlatformCallbacks, PlatformDisplay, PlatformKeyboardLayout, PlatformTextSystem, PlatformWindow,
    PowerMode, Result, Task, ThermalState, WindowAppearance, WindowKind, WindowParams,
    WindowingRequest, popup::PopupNotSupportedError,
};
use gpui_platform_apple::{
    keychain,
    process_info::{self, ProcessInfoObserver},
};
use gpui_util::{ResultExt, new_std_command};
use objc2::{
    AnyThread, DefinedClass, Encode, MainThreadMarker, MainThreadOnly, Message, class,
    define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Ivar, NSObject, NSObjectProtocol, Sel},
    sel,
};
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSAppearanceNameVibrantDark,
    NSAppearanceNameVibrantLight, NSApplication, NSApplicationActivationPolicy,
    NSApplicationOcclusionState, NSControlStateValueOn, NSCursor, NSDocumentController, NSEvent,
    NSEventModifierFlags, NSEventType, NSMenu, NSMenuItem, NSModalResponse, NSModalResponseOK,
    NSOpenPanel, NSSavePanel, NSScroller, NSScrollerStyle, NSWindowAnimationBehavior, NSWorkspace,
    NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidWakeNotification,
    NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSActivityOptions, NSArray, NSBundle, NSError, NSPoint, NSProcessInfo, NSString, NSURL,
};
use parking_lot::Mutex;
use semver::Version;
use std::{
    cell::Cell,
    ffi::{CStr, OsStr, c_void},
    os::{raw::c_char, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    str,
    sync::{
        Arc, Once,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use strum::IntoEnumIterator as _;

const MAC_PLATFORM_IVAR: &CStr = c"platform";

/// How often to repeat `stop:` while quitting.
const STOP_INTERVAL: Duration = Duration::from_millis(50);

static mut APP_CLASS: *const AnyClass = ptr::null();
static mut APP_DELEGATE_CLASS: *const AnyClass = ptr::null();

#[ctor(unsafe)]
unsafe fn build_classes() {
    unsafe {
        APP_CLASS = {
            let mut decl = ClassBuilder::new(c"GPUIApplication", class!(NSApplication))
                .expect("failed to register GPUIApplication");
            decl.add_ivar::<*mut c_void>(MAC_PLATFORM_IVAR);
            decl.add_method(
                sel!(sendEvent:),
                send_event as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(terminate:),
                terminate as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.register()
        }
    };
    unsafe {
        APP_DELEGATE_CLASS = {
            let mut decl = ClassBuilder::new(c"GPUIApplicationDelegate", class!(NSResponder))
                .expect("failed to register GPUIApplicationDelegate");
            decl.add_ivar::<*mut c_void>(MAC_PLATFORM_IVAR);
            decl.add_method(
                sel!(applicationWillFinishLaunching:),
                will_finish_launching as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(applicationDidFinishLaunching:),
                did_finish_launching as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(applicationShouldHandleReopen:hasVisibleWindows:),
                should_handle_reopen as extern "C-unwind" fn(_, Sel, *mut AnyObject, Bool) -> Bool,
            );
            decl.add_method(
                sel!(handleGPUIMenuItem:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            // Add menu item handlers so that OS save panels have the correct key commands
            decl.add_method(
                sel!(cut:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(copy:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(paste:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(selectAll:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(undo:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(redo:),
                handle_menu_item as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(validateMenuItem:),
                validate_menu_item as extern "C-unwind" fn(_, Sel, *mut NSMenuItem) -> Bool,
            );
            decl.add_method(
                sel!(menuWillOpen:),
                menu_will_open as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(applicationDockMenu:),
                handle_dock_menu as extern "C-unwind" fn(_, Sel, *mut AnyObject) -> *mut AnyObject,
            );
            decl.add_method(
                sel!(application:openURLs:),
                open_urls as extern "C-unwind" fn(_, Sel, *mut AnyObject, *mut AnyObject),
            );

            decl.add_method(
                sel!(onKeyboardLayoutChange:),
                on_keyboard_layout_change as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );

            decl.add_method(
                sel!(onScreenParametersChange:),
                on_screen_parameters_change as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );

            decl.add_method(
                sel!(onSystemSleep:),
                on_system_sleep as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );
            decl.add_method(
                sel!(onSystemWake:),
                on_system_wake as extern "C-unwind" fn(_, Sel, *mut AnyObject),
            );

            decl.register()
        }
    }
}

pub struct MacPlatform(Mutex<MacPlatformState>, MainThreadMarker);

struct MenuItemIvars {
    action: Box<dyn Action>,
    disabled: bool,
}

#[derive(Default)]
struct SystemMenus {
    window: Option<Retained<NSMenu>>,
    services: Option<Retained<NSMenu>>,
    legacy_window: Option<Retained<NSMenu>>,
}

impl SystemMenus {
    fn record_top_level(&mut self, config: &Menu, menu: &Retained<NSMenu>) {
        self.record_role(config.role, menu);
        if config.name == "Window" {
            self.legacy_window.get_or_insert_with(|| menu.clone());
        }
    }

    fn record_role(&mut self, role: Option<MenuRole>, menu: &Retained<NSMenu>) {
        let slot = match role {
            Some(MenuRole::Window) => &mut self.window,
            Some(MenuRole::Services) => &mut self.services,
            None => return,
        };
        slot.get_or_insert_with(|| menu.clone());
    }

    fn install(self, app: &NSApplication) {
        // Remove the title fallback after one release.
        let window = self.window.or_else(|| {
            let menu = self.legacy_window?;
            static WARN: Once = Once::new();
            WARN.call_once(|| {
                log::warn!("Selecting the Window menu by title is deprecated. Set .role(MenuRole::Window) instead.");
            });
            Some(menu)
        });
        app.setWindowsMenu(window.as_deref());
        app.setServicesMenu(self.services.as_deref());
    }
}

define_class!(
    /// The action of a menu item, held by the item as its represented object.
    ///
    /// AppKit can still report an item whose menu was replaced while it was open, as the
    /// Dock does. So an action lives as long as its item: a table of the current actions
    /// would run another one for that item, and a table of all of them would grow with
    /// every rebuilt menu.
    // SAFETY: `NSObject` has no subclassing requirements and `MenuItemAction` does not
    // implement `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = MenuItemIvars]
    struct MenuItemAction;

    unsafe impl NSObjectProtocol for MenuItemAction {}
);

impl MenuItemAction {
    fn attach(item: &NSMenuItem, action: Box<dyn Action>, disabled: bool) {
        let this = Self::alloc().set_ivars(MenuItemIvars { action, disabled });
        // SAFETY: `NSObject::init` has no preconditions, and a menu item takes any
        // object as its represented one.
        unsafe {
            let this: Retained<Self> = msg_send![super(this), init];
            item.setRepresentedObject(Some(&this));
        }
    }

    /// `None` for items without an action: disabled submenus, and items an application
    /// adds to the menu bar through AppKit.
    fn of(item: &NSMenuItem) -> Option<Retained<Self>> {
        item.representedObject()?.downcast().ok()
    }
}

pub(crate) struct MacPlatformState {
    _foreground_session: gpui_platform_apple::AppleForegroundSession,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<dyn PlatformTextSystem>,
    renderer_context: renderer::Context,
    /// Opens the windows of a platform created headless, which never runs `NSApplication`.
    headless_windows: Option<HeadlessWindows>,
    activation_policy: ActivationPolicy,
    application_created: bool,
    general_pasteboard: Option<Pasteboard>,
    clipboard_image_preferences: ClipboardImagePreferences,
    find_pasteboard: Option<Pasteboard>,
    callbacks: Rc<PlatformCallbacks>,
    thermal_observer: Option<ProcessInfoObserver>,
    power_mode_observer: Option<ProcessInfoObserver>,
    system_power_observers_registered: bool,
    finish_launching: Option<Box<dyn FnOnce()>>,
    dock_menu: Option<Retained<NSMenu>>,
    /// Mirrors `[NSCursor setHiddenUntilMouseMoves:]` state, which AppKit doesn't expose.
    cursor_visible: Arc<AtomicBool>,
    system_notifications: crate::system_notifications::SystemNotificationState,
}

/// The activation policy that stands for a windowing mode: an app is headless while it has no
/// Dock icon or menu bar.
fn activation_policy_for(request: &WindowingRequest) -> ActivationPolicy {
    match request {
        WindowingRequest::Headless => ActivationPolicy::Accessory,
        WindowingRequest::Windowed(_) => ActivationPolicy::Regular,
    }
}

fn native_activation_policy(policy: ActivationPolicy) -> NSApplicationActivationPolicy {
    match policy {
        ActivationPolicy::Regular => NSApplicationActivationPolicy::Regular,
        ActivationPolicy::Accessory => NSApplicationActivationPolicy::Accessory,
    }
}

impl MacPlatform {
    fn run_quit_callback(&self) {
        self.callbacks().quit.with(|callback| callback());
    }

    /// Takes the app's windows off the screen once `run` is over. `MacWindow` closes its native
    /// window in a foreground task, which gets no turn anymore, so the window would otherwise
    /// stay there, frozen, until the process exits.
    fn hide_native_windows(&self) {
        for window in NSApplication::sharedApplication(self.1).windows() {
            // An animated window, such as a popup, stays visible until the run loop animates it.
            window.setAnimationBehavior(NSWindowAnimationBehavior::None);
            window.orderOut(None);
        }
        // The run loop would otherwise commit this.
        // SAFETY: `flush` takes no arguments, and this is the main thread.
        let _: () = unsafe { msg_send![class!(CATransaction), flush] };
    }

    pub fn new(headless: bool) -> Self {
        let marker = main_thread_marker().expect("Mac platform not created on main thread");
        let foreground_session = gpui_platform_apple::AppleForegroundSession::new();
        let foreground_executor = foreground_session.executor().clone();

        #[cfg(feature = "font-kit")]
        let text_system = Arc::new(gpui_platform_apple::AppleTextSystem::new());

        #[cfg(not(feature = "font-kit"))]
        let text_system = {
            if !headless {
                log::warn!(
                    "gpui_platform_macos was compiled without the `font-kit` feature, so no text will be rendered."
                );
            }
            Arc::new(gpui::NoopTextSystem::new())
        };

        let state = Mutex::new(MacPlatformState {
            headless_windows: headless.then(|| HeadlessWindows::new(foreground_executor.clone())),
            activation_policy: ActivationPolicy::Regular,
            application_created: false,
            text_system,
            _foreground_session: foreground_session,
            foreground_executor,
            renderer_context: renderer::Context::default(),
            general_pasteboard: Pasteboard::general(),
            clipboard_image_preferences: ClipboardImagePreferences::default(),
            find_pasteboard: Pasteboard::find(),
            callbacks: Rc::default(),
            finish_launching: None,
            dock_menu: None,
            thermal_observer: None,
            power_mode_observer: None,
            system_power_observers_registered: false,
            cursor_visible: Arc::new(AtomicBool::new(true)),
            system_notifications: crate::system_notifications::SystemNotificationState::new(),
        });
        Self(state, marker)
    }

    unsafe fn create_menu_bar(
        &self,
        menus: &[Menu],
        delegate: *mut AnyObject,
        keymap: &Keymap,
    ) -> (Retained<NSMenu>, SystemMenus) {
        let mut system_menus = SystemMenus::default();
        unsafe {
            let application_menu = NSMenu::new(self.1);
            let _: () = msg_send![&application_menu, setDelegate: delegate];
            // Automatic enabling can overwrite the `disabled` state of the menus in the bar.
            application_menu.setAutoenablesItems(false);

            for menu_config in menus {
                let menu = NSMenu::new(self.1);
                let menu_title = NSString::from_str(&menu_config.name);
                menu.setTitle(&menu_title);
                let _: () = msg_send![&menu, setDelegate: delegate];

                system_menus.record_top_level(menu_config, &menu);

                for item_config in &menu_config.items {
                    menu.addItem(&self.create_menu_item(
                        item_config,
                        delegate,
                        keymap,
                        Some(&mut system_menus),
                    ));
                }

                let menu_item = NSMenuItem::new(self.1);
                menu_item.setTitle(&menu_title);
                menu_item.setSubmenu(Some(&menu));
                if menu_config.disabled {
                    disable_submenu_item(&menu_item);
                }
                application_menu.addItem(&menu_item);
            }

            (application_menu, system_menus)
        }
    }

    unsafe fn create_dock_menu(
        &self,
        menu_items: Vec<MenuItem>,
        delegate: *mut AnyObject,
        keymap: &Keymap,
    ) -> Retained<NSMenu> {
        unsafe {
            let dock_menu = NSMenu::new(self.1);
            let _: () = msg_send![&dock_menu, setDelegate: delegate];
            for item_config in menu_items {
                dock_menu.addItem(&self.create_menu_item(&item_config, delegate, keymap, None));
            }

            dock_menu
        }
    }

    unsafe fn create_menu_item(
        &self,
        item: &MenuItem,
        delegate: *mut AnyObject,
        keymap: &Keymap,
        mut system_menus: Option<&mut SystemMenus>,
    ) -> Retained<NSMenuItem> {
        unsafe {
            match item {
                MenuItem::Separator => NSMenuItem::separatorItem(self.1),
                MenuItem::Action {
                    name,
                    action,
                    os_action,
                    checked,
                    disabled,
                } => {
                    let selector = match os_action {
                        Some(gpui::OsAction::Cut) => sel!(cut:),
                        Some(gpui::OsAction::Copy) => sel!(copy:),
                        Some(gpui::OsAction::Paste) => sel!(paste:),
                        Some(gpui::OsAction::SelectAll) => sel!(selectAll:),
                        // "undo:" and "redo:" are always disabled in our case, as
                        // we don't have a NSTextView/NSTextField to enable them on.
                        Some(gpui::OsAction::Undo) => sel!(handleGPUIMenuItem:),
                        Some(gpui::OsAction::Redo) => sel!(handleGPUIMenuItem:),
                        None => sel!(handleGPUIMenuItem:),
                    };

                    let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(self.1),
                        &NSString::from_str(name),
                        Some(selector),
                        &NSString::from_str(""),
                    );
                    if Self::os_version() >= Version::new(12, 0, 0) {
                        item.setAllowsAutomaticKeyEquivalentLocalization(false);
                    }
                    set_menu_shortcut(
                        &item,
                        keymap
                            .bindings_for_action_in_context(action.as_ref(), &[])
                            .next_back(),
                    );

                    if *checked {
                        item.setState(NSControlStateValueOn);
                    }
                    item.setEnabled(!disabled);

                    MenuItemAction::attach(&item, action.boxed_clone(), *disabled);
                    item
                }
                MenuItem::Submenu(Menu {
                    name,
                    items,
                    disabled,
                    role,
                }) => {
                    let item = NSMenuItem::new(self.1);
                    let submenu = NSMenu::new(self.1);
                    if let Some(menus) = &mut system_menus {
                        menus.record_role(*role, &submenu);
                    }
                    let _: () = msg_send![&submenu, setDelegate: delegate];
                    for item in items {
                        submenu.addItem(&self.create_menu_item(
                            item,
                            delegate,
                            keymap,
                            system_menus.as_deref_mut(),
                        ));
                    }
                    item.setSubmenu(Some(&submenu));
                    if *disabled {
                        disable_submenu_item(&item);
                    }
                    item.setTitle(&NSString::from_str(name));
                    item
                }
                #[expect(
                    deprecated,
                    reason = "Support the previous Services API for one release"
                )]
                MenuItem::SystemMenu(gpui::OsMenu { name, menu_type }) => {
                    let role = match menu_type {
                        gpui::SystemMenuType::Services => MenuRole::Services,
                    };
                    let submenu = MenuItem::submenu(Menu::new(name.clone()).role(role));
                    self.create_menu_item(&submenu, delegate, keymap, system_menus)
                }
            }
        }
    }

    fn os_version() -> Version {
        let version = NSProcessInfo::processInfo().operatingSystemVersion();
        Version::new(
            version.majorVersion as u64,
            version.minorVersion as u64,
            version.patchVersion as u64,
        )
    }

    // Before the app finishes launching there is no delegate yet;
    // `did_finish_launching` registers the observers then.
    fn ensure_system_power_observers(&self) {
        if self.0.lock().system_power_observers_registered {
            return;
        }

        // The shared application must be created through `APP_CLASS`, or `run`
        // finds a plain `NSApplication` without the `platform` ivar; only the
        // delegate lookup goes through the typed binding.
        // SAFETY: APP_CLASS is registered during startup and `sharedApplication`
        // returns a live NSApplication instance.
        let delegate = unsafe {
            let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
            (*(app as *const NSApplication)).delegate()
        };
        if let Some(delegate) = delegate {
            register_system_power_observers(delegate.as_ref());
            self.0.lock().system_power_observers_registered = true;
        }
    }
}

impl Platform for MacPlatform {
    fn platform_info(&self) -> gpui::PlatformInfo {
        gpui::PlatformInfo {
            os: gpui::OperatingSystem::Mac,
            target: gpui::PlatformTarget::Native,
        }
    }

    fn foreground_executor(&self) -> gpui::ForegroundExecutor {
        self.0.lock().foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.0.lock().text_system.clone()
    }

    fn run(&self, on_finish_launching: Box<dyn FnOnce()>) {
        let mut state = self.0.lock();
        if state.headless_windows.is_some() {
            drop(state);
            on_finish_launching();
            // SAFETY: The platform is only created and run on the main thread.
            unsafe { CFRunLoopRun() };
            self.run_quit_callback();
            return;
        }
        state.finish_launching = Some(on_finish_launching);
        drop(state);

        unsafe {
            let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
            // An accessory app must not register in the Dock during launch, so its
            // policy has to precede the run loop. `Regular` is applied in
            // `did_finish_launching` instead: setting it this early leaves the menu
            // bar of an unbundled app launched from a terminal unclickable.
            let policy = {
                let mut state = self.0.lock();
                state.application_created = true;
                state.activation_policy
            };
            if policy == ActivationPolicy::Accessory {
                let _: Bool = msg_send![app, setActivationPolicy: native_activation_policy(policy)];
            }
            let app_delegate: Retained<AnyObject> = msg_send![APP_DELEGATE_CLASS, new];
            let _: () = msg_send![app, setDelegate: &*app_delegate];

            let self_ptr = self as *const Self as *mut c_void;
            mac_platform_ivar(&*app)
                .load_ptr::<*mut c_void>(&*app)
                .write(self_ptr);
            mac_platform_ivar(&app_delegate)
                .load_ptr::<*mut c_void>(&app_delegate)
                .write(self_ptr);

            autoreleasepool(|_| {
                let _: () = msg_send![app, run];
                self.run_quit_callback();
                self.hide_native_windows();
                // AppKit's `terminate:` posts this, and other libraries in the process can
                // rely on it.
                let center: *mut AnyObject = msg_send![class!(NSNotificationCenter), defaultCenter];
                let _: () = msg_send![center,
                    postNotificationName: ns_string("NSApplicationWillTerminateNotification"),
                    object: app
                ];
            });

            let notification_center: *mut AnyObject =
                msg_send![class!(NSNotificationCenter), defaultCenter];
            let _: () = msg_send![notification_center, removeObserver: &*app_delegate];
            let workspace_center = NSWorkspace::sharedWorkspace().notificationCenter();
            let _: () = msg_send![&*workspace_center, removeObserver: &*app_delegate];

            mac_platform_ivar(&*app)
                .load_ptr::<*mut c_void>(&*app)
                .write(ptr::null_mut());
            mac_platform_ivar(&app_delegate)
                .load_ptr::<*mut c_void>(&app_delegate)
                .write(ptr::null_mut());
            let current_delegate: *mut AnyObject = msg_send![app, delegate];
            if ptr::eq(current_delegate, Retained::as_ptr(&app_delegate)) {
                let _: () = msg_send![app, setDelegate: ptr::null::<AnyObject>()];
            }
        }
        let mut state = self.0.lock();
        state.application_created = false;
        state.system_power_observers_registered = false;
    }

    fn quit(&self) {
        // This only makes `run` return, which shuts the app down once nothing on the stack
        // borrows it. Queueing on the foreground executor orders `quit` behind any foreground
        // tasks spawned earlier, even when a burst yields across `CFRunLoop` slices.
        let (headless, executor) = {
            let state = self.0.lock();
            (
                state.headless_windows.is_some(),
                state.foreground_executor.clone(),
            )
        };
        let background_executor = executor.background_executor();
        executor
            .spawn(async move {
                if headless {
                    // SAFETY: The main run loop lives as long as the process.
                    unsafe { CFRunLoopStop(CFRunLoopGetMain()) };
                    return;
                }
                // Inside a modal session, `stop:` ends only that session. Repeat it until `run`
                // returns, after which this task gets no more turns.
                loop {
                    stop_application();
                    background_executor.timer(STOP_INTERVAL).await;
                }
            })
            .detach();
    }

    fn restart(&self, binary_path: Option<PathBuf>, arguments: Vec<std::ffi::OsString>) {
        let app_path = binary_path
            .or_else(|| {
                self.app_path()
                    .ok()
                    // When the app is not bundled, `app_path` returns the
                    // directory containing the executable. Disregard this
                    // and get the path to the executable itself.
                    .and_then(|path| (path.extension()?.to_str()? == "app").then_some(path))
            })
            .unwrap_or_else(|| std::env::current_exe().unwrap());

        #[allow(
            clippy::disallowed_methods,
            reason = "We are restarting ourselves, using std command thus is fine"
        )]
        let restart_process = restart_command(std::process::id(), &app_path, &arguments).spawn();
        match restart_process {
            Ok(_) => self.quit(),
            Err(e) => log::error!("failed to spawn restart script: {:?}", e),
        }
    }

    #[allow(deprecated)]
    fn activate(&self, ignoring_other_apps: bool) {
        let app = NSApplication::sharedApplication(self.1);
        app.activateIgnoringOtherApps(ignoring_other_apps);
    }

    fn set_activation_policy(&self, policy: ActivationPolicy) {
        let mut state = self.0.lock();
        state.activation_policy = policy;
        let should_apply = state.application_created && state.headless_windows.is_none();
        drop(state);
        if should_apply {
            unsafe {
                let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
                let _: Bool = msg_send![app, setActivationPolicy: native_activation_policy(policy)];
            }
        }
    }

    fn set_initial_windowing(&self, request: WindowingRequest) {
        self.set_activation_policy(activation_policy_for(&request));
    }

    fn request_windowing(&self, request: WindowingRequest) -> Task<Result<()>> {
        let state = self.0.lock();
        if state.headless_windows.is_some() {
            return Task::ready(Err(anyhow!(
                "a platform created headless has no application to switch windowing modes"
            )));
        }
        let policy = activation_policy_for(&request);
        if state.activation_policy == policy {
            return Task::ready(Err(match request {
                WindowingRequest::Headless => anyhow!("already headless"),
                WindowingRequest::Windowed(_) => anyhow!("already windowed"),
            }));
        }
        drop(state);
        self.set_activation_policy(policy);
        Task::ready(Ok(()))
    }

    fn graphical_environment(&self) -> Option<GraphicalEnvironment> {
        let state = self.0.lock();
        (state.headless_windows.is_none() && state.activation_policy == ActivationPolicy::Regular)
            .then(GraphicalEnvironment::detect)
    }

    fn hide(&self) {
        NSApplication::sharedApplication(self.1).hide(None);
    }

    fn hide_other_apps(&self) {
        NSApplication::sharedApplication(self.1).hideOtherApplications(None);
    }

    fn unhide_other_apps(&self) {
        NSApplication::sharedApplication(self.1).unhideAllApplications(None);
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        MacDisplay::primary().map(|display| Rc::new(display) as Rc<_>)
    }

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        MacDisplay::all()
            .map(|screen| Rc::new(screen) as Rc<_>)
            .collect()
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        if self.0.lock().headless_windows.is_some() {
            return None;
        }
        MacWindow::active_window(self.1)
    }

    // Returns the windows ordered front-to-back, meaning that the active
    // window is the first one in the returned vec.
    fn window_stack(&self) -> Option<Vec<AnyWindowHandle>> {
        if self.0.lock().headless_windows.is_some() {
            return None;
        }
        Some(MacWindow::ordered_windows(self.1))
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        // Read before locking: AppKit can call back into the platform.
        let appearance = self.window_appearance();
        if let Some(windows) = &self.0.lock().headless_windows {
            return Ok(windows.open(options, appearance));
        }

        // Native popups are not implemented on macOS yet. Rejecting lets callers fall back to
        // gpui's in-window popovers.
        if let WindowKind::AnchoredPopup(_) = options.kind {
            return Err(PopupNotSupportedError.into());
        }

        let (cursor_visible, foreground_executor, renderer_context) = {
            let guard = self.0.lock();
            (
                guard.cursor_visible.clone(),
                guard.foreground_executor.clone(),
                guard.renderer_context.clone(),
            )
        };

        let window = MacWindow::open(
            handle,
            options,
            cursor_visible,
            foreground_executor,
            renderer_context,
            self.1,
        )?;
        Ok(Box::new(window))
    }

    fn window_appearance(&self) -> WindowAppearance {
        unsafe {
            let app = NSApplication::sharedApplication(self.1);
            let appearance: Option<Retained<NSAppearance>> = msg_send![&app, effectiveAppearance];
            crate::window_appearance::window_appearance_from_native(appearance.as_deref())
        }
    }

    fn set_window_appearance(&self, appearance: Option<WindowAppearance>) {
        unsafe {
            let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
            // `None` clears the override by setting a nil appearance, so the app
            // falls back to tracking the system-wide light/dark setting.
            let ns_appearance = appearance.and_then(|appearance| {
                let name = match appearance {
                    WindowAppearance::Light => NSAppearanceNameAqua,
                    WindowAppearance::Dark => NSAppearanceNameDarkAqua,
                    WindowAppearance::VibrantLight => NSAppearanceNameVibrantLight,
                    WindowAppearance::VibrantDark => NSAppearanceNameVibrantDark,
                };
                NSAppearance::appearanceNamed(name)
            });
            let _: () = msg_send![app, setAppearance: ns_appearance.as_deref()];
        }
    }

    fn open_url(&self, url: &str) {
        let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else {
            log::error!("Failed to create NSURL from string: {url}");
            return;
        };
        NSWorkspace::sharedWorkspace().openURL(&url);
    }

    fn register_url_scheme(&self, scheme: &str) -> Task<anyhow::Result<()>> {
        if let Err(error) = gpui::validate_url_scheme(scheme) {
            return Task::ready(Err(error));
        }

        // API only available post Monterey
        // https://developer.apple.com/documentation/appkit/nsworkspace/3753004-setdefaultapplicationaturl
        let (done_tx, done_rx) = oneshot::channel();
        if Self::os_version() < Version::new(12, 0, 0) {
            return Task::ready(Err(anyhow!(
                "macOS 12.0 or later is required to register URL schemes"
            )));
        }

        let Some(bundle_id) = NSBundle::mainBundle().bundleIdentifier() else {
            return Task::ready(Err(anyhow!("Can only register URL scheme in bundled apps")));
        };

        let workspace = NSWorkspace::sharedWorkspace();
        let Some(app) = workspace.URLForApplicationWithBundleIdentifier(&bundle_id) else {
            return Task::ready(Err(anyhow!(
                "Cannot register URL scheme until app is installed"
            )));
        };

        let scheme = NSString::from_str(scheme);

        let done_tx = Cell::new(Some(done_tx));
        let handler = RcBlock::new(move |error: *mut NSError| {
            let result = if let Some(error) = unsafe { error.as_ref() } {
                Err(anyhow!(
                    "Failed to register: {}",
                    error.localizedDescription()
                ))
            } else {
                Ok(())
            };

            if let Some(done_tx) = done_tx.take() {
                _ = done_tx.send(result);
            }
        });

        workspace.setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
            &app,
            &scheme,
            Some(&handler),
        );

        self.foreground_executor()
            .background_executor()
            .spawn(async { done_rx.await? })
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        let (done_tx, done_rx) = oneshot::channel();
        self.foreground_executor()
            .spawn(async move {
                // AppKit can return nil despite the nonnull annotation used by objc2's
                // generated binding. This runs on the main thread via the foreground executor.
                // TODO: Switch back to NSOpenPanel::openPanel when objc2-app-kit 0.4
                // is published and adopted; it fixes the return type to be nullable:
                // https://github.com/madsmtm/objc2/commit/b92857df57aa85dc41e9887534b1ccfa3fe902e4
                let panel: Option<Retained<NSOpenPanel>> =
                    unsafe { msg_send![class!(NSOpenPanel), openPanel] };
                let Some(panel) = panel else {
                    // The receiver may have been dropped while the panel was being created.
                    _ = done_tx.send(Err(anyhow!("macOS could not create the open dialog")));
                    return;
                };
                if let Some(url) = options
                    .starting_directory
                    .and_then(NSURL::from_directory_path)
                {
                    panel.setDirectoryURL(Some(&url));
                }
                panel.setCanChooseDirectories(options.directories);
                panel.setCanChooseFiles(options.files);
                panel.setAllowsMultipleSelection(options.multiple);

                panel.setCanCreateDirectories(true);
                panel.setResolvesAliases(false);

                let done_tx = Cell::new(Some(done_tx));
                let handler = RcBlock::new({
                    let panel = panel.clone();
                    move |response: NSModalResponse| {
                        let Some(done_tx) = done_tx.take() else {
                            return;
                        };

                        let result = (response == NSModalResponseOK).then(|| {
                            panel
                                .URLs()
                                .iter()
                                .filter(|url| url.isFileURL())
                                .filter_map(|url| url.to_file_path())
                                .collect::<Vec<_>>()
                        });
                        _ = done_tx.send(Ok(result));
                    }
                });

                if let Some(prompt) = options.prompt {
                    panel.setPrompt(Some(&NSString::from_str(prompt.as_str())));
                }

                panel.beginWithCompletionHandler(&handler);
            })
            .detach();
        done_rx
    }

    fn prompt_for_new_path(
        &self,
        directory: &Path,
        suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        let (done_tx, done_rx) = oneshot::channel();
        if directory.as_os_str().as_bytes().contains(&0)
            || suggested_name.is_some_and(|name| name.contains('\0'))
        {
            _ = done_tx.send(Err(anyhow!("Save paths cannot contain a NUL byte")));
            return done_rx;
        }
        let url = NSURL::from_directory_path(directory);
        let suggested_name = suggested_name.map(NSString::from_str);
        self.foreground_executor()
            .spawn(async move {
                // Like openPanel, savePanel may return nil despite its nonnull annotation.
                // The foreground executor ensures this call runs on the main thread.
                // TODO: Switch back to NSSavePanel::savePanel when objc2-app-kit 0.4
                // is published and adopted; it fixes the return type to be nullable:
                // https://github.com/madsmtm/objc2/commit/b92857df57aa85dc41e9887534b1ccfa3fe902e4
                let panel: Option<Retained<NSSavePanel>> =
                    unsafe { msg_send![class!(NSSavePanel), savePanel] };
                let Some(panel) = panel else {
                    // The receiver may have been dropped while the panel was being created.
                    _ = done_tx.send(Err(anyhow!("macOS could not create the save dialog")));
                    return;
                };
                panel.setDirectoryURL(url.as_deref());

                if let Some(suggested_name) = suggested_name {
                    panel.setNameFieldStringValue(&suggested_name);
                }

                let done_tx = Cell::new(Some(done_tx));
                let handler = RcBlock::new({
                    let panel = panel.clone();
                    move |response: NSModalResponse| {
                        let Some(done_tx) = done_tx.take() else {
                            return;
                        };

                        let result = if response == NSModalResponseOK {
                            panel
                                .URL()
                                .filter(|url| url.isFileURL())
                                .and_then(|url| url.to_file_path())
                                .map(|mut path| {
                                    if has_added_extension(&path)
                                        && Self::os_version() >= Version::new(15, 0, 0)
                                    {
                                        path.set_extension("");
                                    }
                                    path
                                })
                        } else {
                            None
                        };

                        _ = done_tx.send(Ok(result));
                    }
                });

                panel.beginWithCompletionHandler(&handler);
            })
            .detach();

        done_rx
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        true
    }

    fn reveal_path(&self, path: &Path) {
        let path = path.to_path_buf();
        self.foreground_executor()
            .background_executor()
            .spawn(async move {
                let full_path = NSString::from_str(path.to_str().unwrap_or(""));
                let root_full_path = NSString::from_str("");
                NSWorkspace::sharedWorkspace()
                    .selectFile_inFileViewerRootedAtPath(Some(&full_path), &root_full_path);
            })
            .detach();
    }

    fn open_with_system(&self, path: &Path) {
        let path = path.to_owned();
        self.foreground_executor()
            .background_executor()
            .spawn(async move {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "running on a background thread, so blocking is fine"
                )]
                new_std_command("open")
                    .arg("--")
                    .arg(path)
                    .status()
                    .context("invoking open command")
                    .log_err();
            })
            .detach();
    }

    fn callbacks(&self) -> Rc<PlatformCallbacks> {
        self.0.lock().callbacks.clone()
    }

    fn on_thermal_state_change(&self, callback: Box<dyn FnMut()>) {
        let observer = process_info::observe_thermal_state(&self.foreground_executor(), callback);
        self.0.lock().thermal_observer = Some(observer);
    }

    fn on_system_sleep(&self, callback: Box<dyn FnMut()>) {
        self.callbacks().system_sleep.set(callback);
        self.ensure_system_power_observers();
    }

    fn on_power_mode_change(&self, callback: Box<dyn FnMut()>) {
        let observer = process_info::observe_power_mode(&self.foreground_executor(), callback);
        self.0.lock().power_mode_observer = Some(observer);
    }

    fn on_system_wake(&self, callback: Box<dyn FnMut()>) {
        self.callbacks().system_wake.set(callback);
        self.ensure_system_power_observers();
    }

    fn debug_state(&self) -> serde_json::Value {
        let app = NSApplication::sharedApplication(self.1);
        let key_window: *mut AnyObject = unsafe { msg_send![&*app, keyWindow] };
        let main_window: *mut AnyObject = unsafe { msg_send![&*app, mainWindow] };
        let window_number = |window: *mut AnyObject| -> Option<isize> {
            (!window.is_null()).then(|| unsafe { msg_send![window, windowNumber] })
        };
        // AppKit's cursor for this app, mapped back to the style GPUI would
        // have set it from. `None` when it is not one GPUI sets.
        let current_cursor = Retained::as_ptr(&NSCursor::currentCursor()).cast::<AnyObject>();
        let current_cursor_style = CursorStyle::iter().find(|style| {
            // SAFETY: The platform is only used on the main thread.
            let cursor = unsafe { crate::window::native_cursor(*style) };
            ptr::eq(cursor, current_cursor)
        });
        serde_json::json!({
            "current_cursor_style": current_cursor_style,
            "app_is_active": app.isActive(),
            "app_is_hidden": app.isHidden(),
            "app_occlusion_state_visible": app
                .occlusionState()
                .contains(NSApplicationOcclusionState::Visible),
            "key_window_number": window_number(key_window),
            "main_window_number": window_number(main_window),
            "low_power_mode": NSProcessInfo::processInfo().isLowPowerModeEnabled(),
        })
    }

    fn thermal_state(&self) -> ThermalState {
        process_info::thermal_state()
    }

    fn prevent_app_nap(&self, reason: &str) -> ActivityGuard {
        AppleActivity::prevent_app_nap(reason)
    }

    fn prevent_idle_sleep(&self, reason: &str) -> Task<Result<ActivityGuard>> {
        Task::ready(Ok(AppleActivity::begin(
            reason,
            NSActivityOptions::UserInitiated,
        )))
    }

    fn power_mode(&self) -> PowerMode {
        process_info::power_mode()
    }

    fn show_system_notification(&self, notification: gpui::SystemNotification) {
        let mut state = self.0.lock();
        let foreground_executor = state.foreground_executor.clone();
        state
            .system_notifications
            .send(
                &foreground_executor,
                NotificationCommand::Show(notification),
            )
            .detach();
    }

    fn dismiss_system_notification(&self, tag: &str) -> Task<()> {
        let mut state = self.0.lock();
        let foreground_executor = state.foreground_executor.clone();
        state.system_notifications.send(
            &foreground_executor,
            NotificationCommand::Dismiss(gpui::SharedString::from(tag.to_owned())),
        )
    }

    fn on_system_notification_response(
        &self,
        callback: Box<dyn FnMut(gpui::SystemNotificationResponse)>,
    ) {
        let mut state = self.0.lock();
        let executor = state.foreground_executor.clone();
        state.system_notifications.on_response(&executor, callback);
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(MacKeyboardLayout::new())
    }

    fn app_path(&self) -> Result<PathBuf> {
        unsafe {
            let bundle: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
            anyhow::ensure!(!bundle.is_null(), "app is not running inside a bundle");
            let path: *mut AnyObject = msg_send![bundle, bundlePath];
            anyhow::ensure!(!path.is_null(), "app bundle has no path");
            Ok(PathBuf::from(path.to_str()))
        }
    }

    fn install_menus(&self, menus: &[Menu], keymap: &Keymap) {
        let app = NSApplication::sharedApplication(self.1);
        // SAFETY: The application delegate and menus are used on the AppKit main thread.
        let (menu, system_menus) = unsafe {
            let delegate: *mut AnyObject = msg_send![&app, delegate];
            self.create_menu_bar(menus, delegate, keymap)
        };
        // AppKit looks up the Window menu when installing Enter Full Screen.
        system_menus.install(&app);
        app.setMainMenu(Some(&menu));
    }

    fn set_dock_menu(&self, menu: Vec<MenuItem>, keymap: &Keymap) {
        unsafe {
            let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
            let delegate: *mut AnyObject = msg_send![app, delegate];
            let menu = self.create_dock_menu(menu, delegate, keymap);
            // The replaced menu drops its actions, so it has to outlive the lock.
            let _replaced = self.0.lock().dock_menu.replace(menu);
        }
    }

    fn add_recent_document(&self, path: &Path) {
        if let Some(path_str) = path.to_str() {
            let document_controller = NSDocumentController::sharedDocumentController(self.1);
            let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
            document_controller.noteNewRecentDocumentURL(&url);
        }
    }

    fn path_for_auxiliary_executable(&self, name: &str) -> Result<PathBuf> {
        unsafe {
            let bundle: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
            anyhow::ensure!(!bundle.is_null(), "app is not running inside a bundle");
            let name = ns_string(name);
            let url: *mut AnyObject = msg_send![bundle, URLForAuxiliaryExecutable: name];
            anyhow::ensure!(!url.is_null(), "resource not found");
            ns_url_to_path(url)
        }
    }

    /// Match cursor style to one of the styles available
    /// in macOS's [NSCursor](https://developer.apple.com/documentation/appkit/nscursor).
    fn set_cursor_style(&self, style: CursorStyle) {
        unsafe {
            set_active_window_cursor_style(style);
        }
    }

    fn hide_cursor_until_mouse_moves(&self) {
        let cursor_visible = self.0.lock().cursor_visible.clone();
        if !cursor_visible.swap(false, Ordering::Relaxed) {
            return;
        }
        NSCursor::setHiddenUntilMouseMoves(true);
    }

    fn is_cursor_visible(&self) -> bool {
        self.0.lock().cursor_visible.load(Ordering::Relaxed)
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        NSScroller::preferredScrollerStyle(self.1) == NSScrollerStyle::Overlay
    }

    fn set_clipboard_image_preferences(&self, preferences: ClipboardImagePreferences) {
        self.0.lock().clipboard_image_preferences = preferences;
    }

    fn read_clipboard(&self, kind: ClipboardKind) -> Option<ClipboardItem> {
        let state = self.0.lock();
        match kind {
            ClipboardKind::Standard => state
                .general_pasteboard
                .as_ref()?
                .read(&state.clipboard_image_preferences),
            ClipboardKind::Find => state
                .find_pasteboard
                .as_ref()?
                .read(&ClipboardImagePreferences::default()),
        }
    }

    fn write_clipboard(&self, kind: ClipboardKind, item: ClipboardItem) {
        let state = self.0.lock();
        let pasteboard = match kind {
            ClipboardKind::Standard => &state.general_pasteboard,
            ClipboardKind::Find => &state.find_pasteboard,
        };
        if let Some(pasteboard) = pasteboard {
            pasteboard.write(item);
        }
    }

    fn write_credentials(&self, url: &str, username: &str, password: &[u8]) -> Task<Result<()>> {
        let url = url.to_string();
        let username = username.to_string();
        let password = password.to_vec();
        self.foreground_executor()
            .background_executor()
            .spawn(async move { Ok(keychain::write_credentials(&url, &username, &password)?) })
    }

    fn write_credentials_if_not_exists(
        &self,
        url: &str,
        username: &str,
        password: &[u8],
    ) -> Task<Result<bool>> {
        let url = url.to_string();
        let username = username.to_string();
        let password = password.to_vec();
        self.foreground_executor()
            .background_executor()
            .spawn(async move {
                Ok(keychain::write_credentials_if_not_exists(
                    &url, &username, &password,
                )?)
            })
    }

    fn read_credentials(&self, url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        let url = url.to_string();
        self.foreground_executor()
            .background_executor()
            .spawn(async move { Ok(keychain::read_credentials(&url)?) })
    }

    fn delete_credentials(&self, url: &str) -> Task<Result<()>> {
        let url = url.to_string();
        self.foreground_executor()
            .background_executor()
            .spawn(async move { Ok(keychain::delete_credentials(&url)?) })
    }
}

/// A command that waits until the process `app_pid` has exited and then opens `app_path` again.
fn restart_command(
    app_pid: u32,
    app_path: &Path,
    arguments: &[std::ffi::OsString],
) -> std::process::Command {
    use std::os::unix::process::CommandExt as _;

    let script = r#"
        while kill -0 $0 2> /dev/null; do
            # The process stays as a zombie until its parent waits for it.
            [[ $(ps -o stat= -p $0) == Z* ]] && break
            sleep 0.1
        done
        app_path="$1"
        shift
        # LaunchServices can still list the exited process, and `open` would then only
        # activate it. `-n` starts a bundle regardless.
        new_instance=
        if [[ $app_path == *.app ]]; then
            new_instance=-n
        fi
        if (($# > 0)); then
            open $new_instance "$app_path" --args "$@"
        else
            open $new_instance "$app_path"
        fi
    "#;

    let mut command = new_std_command("/bin/bash");
    command
        .arg("-c")
        .arg(script)
        .arg(app_pid.to_string())
        .arg(app_path)
        .args(arguments)
        .process_group(0);
    command
}

unsafe fn try_mac_platform(object: &AnyObject) -> Option<&MacPlatform> {
    unsafe {
        let platform_ptr = *mac_platform_ivar(object).load::<*mut c_void>(object);
        (!platform_ptr.is_null()).then(|| &*(platform_ptr as *const MacPlatform))
    }
}

/// Defers `callback` onto the main dispatch queue, retaining `delegate` instead of capturing a raw
/// `MacPlatform` pointer so callbacks firing after `MacPlatform::run` tears down observe a cleared
/// ivar rather than dereferencing freed memory.
unsafe fn defer_to_main_with_delegate(delegate: &AnyObject, callback: extern "C" fn(*mut c_void)) {
    let delegate = Retained::into_raw(delegate.retain()).cast::<c_void>();
    // SAFETY: `delegate` owns a retained reference transferred to `callback`, which reclaims it
    // via `Retained::from_raw`.
    unsafe {
        DispatchQueue::main().exec_async_f(delegate, callback);
    }
}

unsafe fn run_deferred_platform_callback(context: *mut c_void, run: impl FnOnce(&MacPlatform)) {
    // SAFETY: `context` was produced by `Retained::into_raw` in `defer_to_main_with_delegate`.
    let Some(delegate) = (unsafe { Retained::<AnyObject>::from_raw(context.cast()) }) else {
        return;
    };
    let Some(platform) = (unsafe { try_mac_platform(&delegate) }) else {
        return;
    };
    run(platform);
}

fn mac_platform_ivar(object: &AnyObject) -> &Ivar {
    let ivar = object
        .class()
        .instance_variable(MAC_PLATFORM_IVAR)
        .expect("platform ivar is missing");
    assert!(
        <*mut c_void>::ENCODING.equivalent_to_str(
            ivar.type_encoding()
                .to_str()
                .expect("platform ivar encoding is not UTF-8")
        ),
        "platform ivar has an unexpected type encoding"
    );
    ivar
}

// https://github.com/zed-industries/zed/issues/16969
// Workaround a bug in macOS Sequoia that adds an extra file-extension
// sometimes. e.g. `a.sql` becomes `a.sql.s` or `a.txtx` becomes `a.txtx.txt`
//
// It also does so to a name with several dots: `foo.html.haml` becomes `foo.html.haml.h`. It never
// repeats an extension, so `photo.jpg.jpg` was typed.
//
// This is conditional on OS version because I'd like to get rid of it, so that
// you can manually create a file called `a.sql.s`. That said it seems better
// to break that use-case than breaking `a.sql`. The same goes for `strings.en.json.js`.
fn has_added_extension(path: &Path) -> bool {
    let Some(filename) = path.file_name() else {
        return false;
    };
    let chunks = filename
        .as_bytes()
        .split(|&b| b == b'.')
        .collect::<Vec<_>>();
    // macOS adds extensions of known file types. A number isn't one, so `v1.0.0` was typed.
    matches!(chunks.as_slice(), &[_, .., second, third]
        if second != third
            && second.starts_with(third)
            && !third.iter().all(u8::is_ascii_digit))
}

/// Hands the release of a key to its window while Command is held. `NSApplication` shows such a
/// release to event monitors, and normally drops it then.
extern "C-unwind" fn send_event(this: &AnyObject, _: Sel, event: *mut AnyObject) {
    // SAFETY: AppKit sends a live event to the live application.
    unsafe {
        if let Some(event) = event.as_ref().and_then(|event| event.downcast_ref::<NSEvent>())
            && event.r#type() == NSEventType::KeyUp
            && event
                .modifierFlags()
                .contains(NSEventModifierFlags::Command)
            && let Some(marker) = main_thread_marker()
            // A window that Command-W closed no longer belongs to the event.
            && let Some(window) = event
                .window(marker)
                .or_else(|| NSApplication::sharedApplication(marker).keyWindow())
            && is_gpui_window(Retained::as_ptr(&window).cast_mut().cast())
        {
            window.sendEvent(event);
        }
        let _: () = msg_send![super(this, class!(NSApplication)), sendEvent: event];
    }
}

extern "C-unwind" fn will_finish_launching(_this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        let user_defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];

        // The autofill heuristic controller causes slowdown and high CPU usage.
        // We don't know exactly why. This disables the full heuristic controller.
        //
        // Adapted from: https://github.com/ghostty-org/ghostty/pull/8625
        let name = ns_string("NSAutoFillHeuristicControllerEnabled");
        let existing_value: *mut AnyObject = msg_send![user_defaults, objectForKey: name];
        if existing_value.is_null() {
            let false_value: *mut AnyObject = msg_send![class!(NSNumber), numberWithBool: Bool::NO];
            let _: () = msg_send![user_defaults, setObject: false_value, forKey: name];
        }
    }
}

extern "C-unwind" fn did_finish_launching(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        let Some(platform) = try_mac_platform(this) else {
            return;
        };
        let app: *mut AnyObject = msg_send![APP_CLASS, sharedApplication];
        let policy = platform.0.lock().activation_policy;
        let _: Bool = msg_send![app, setActivationPolicy: native_activation_policy(policy)];

        let notification_center: *mut AnyObject =
            msg_send![class!(NSNotificationCenter), defaultCenter];
        let name = ns_string("NSTextInputContextKeyboardSelectionDidChangeNotification");
        let _: () = msg_send![notification_center, addObserver: this,
            selector: sel!(onKeyboardLayoutChange:),
            name: name,
            object: ptr::null_mut::<AnyObject>()
        ];

        // Posted when a display is connected, disconnected, rearranged, or
        // changes mode, which includes its refresh rate.
        let _: () = msg_send![notification_center, addObserver: this,
            selector: sel!(onScreenParametersChange:),
            name: ns_string("NSApplicationDidChangeScreenParametersNotification"),
            object: ptr::null_mut::<AnyObject>()
        ];
        // Posted when sleeping displays wake without a full system wake or
        // display-parameter change. `this` is the app delegate, which declares
        // `onScreenParametersChange:` and is unregistered when `run` returns.
        NSWorkspace::sharedWorkspace()
            .notificationCenter()
            .addObserver_selector_name_object(
                this,
                sel!(onScreenParametersChange:),
                Some(NSWorkspaceScreensDidWakeNotification),
                None,
            );
        let callback = {
            let mut state = platform.0.lock();
            if (state.callbacks.system_sleep.is_some() || state.callbacks.system_wake.is_some())
                && !state.system_power_observers_registered
            {
                register_system_power_observers(this);
                state.system_power_observers_registered = true;
            }
            state.finish_launching.take()
        };
        if let Some(callback) = callback {
            callback();
        }
    }
}

/// `observer` must be the app delegate, whose class declares `onSystemSleep:`
/// and `onSystemWake:` (see `build_classes`).
fn register_system_power_observers(observer: &AnyObject) {
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    // SAFETY: both selectors are declared on the delegate class with the
    // notification-handler signature these observers are invoked with.
    unsafe {
        center.addObserver_selector_name_object(
            observer,
            objc2::sel!(onSystemSleep:),
            Some(NSWorkspaceWillSleepNotification),
            None,
        );
        center.addObserver_selector_name_object(
            observer,
            objc2::sel!(onSystemWake:),
            Some(NSWorkspaceDidWakeNotification),
            None,
        );
    }
}

extern "C-unwind" fn should_handle_reopen(
    this: &AnyObject,
    _: Sel,
    _: *mut AnyObject,
    has_open_windows: Bool,
) -> Bool {
    if !has_open_windows.as_bool()
        && let Some(platform) = (unsafe { try_mac_platform(this) })
    {
        platform.callbacks().reopen.with(|callback| callback());
    }
    Bool::YES
}

/// Replaces AppKit's way to quit from menus, the Dock and a logout, which calls `exit` without
/// returning from `run`, so nothing the app owns would be dropped.
extern "C-unwind" fn terminate(this: &AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: `this` is the live `GPUIApplication`, whose ivar is null unless `MacPlatform::run`
    // is on the stack and keeps the platform alive.
    unsafe {
        match try_mac_platform(this) {
            Some(platform) => platform.quit(),
            None => {
                let _: () = msg_send![super(this, class!(NSApplication)), terminate: sender];
            }
        }
    }
}

/// Makes `-[NSApplication run]`, or the modal session running inside it, return.
fn stop_application() {
    // SAFETY: Only called from the foreground executor, which polls on the main thread. `stop:`
    // accepts a null sender and the event a null context.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![app, stop: ptr::null_mut::<AnyObject>()];
        // AppKit checks for the stop only after it has handled an event.
        let event: *mut AnyObject = msg_send![class!(NSEvent),
            otherEventWithType: NSEventType::ApplicationDefined,
            location: NSPoint::ZERO,
            modifierFlags: NSEventModifierFlags::empty(),
            timestamp: 0f64,
            windowNumber: 0isize,
            context: ptr::null_mut::<AnyObject>(),
            subtype: 0i16,
            data1: 0isize,
            data2: 0isize
        ];
        if !event.is_null() {
            let _: () = msg_send![app, postEvent: event, atStart: Bool::YES];
        }
    }
}

extern "C-unwind" fn on_keyboard_layout_change(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let Some(platform) = (unsafe { try_mac_platform(this) }) else {
        return;
    };
    let callbacks = platform.callbacks();
    callbacks.keyboard_layout_change.with(|callback| callback());
}

extern "C-unwind" fn on_screen_parameters_change(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    // Defer to the next run loop iteration to avoid re-entrant borrows of the App RefCell,
    // as NSNotificationCenter delivers this notification synchronously and it may fire while
    // the App is already borrowed (same pattern as quit() above).
    unsafe {
        if try_mac_platform(this).is_some() {
            defer_to_main_with_delegate(this, dispatch_screen_parameters_change);
        }
    }

    extern "C" fn dispatch_screen_parameters_change(context: *mut c_void) {
        unsafe {
            run_deferred_platform_callback(context, |platform| {
                platform
                    .callbacks()
                    .displays_changed
                    .with(|callback| callback());
            });
        }
    }
}

// Deferred to the main queue like the wake and thermal notifications. The
// machine keeps running the main run loop for well over a frame after the
// observers return, so the block runs before it suspends.
extern "C-unwind" fn on_system_sleep(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        if try_mac_platform(this).is_some() {
            defer_to_main_with_delegate(this, dispatch_system_sleep);
        }
    }

    extern "C" fn dispatch_system_sleep(context: *mut c_void) {
        unsafe {
            run_deferred_platform_callback(context, |platform| {
                platform
                    .callbacks()
                    .system_sleep
                    .with(|callback| callback());
            });
        }
    }
}

extern "C-unwind" fn on_system_wake(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    unsafe {
        if try_mac_platform(this).is_some() {
            defer_to_main_with_delegate(this, dispatch_system_wake);
        }
    }

    extern "C" fn dispatch_system_wake(context: *mut c_void) {
        unsafe {
            run_deferred_platform_callback(context, |platform| {
                platform.callbacks().system_wake.with(|callback| callback());
            });
        }
    }
}

extern "C-unwind" fn open_urls(this: &AnyObject, _: Sel, _: *mut AnyObject, urls: *mut AnyObject) {
    let Some(platform) = (unsafe { try_mac_platform(this) }) else {
        return;
    };
    let urls = unsafe {
        urls.cast::<NSArray<NSURL>>()
            .as_ref()
            .into_iter()
            .flat_map(|urls| urls.iter())
            .filter_map(|url| Some(url.absoluteString()?.to_string()))
            .collect::<Vec<_>>()
    };
    platform
        .callbacks()
        .open_urls
        .with(|callback| callback(urls));
}

extern "C-unwind" fn handle_menu_item(this: &AnyObject, _: Sel, sender: *mut AnyObject) {
    // SAFETY: AppKit sends the action with a live sender or with none.
    let sender = unsafe { sender.as_ref() };
    // Anything can send `copy:` and the like, not only menu items.
    let item = sender.and_then(|sender| sender.downcast_ref::<NSMenuItem>());
    let Some(item_action) = item.and_then(MenuItemAction::of) else {
        return;
    };
    let Some(platform) = (unsafe { try_mac_platform(this) }) else {
        return;
    };
    let action = &*item_action.ivars().action;
    let callbacks = platform.callbacks();
    callbacks.app_menu_action.with(|callback| callback(action));
}

extern "C-unwind" fn validate_menu_item(this: &AnyObject, _: Sel, item: *mut NSMenuItem) -> Bool {
    // SAFETY: AppKit validates a live menu item on our registered delegate.
    let Some(item) = (unsafe { item.as_ref() }) else {
        return Bool::NO;
    };
    let Some(item_action) = MenuItemAction::of(item) else {
        return Bool::NO;
    };
    let MenuItemIvars { action, disabled } = item_action.ivars();
    let Some(platform) = (unsafe { try_mac_platform(this) }) else {
        return Bool::NO;
    };
    let callbacks = platform.callbacks();
    let validate = &callbacks.validate_app_menu_command;
    let Some(state) = validate
        .with(|callback| callback(action.as_ref()))
        .flatten()
    else {
        return Bool::NO;
    };
    set_menu_shortcut(item, state.binding.as_ref());
    (!disabled && state.enabled).to_objc()
}

/// AppKit enables an item with a submenu on its own and ignores `setEnabled:`. Sending
/// it to the delegate without an action makes `validate_menu_item` disable it.
fn disable_submenu_item(item: &NSMenuItem) {
    // SAFETY: The delegate implements `handleGPUIMenuItem:`, and a nil target sends the
    // item's validation along the responder chain to it.
    unsafe {
        item.setAction(Some(sel!(handleGPUIMenuItem:)));
        item.setTarget(None);
    }
}

fn menu_key_equivalent(binding: Option<&KeyBinding>) -> (Retained<NSString>, NSEventModifierFlags) {
    let mut mask = NSEventModifierFlags::empty();
    // The mask below has no fn, so such a shortcut would claim the key without it.
    let key = if let Some([stroke]) = binding.map(KeyBinding::keystrokes)
        && !stroke.modifiers().function
    {
        let modifiers = stroke.modifiers();
        mask.set(NSEventModifierFlags::Command, modifiers.platform);
        mask.set(NSEventModifierFlags::Control, modifiers.control);
        mask.set(NSEventModifierFlags::Option, modifiers.alt);
        mask.set(NSEventModifierFlags::Shift, modifiers.shift);
        NSString::from_str(&key_to_menu_equivalent(stroke.key()))
    } else {
        NSString::from_str("")
    };
    (key, mask)
}

fn set_menu_shortcut(item: &NSMenuItem, binding: Option<&KeyBinding>) {
    let (key, mask) = menu_key_equivalent(binding);
    if item.keyEquivalent() != key || item.keyEquivalentModifierMask() != mask {
        item.setKeyEquivalent(&key);
        item.setKeyEquivalentModifierMask(mask);
    }
}

extern "C-unwind" fn menu_will_open(this: &AnyObject, _: Sel, _: *mut AnyObject) {
    let Some(platform) = (unsafe { try_mac_platform(this) }) else {
        return;
    };
    let callbacks = platform.callbacks();
    callbacks.will_open_app_menu.with(|callback| callback());
}

fn autorelease_dock_menu(menu: Option<Retained<NSMenu>>) -> *mut AnyObject {
    menu.map_or(ptr::null_mut(), |menu| {
        Retained::autorelease_return(menu).cast::<AnyObject>()
    })
}

extern "C-unwind" fn handle_dock_menu(
    this: &AnyObject,
    _: Sel,
    _: *mut AnyObject,
) -> *mut AnyObject {
    let Some(platform) = (unsafe { try_mac_platform(this) }) else {
        return ptr::null_mut();
    };
    let menu = platform.0.lock().dock_menu.clone();
    autorelease_dock_menu(menu)
}

unsafe fn ns_url_to_path(url: *mut AnyObject) -> Result<PathBuf> {
    let path: *const c_char = unsafe { msg_send![url, fileSystemRepresentation] };
    anyhow::ensure!(!path.is_null(), "url is not a file path: {}", unsafe {
        let string: *mut NSString = msg_send![url, absoluteString];
        let string = string.as_ref().map_or(c"".as_ptr(), NSString::UTF8String);
        let string = if string.is_null() {
            c""
        } else {
            CStr::from_ptr(string)
        };
        string.to_string_lossy()
    });
    Ok(PathBuf::from(OsStr::from_bytes(unsafe {
        CStr::from_ptr(path).to_bytes()
    })))
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    pub(super) fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut AnyObject;
    pub(super) fn TISCopyCurrentKeyboardInputSource() -> *mut AnyObject;
    pub(super) fn TISGetInputSourceProperty(
        inputSource: *mut AnyObject,
        propertyKey: *const c_void,
    ) -> *mut AnyObject;

    pub(super) fn UCKeyTranslate(
        keyLayoutPtr: *const ::std::os::raw::c_void,
        virtualKeyCode: u16,
        keyAction: u16,
        modifierKeyState: u32,
        keyboardType: u32,
        keyTranslateOptions: u32,
        deadKeyState: *mut u32,
        maxStringLength: usize,
        actualStringLength: *mut usize,
        unicodeString: *mut u16,
    ) -> u32;
    pub(super) fn LMGetKbdType() -> u16;
    pub(super) static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    pub(super) static kTISPropertyInputSourceID: CFStringRef;
    pub(super) static kTISPropertyLocalizedName: CFStringRef;
    pub(super) static kTISPropertyInputSourceIsASCIICapable: CFStringRef;
    pub(super) static kTISPropertyInputSourceType: CFStringRef;
    pub(super) static kTISTypeKeyboardInputMode: CFStringRef;
}

#[cfg(test)]
mod menu_action_tests {
    #[test]
    fn menu_shortcuts_with_fn_do_not_claim_the_plain_key() {
        use super::menu_key_equivalent;
        use gpui::KeyBinding;
        use objc2_app_kit::NSEventModifierFlags;

        let equivalent = |keystroke| {
            let binding = KeyBinding::new(keystroke, gpui::NoAction, None);
            let (key, mask) = menu_key_equivalent(Some(&binding));
            (key.to_string(), mask)
        };

        assert_eq!(
            equivalent("cmd-f"),
            ("f".to_owned(), NSEventModifierFlags::Command)
        );
        assert_eq!(
            equivalent("fn-f"),
            (String::new(), NSEventModifierFlags::empty())
        );
    }
}

#[cfg(test)]
mod save_panel_tests {
    use super::has_added_extension;
    use std::path::Path;

    #[test]
    fn only_extensions_added_by_macos_are_removed() {
        for (name, expected) in [
            ("a.sql.s", true),
            ("a.txtx.txt", true),
            ("a.sql", false),
            ("a.tar.gz", false),
            ("v1.0.0", false),
            ("notes 1.12.1", false),
            ("photo.jpg.jpg", false),
            ("foo.html.haml.h", true),
            ("backup.v2.tar.gz", false),
            ("1.2.10.1", false),
            ("a.b.sql.", false),
        ] {
            let path = Path::new("/tmp").join(name);
            assert_eq!(has_added_extension(&path), expected, "{name}");
        }
    }
}

#[cfg(test)]
mod delegate_lifecycle_tests {
    use super::*;
    use objc2::rc::autoreleasepool;

    #[test]
    fn delegate_callbacks_ignore_cleared_platform_ivar() {
        autoreleasepool(|_| unsafe {
            let delegate: Retained<AnyObject> = msg_send![APP_DELEGATE_CLASS, new];
            mac_platform_ivar(&delegate)
                .load_ptr::<*mut c_void>(&delegate)
                .write(ptr::null_mut());

            assert_eq!(
                should_handle_reopen(
                    &delegate,
                    sel!(applicationShouldHandleReopen:hasVisibleWindows:),
                    ptr::null_mut(),
                    Bool::NO
                ),
                Bool::YES
            );
            on_keyboard_layout_change(&delegate, sel!(onKeyboardLayoutChange:), ptr::null_mut());
            on_screen_parameters_change(
                &delegate,
                sel!(onScreenParametersChange:),
                ptr::null_mut(),
            );
            on_system_sleep(&delegate, sel!(onSystemSleep:), ptr::null_mut());
            on_system_wake(&delegate, sel!(onSystemWake:), ptr::null_mut());
            open_urls(
                &delegate,
                sel!(application:openURLs:),
                ptr::null_mut(),
                ptr::null_mut(),
            );
            handle_menu_item(&delegate, sel!(handleGPUIMenuItem:), ptr::null_mut());
            assert_eq!(
                validate_menu_item(&delegate, sel!(validateMenuItem:), ptr::null_mut()),
                Bool::NO
            );
            menu_will_open(&delegate, sel!(menuWillOpen:), ptr::null_mut());
            assert!(
                handle_dock_menu(&delegate, sel!(applicationDockMenu:), ptr::null_mut()).is_null()
            );

            // Simulate a deferred callback running after `run()` cleared the ivar.
            let raw = Retained::into_raw(delegate.retain()).cast::<c_void>();
            let mut ran = false;
            run_deferred_platform_callback(raw, |_| {
                ran = true;
            });
            assert!(!ran);
        });
    }

    #[test]
    fn dock_menu_return_stays_alive_when_replaced_within_autorelease_pool() {
        let mut alive_in_pool = false;
        let menu_ptr = autoreleasepool(|_| unsafe {
            let menu: Retained<NSMenu> = msg_send![class!(NSMenu), new];
            let returned = autorelease_dock_menu(Some(menu.clone()));
            drop(menu);

            // The autorelease pool still owns a reference even after `dock_menu` drops its copy.
            let count_in_pool: usize = msg_send![returned, retainCount];
            alive_in_pool = count_in_pool >= 1;
            returned
        });
        assert!(alive_in_pool);
        assert!(!menu_ptr.is_null());
        assert!(autorelease_dock_menu(None).is_null());
    }
}

#[cfg(test)]
mod restart_tests {
    use super::restart_command;
    use anyhow::Result;
    use gpui_util::new_std_command;
    use std::{
        env, fs,
        os::unix::fs::PermissionsExt as _,
        thread,
        time::{Duration, Instant},
    };

    /// A process that has quit stays in the process table until its parent waits for it.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "`async_process` would reap the child, which this test must not do"
    )]
    fn the_app_restarts_before_its_parent_waits_for_it() -> Result<()> {
        let directory = env::temp_dir().join(format!("gpui-restart-{}", std::process::id()));
        fs::create_dir_all(&directory)?;
        let open = directory.join("open");
        fs::write(
            &open,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.arguments\"\n",
        )?;
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755))?;

        let mut app = new_std_command("/usr/bin/true").spawn()?;
        let pid = app.id().to_string();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = new_std_command("/bin/ps")
                .args(["-o", "stat=", "-p", &pid])
                .output()?;
            if status.stdout.starts_with(b"Z") {
                break;
            }
            assert!(Instant::now() < deadline, "the app did not quit");
            thread::sleep(Duration::from_millis(10));
        }

        let app_path = directory.join("Some App.app");
        let mut restart = restart_command(app.id(), &app_path, &["two words".into()])
            .env("PATH", format!("{}:/usr/bin:/bin", directory.display()))
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while restart.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                restart.kill()?;
                restart.wait()?;
                panic!("still waiting for the app");
            }
            thread::sleep(Duration::from_millis(10));
        }
        app.wait()?;

        let arguments = fs::read_to_string(directory.join("open.arguments"))?;
        let expected = format!("-n\n{}\n--args\ntwo words\n", app_path.display());
        assert_eq!(arguments, expected);
        fs::remove_dir_all(directory)?;
        Ok(())
    }
}

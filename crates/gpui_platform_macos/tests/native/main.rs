cfg_select! {
    target_os = "macos" => {
        use gpui_macros::platform_test as test;
        use runner::NativeTest;
        mod accessibility;
        mod driver;
        mod file_drop;
        mod macos;
        mod menu;
        mod input;
        mod placement;
        #[path = "../../../gpui_platform/tests/native/runner.rs"]
        mod runner;
        #[path = "../../../gpui_platform/tests/desktop/mod.rs"]
        mod desktop;
        mod quick_look;

        fn application() -> gpui::Application {
            let platform = gpui_platform_macos::MacPlatform::new(false);
            gpui::Application::with_platform(std::rc::Rc::new(platform))
        }

        #[test]
        async fn save_panel_rejects_invalid_paths_before_opening(cx: &mut gpui::AsyncApp) {
            for (directory, name) in [("/tmp/a\0b", None), ("/tmp", Some("a\0b"))] {
                let mut reply = cx.update(|cx| {
                    cx.prompt_for_new_path(std::path::Path::new(directory), name)
                });
                assert!(
                    matches!(reply.try_recv(), Ok(Some(Err(_)))),
                    "{directory:?} {name:?}"
                );
            }
        }

        fn main() {
            runner::run();
        }
    }
    _ => { fn main() {} }
}

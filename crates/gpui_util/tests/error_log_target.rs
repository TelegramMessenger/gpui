use gpui_util::ResultExt as _;
use log::{Log, Metadata, Record};
use std::sync::Mutex;

static TARGETS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct TestLogger;

impl Log for TestLogger {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        TARGETS.lock().unwrap().push(record.target().to_owned());
    }

    fn flush(&self) {}
}

#[test]
fn errors_logged_outside_a_crates_source_folder_have_a_target() {
    log::set_logger(&TestLogger).unwrap();

    Err::<(), _>("failed").log_err();

    assert_eq!(*TARGETS.lock().unwrap(), ["gpui_util"]);
}

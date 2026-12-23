#[cfg(target_family = "wasm")]
use log::Level;
use log::{LevelFilter, Log, Metadata, Record};

const DEFAULT_MAX_LEVEL: LevelFilter = if cfg!(debug_assertions) {
    LevelFilter::Debug
} else {
    LevelFilter::Info
};

struct ConsoleLogger;

impl Log for ConsoleLogger {
    fn enabled(&self, _metadata: &Metadata) -> bool {
        true
    }

    #[cfg(target_family = "wasm")]
    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }

        let message = format!(
            "[{}] {}: {}",
            record.level(),
            record.target(),
            record.args()
        );
        let js_string = wasm_bindgen::JsValue::from_str(&message);

        match record.level() {
            Level::Error => web_sys::console::error_1(&js_string),
            Level::Warn => web_sys::console::warn_1(&js_string),
            Level::Info => web_sys::console::info_1(&js_string),
            Level::Debug | Level::Trace => web_sys::console::log_1(&js_string),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn log(&self, _record: &Record) {}

    fn flush(&self) {}
}

#[cfg_attr(not(target_family = "wasm"), allow(unreachable_pub))]
pub fn init_logging() {
    // Without this hook, panics abort with an opaque "unreachable executed"
    // in the browser console instead of a message and backtrace.
    #[cfg(target_family = "wasm")]
    console_error_panic_hook::set_once();

    if log::set_logger(&ConsoleLogger).is_ok() {
        log::set_max_level(DEFAULT_MAX_LEVEL);
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    #[test]
    fn init_logging_preserves_existing_max_level() {
        log::set_max_level(LevelFilter::Off);
        init_logging();
        assert_eq!(log::max_level(), DEFAULT_MAX_LEVEL);

        for override_level in [LevelFilter::Warn, LevelFilter::Off, LevelFilter::Trace] {
            log::set_max_level(override_level);
            init_logging();
            assert_eq!(
                log::max_level(),
                override_level,
                "repeat init_logging must not overwrite max_level={override_level}"
            );
        }
    }
}

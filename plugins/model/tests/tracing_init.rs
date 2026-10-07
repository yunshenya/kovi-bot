//! Plugin logging prelude vs an already-installed `log` logger (Kovi).
//!
//! Production mounts this plugin after Kovi's `logger` feature has called
//! `log::set_logger`. `SubscriberInitExt::init` / `LogTracer::init` then panic
//! with `SetLoggerError`. This binary is a separate process so `set_logger`
//! cannot collide with other tests.

use std::sync::Mutex;

struct CaptureLogger {
    lines: Mutex<Vec<String>>,
}

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.lines
                .lock()
                .expect("logger mutex")
                .push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

static LOGGER: CaptureLogger = CaptureLogger {
    lines: Mutex::new(Vec::new()),
};

#[test]
fn plugin_tracing_init_survives_an_existing_log_logger() {
    log::set_logger(&LOGGER).expect("install simulated Kovi logger");
    log::set_max_level(log::LevelFilter::Info);

    // Plugin main calls this first. Twice covers reload / double-init.
    model::boot_plugin_logging();
    model::boot_plugin_logging();
    model::initialize_tracing();

    tracing::info!("yunxi-tracing-init-probe");

    let lines = LOGGER.lines.lock().expect("logger mutex");
    let hits = lines
        .iter()
        .filter(|line| line.contains("yunxi-tracing-init-probe"))
        .count();
    assert_eq!(
        hits, 1,
        "tracing::info! should reach the log logger once, got {lines:?}"
    );
}

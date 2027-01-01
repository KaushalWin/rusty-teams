//! Keeps what the tests of this crate log, to check that no secret is in it.

use std::sync::{Mutex, MutexGuard};

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn lines() -> MutexGuard<'static, Vec<String>> {
    LINES.lock().unwrap_or_else(|error| error.into_inner())
}

struct Keep;

impl log::Log for Keep {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        lines().push(record.args().to_string());
    }

    fn flush(&self) {}
}

pub(crate) fn watch() {
    if log::set_logger(&Keep).is_ok() {
        // As much as the app lets through. Below that the websocket crate writes whole frames.
        log::set_max_level(log::LevelFilter::Debug);
    }
}

pub(crate) fn assert_without(secrets: &[&str]) {
    const PROOF: &str = "the log is watched";
    log::info!("{PROOF}");
    let lines = lines().clone();
    assert!(lines.iter().any(|line| line == PROOF));
    for secret in secrets {
        let found = lines.iter().find(|line| line.contains(secret));
        assert!(found.is_none(), "{secret} in the log: {found:?}");
    }
}

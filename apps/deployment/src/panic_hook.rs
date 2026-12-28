//! The process panic hook shared by the server and the worker.
//!
//! Release builds unwind (`panic = "unwind"` in the workspace profile), so a
//! panic in plugin code reaches the engine's `catch_unwind` and `JoinError`
//! boundaries and fails one node instead of the whole process. The default
//! hook would still print the panic payload to stderr before that, and a
//! payload may hold credential material: this hook replaces it, counts the
//! panic and logs where it happened, never what it said.

use std::{
    backtrace::{Backtrace, BacktraceStatus},
    panic::PanicHookInfo,
};

use nebula_metrics::{Counter, MetricsError, MetricsRegistry, naming::NEBULA_PROCESS_PANICS_TOTAL};

/// Replaces the process panic hook with one that increments
/// [`NEBULA_PROCESS_PANICS_TOTAL`] in `metrics` and logs the panic's thread,
/// location and, when `RUST_BACKTRACE` asks for one, its backtrace, without
/// the payload.
///
/// Call it once, after the tracing subscriber is installed. A later call
/// replaces the earlier hook.
///
/// # Errors
///
/// Returns the registry's error when the counter cannot be registered; the
/// previous hook then stays in place.
pub fn install_panic_hook(metrics: &MetricsRegistry) -> Result<(), MetricsError> {
    let panics = metrics.counter(NEBULA_PROCESS_PANICS_TOTAL)?;
    std::panic::set_hook(Box::new(move |info| report_panic(&panics, info)));
    Ok(())
}

fn report_panic(panics: &Counter, info: &PanicHookInfo<'_>) {
    panics.inc();
    let thread = std::thread::current();
    let thread = thread.name().unwrap_or("<unnamed>");
    let location = info.location().map_or_else(
        || "<unknown>".to_owned(),
        |location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        },
    );
    let backtrace = Backtrace::capture();
    if backtrace.status() == BacktraceStatus::Captured {
        tracing::error!(
            target: "nebula::panic",
            thread,
            location,
            %backtrace,
            "panic; its message is withheld because it may contain secrets"
        );
    } else {
        tracing::error!(
            target: "nebula::panic",
            thread,
            location,
            "panic; its message is withheld because it may contain secrets"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{Arc, Mutex, PoisonError},
    };

    use nebula_metrics::{MetricsRegistry, naming::NEBULA_PROCESS_PANICS_TOTAL};
    use tracing_subscriber::fmt::MakeWriter;

    use super::install_panic_hook;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Captured {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn a_panic_is_counted_and_logged_without_its_payload() {
        let metrics = MetricsRegistry::new();
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        let previous = std::panic::take_hook();
        tracing::subscriber::with_default(subscriber, || {
            install_panic_hook(&metrics).expect("the counter registers");
            let outcome = std::panic::catch_unwind(|| {
                std::panic::panic_any("secret-canary".to_owned());
            });
            assert!(outcome.is_err(), "the closure panicked");
        });
        std::panic::set_hook(previous);

        let counted = metrics
            .counter(NEBULA_PROCESS_PANICS_TOTAL)
            .expect("the counter exists")
            .get();
        assert_eq!(counted, 1);
        let log = String::from_utf8(captured.0.lock().expect("log").clone()).expect("UTF-8 log");
        assert!(log.contains("panic_hook.rs"), "names the location: {log}");
        assert!(
            !log.contains("secret-canary"),
            "withholds the payload: {log}"
        );
    }
    /// The engine's panic boundaries only hold when release builds unwind;
    /// `panic = "abort"` would turn one plugin panic into a process crash.
    #[test]
    fn release_builds_unwind() {
        let manifest =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml"))
                .expect("the workspace manifest is readable");
        let manifest: toml::Table = manifest.parse().expect("the workspace manifest parses");
        let release = &manifest["profile"]["release"];
        assert_eq!(
            release.get("panic").and_then(toml::Value::as_str),
            Some("unwind")
        );
    }
}

//! Shared helpers for unit tests, used from multiple modules' `#[cfg(test)]`
//! sections. This file only compiles under `#[cfg(test)]` (see the `mod`
//! declaration in `main.rs`), so it never ships in a release binary.

use std::future::Future;
use std::io::Write;
use std::sync::{Arc, Mutex};

use longbridge::httpclient::HttpClientError;

use crate::error::LogSafe;

/// A `Write` sink a `tracing_subscriber::fmt` layer can write into, whose
/// contents a test can then read back and assert on.
#[derive(Clone, Default)]
pub(crate) struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    pub(crate) fn contents(&self) -> String {
        String::from_utf8(self.0.lock().expect("buffer poisoned").clone())
            .expect("log output is not utf-8")
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("buffer poisoned").write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serializes every test that captures `tracing` output by installing a
/// thread-local subscriber and calling `tracing::callsite::rebuild_interest_cache()`.
///
/// That interest cache is process-global: `rebuild_interest_cache()` recomputes
/// every callsite's interest against the rebuilding thread's current subscriber
/// and writes it to the shared cache. Two such tests running concurrently (the
/// default under `cargo test`) therefore race — one can recompute a callsite the
/// other is about to assert on, cache it as disabled, and silently swallow the
/// event. The symptom is a log-capture test that passes alone but fails
/// intermittently in the full suite.
///
/// Every capturing test across modules (`tools`, `auth`) takes this single lock,
/// so at most one manipulates the global cache at a time. A `tokio::sync::Mutex`
/// so it can be held across `.await` in the `#[tokio::test]` sites without
/// tripping `clippy::await_holding_lock`.
pub(crate) static LOG_CAPTURE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Runs the future `make` returns with a capturing `tracing` subscriber
/// installed on this thread (holding [`LOG_CAPTURE_LOCK`]) and returns its
/// output and the log.
///
/// `make` is run once beforehand with no subscriber, so every callsite the
/// code reaches is already registered. That greatly narrows a race in which
/// another test's thread, registering one of them concurrently, stores an
/// interest computed before this subscriber existed (after
/// `rebuild_interest_cache` below) and drops the events this test asserts
/// on; a thread already mid-registration when the warm-up runs can still do
/// so.
///
/// So the code runs twice: keep `make` free of side effects that a second
/// run would break. Only events emitted on the current thread are captured,
/// so use it from the default current-thread `#[tokio::test]` and don't
/// spawn work onto other threads.
pub(crate) async fn capture_logs<M, F>(make: M) -> (F::Output, String)
where
    M: Fn() -> F,
    F: Future,
{
    let _lock = LOG_CAPTURE_LOCK.lock().await;
    make().await;
    let buffer = SharedBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .without_time()
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    let output = make().await;
    (output, buffer.contents())
}

/// Marker carried by [`upstream_error_with_body`]'s response body.
pub(crate) const UPSTREAM_BODY_MARKER: &str = "UPSTREAM-BODY-7f3a";

/// An SDK error whose `Display` embeds a raw upstream response body.
pub(crate) fn upstream_error_with_body() -> HttpClientError {
    HttpClientError::UnexpectedHttpResponse {
        status: reqwest::StatusCode::BAD_GATEWAY,
        trace_id: "trace-log".to_string(),
        headers: Box::new(reqwest::header::HeaderMap::new()),
        body: format!("<html>{UPSTREAM_BODY_MARKER}</html>"),
    }
}

/// Lets tests stand in plain strings for upstream errors.
impl LogSafe for String {
    fn log_safe(&self) -> String {
        self.clone()
    }
}

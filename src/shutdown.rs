use std::future::pending;
use std::io;
use std::pin::pin;

use futures_util::future::select;

/// Waits until the process is asked to end: by Ctrl-C or, on Unix, by SIGTERM, which Aspire and
/// container orchestrators send.
///
/// For `with_graceful_shutdown` of `axum::serve`. Without it a signal ends the process at once, and
/// the last telemetry is lost. Once this has been awaited the signals no longer end the process on
/// their own, also not a second one.
///
/// # Panics
///
/// Panics outside a `tokio` runtime with I/O enabled.
pub async fn shutdown_signal() {
    let interrupt = pin!(received(tokio::signal::ctrl_c()));
    let terminate = pin!(received(terminate()));
    select(interrupt, terminate).await;
}

/// A signal that cannot be listened for must not end the application.
async fn received(signal: impl Future<Output = io::Result<()>>) {
    if let Err(error) = signal.await {
        tracing::error!(%error, "cannot listen for a shutdown signal");
        pending().await
    }
}

#[cfg(unix)]
async fn terminate() -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    signal(SignalKind::terminate())?.recv().await;
    Ok(())
}

#[cfg(not(unix))]
async fn terminate() -> io::Result<()> {
    pending().await
}

//! From one side to the other: decisions without I/O, and the loops that carry them out.

pub mod answers;
pub mod bridge;
pub mod fair;
pub mod gate;
pub mod intake;
pub mod submit;

/// Never comes for `None`.
pub(crate) async fn at(time: Option<std::time::Instant>) {
    match time {
        Some(time) => tokio::time::sleep_until(time.into()).await,
        None => std::future::pending().await,
    }
}

/// `None` once `stop` is true or has no sender; the work is then dropped.
pub(crate) async fn unless<T>(stop: &mut tokio::sync::watch::Receiver<bool>, work: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        _ = stop.wait_for(|stop| *stop) => None,
        done = work => Some(done),
    }
}

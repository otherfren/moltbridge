//! From one side to the other: decisions without I/O, and the loops that carry them out.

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

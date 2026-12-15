//! Helpers shared by the long-running services.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_channel::Receiver;

/// A time-based seed for [`crate::backoff::Backoff`].
pub(crate) fn seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0)
}

/// Waits for the whole `duration` and drops any command that arrives
/// meanwhile.
///
/// A service that is reconnecting cannot act on commands, and a command must
/// not cut the backoff short. Returns true when the
/// command channel closed, which means the shell is shutting down.
pub(crate) async fn wait_or_closed<C>(commands: &Receiver<C>, duration: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            result = commands.recv() => match result {
                Ok(_) => tracing::debug!("dropping a command while the service reconnects"),
                Err(_) => return true,
            },
        }
    }
}

/// Cancels a task and waits for it to stop, so its resources are released
/// before the service returns.
///
/// A handle whose output was already taken by `select!` must not be polled
/// again, so a finished task is skipped.
pub(crate) async fn stop_task<T>(task: &mut tokio::task::JoinHandle<T>) {
    if task.is_finished() {
        return;
    }
    task.abort();
    let _ = task.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_does_not_cut_the_wait_short() {
        let (sender, receiver) = async_channel::unbounded();
        sender.send(()).await.unwrap();
        sender.send(()).await.unwrap();

        let started = std::time::Instant::now();
        assert!(!wait_or_closed(&receiver, Duration::from_millis(50)).await);
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(receiver.is_empty());
    }

    #[tokio::test]
    async fn a_closed_channel_ends_the_wait() {
        let (sender, receiver) = async_channel::unbounded::<()>();
        drop(sender);
        assert!(wait_or_closed(&receiver, Duration::from_secs(60)).await);
    }
}

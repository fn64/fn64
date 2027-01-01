use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub(crate) enum CallbackError {
    #[error(transparent)]
    Poll(#[from] wgpu::PollError),
    #[error("GPU callback timed out")]
    Timeout,
    #[error("GPU callback disconnected")]
    Disconnected,
}

pub(crate) fn poll_until<T>(
    receiver: Receiver<T>,
    timeout: Duration,
    mut poll: impl FnMut(wgpu::PollType) -> Result<wgpu::PollStatus, wgpu::PollError>,
) -> Result<T, CallbackError> {
    let start = Instant::now();
    loop {
        // wgpu-core 30 holds the device snatch read lock throughout a Wait.
        // Present needs the write lock, so sleep only after Poll returns.
        poll(wgpu::PollType::Poll)?;
        let remaining = timeout.saturating_sub(start.elapsed());
        match receiver.recv_timeout(remaining.min(Duration::from_micros(250))) {
            Ok(result) => return Ok(result),
            Err(RecvTimeoutError::Disconnected) => return Err(CallbackError::Disconnected),
            Err(RecvTimeoutError::Timeout) if start.elapsed() >= timeout => {
                return Err(CallbackError::Timeout);
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn retirement_polls_without_waiting_for_the_device_or_queue_idle() {
        let (send, done) = mpsc::sync_channel(1);
        let mut polls = 0;
        poll_until(done, Duration::from_secs(3), |mode| {
            assert!(matches!(mode, wgpu::PollType::Poll));
            polls += 1;
            if polls == 2 {
                send.try_send(()).unwrap();
            }
            Ok(wgpu::PollStatus::Poll)
        })
        .unwrap();
        assert_eq!(polls, 2);
    }

    #[test]
    fn retirement_requires_the_callback_even_if_the_queue_is_empty() {
        let (_send, done) = mpsc::sync_channel::<()>(1);
        let result = poll_until(done, Duration::from_millis(2), |mode| {
            assert!(matches!(mode, wgpu::PollType::Poll));
            Ok(wgpu::PollStatus::QueueEmpty)
        });
        assert!(matches!(result, Err(CallbackError::Timeout)));
    }
}

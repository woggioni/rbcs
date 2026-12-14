//! Connection activity tracking and idle timeouts.
//!
//! [`MonitoredIo`] wraps a connection and records the last read and write
//! times; a watchdog task can then close connections that have been idle for
//! longer than the configured timeouts, mirroring Netty's `IdleStateHandler`.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use pin_project_lite::pin_project;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Tracks the instant of the last successful read and write.
#[derive(Debug)]
pub struct Activity {
    start: Instant,
    last_read_millis: AtomicU64,
    last_write_millis: AtomicU64,
}

impl Activity {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            last_read_millis: AtomicU64::new(0),
            last_write_millis: AtomicU64::new(0),
        }
    }

    fn now_millis(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub fn record_read(&self) {
        self.last_read_millis
            .store(self.now_millis(), Ordering::Relaxed);
    }

    pub fn record_write(&self) {
        self.last_write_millis
            .store(self.now_millis(), Ordering::Relaxed);
    }

    pub fn read_idle(&self) -> Duration {
        let now = self.now_millis();
        Duration::from_millis(now.saturating_sub(self.last_read_millis.load(Ordering::Relaxed)))
    }

    pub fn write_idle(&self) -> Duration {
        let now = self.now_millis();
        Duration::from_millis(now.saturating_sub(self.last_write_millis.load(Ordering::Relaxed)))
    }

    /// Time since the most recent read or write.
    pub fn all_idle(&self) -> Duration {
        let now = self.now_millis();
        let last = self
            .last_read_millis
            .load(Ordering::Relaxed)
            .max(self.last_write_millis.load(Ordering::Relaxed));
        Duration::from_millis(now.saturating_sub(last))
    }
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

pin_project! {
    /// Wraps an I/O object and records read/write activity.
    pub struct MonitoredIo<S> {
        #[pin]
        inner: S,
        activity: Arc<Activity>,
    }
}

impl<S> MonitoredIo<S> {
    pub fn new(inner: S, activity: Arc<Activity>) -> Self {
        Self { inner, activity }
    }
}

impl<S: AsyncRead> AsyncRead for MonitoredIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.project();
        let result = this.inner.poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && !buf.filled().is_empty() {
            this.activity.record_read();
        }
        result
    }
}

impl<S: AsyncWrite> AsyncWrite for MonitoredIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.project();
        let result = this.inner.poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = &result
            && *written > 0
        {
            this.activity.record_write();
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.project().inner.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.project().inner.poll_shutdown(cx)
    }
}

/// Timeouts applied to a connection; zero means disabled.
#[derive(Clone, Copy, Debug)]
pub struct IdleTimeouts {
    pub read: Duration,
    pub write: Duration,
    pub all: Duration,
}

impl IdleTimeouts {
    pub fn is_enabled(&self) -> bool {
        !self.read.is_zero() || !self.write.is_zero() || !self.all.is_zero()
    }

    /// How often the watchdog should evaluate the timeouts.
    fn check_interval(&self) -> Duration {
        let mut smallest = Duration::MAX;
        for timeout in [self.read, self.write, self.all] {
            if !timeout.is_zero() {
                smallest = smallest.min(timeout);
            }
        }
        (smallest / 2).clamp(Duration::from_millis(100), Duration::from_secs(5))
    }
}

/// Future that completes when the connection exceeded one of its timeouts.
pub async fn idle_watchdog(activity: Arc<Activity>, timeouts: IdleTimeouts) {
    let interval = timeouts.check_interval();
    loop {
        tokio::time::sleep(interval).await;
        if !timeouts.read.is_zero() && activity.read_idle() > timeouts.read {
            return;
        }
        if !timeouts.write.is_zero() && activity.write_idle() > timeouts.write {
            return;
        }
        if !timeouts.all.is_zero() && activity.all_idle() > timeouts.all {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_defaults_to_start() {
        let activity = Activity::new();
        assert!(activity.read_idle() < Duration::from_millis(50));
        assert!(activity.all_idle() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn watchdog_fires_after_timeout() {
        let activity = Arc::new(Activity::new());
        let timeouts = IdleTimeouts {
            read: Duration::from_millis(50),
            write: Duration::ZERO,
            all: Duration::ZERO,
        };
        tokio::time::timeout(
            Duration::from_secs(2),
            idle_watchdog(Arc::clone(&activity), timeouts),
        )
        .await
        .expect("watchdog should fire");
    }

    #[test]
    fn check_interval_is_bounded() {
        let timeouts = IdleTimeouts {
            read: Duration::from_secs(60),
            write: Duration::from_secs(60),
            all: Duration::from_secs(30),
        };
        assert_eq!(timeouts.check_interval(), Duration::from_secs(5));
        let timeouts = IdleTimeouts {
            read: Duration::from_millis(50),
            write: Duration::ZERO,
            all: Duration::ZERO,
        };
        assert_eq!(timeouts.check_interval(), Duration::from_millis(100));
    }
}

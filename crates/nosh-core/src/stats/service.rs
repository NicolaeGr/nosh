//! The system stats service.
//!
//! Samples `/proc/stat` and `/proc/meminfo` on a fixed interval. The first CPU
//! sample only establishes the counter baseline, so the CPU value stays `None`
//! until a second sample gives a delta; that second sample is taken after a
//! short delay instead of a full interval. The bar never shows a since-boot
//! average or a made-up 0%. A failed read leaves the last value in place and
//! logs once per failure streak. An update is sent only when a value changed.

use std::sync::Arc;
use std::time::Duration;

use async_channel::Receiver;

use crate::event::Emitter;
use crate::service::wait_or_closed;
use crate::stats::backend::StatsSourceRef;
use crate::stats::model::{cpu_percent, CpuTimes, SystemStats};
use crate::stats::proc::ProcStatsSource;
use crate::stats::SystemStatsEvent;
use std::convert::Infallible;

/// The sampling interval used by the Vala widget.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(3000);

/// The wait before the second CPU sample, which gives the first percentage.
const BASELINE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct SystemStatsServiceConfig {
    pub interval: Duration,
}

impl Default for SystemStatsServiceConfig {
    fn default() -> Self {
        Self {
            interval: DEFAULT_INTERVAL,
        }
    }
}

pub struct SystemStatsService {
    source: StatsSourceRef,
    config: SystemStatsServiceConfig,
}

impl SystemStatsService {
    pub fn from_env() -> Self {
        Self::from_env_with(SystemStatsServiceConfig::default())
    }

    pub fn from_env_with(config: SystemStatsServiceConfig) -> Self {
        Self::with_source(Arc::new(ProcStatsSource::new()), config)
    }

    pub fn with_source(source: StatsSourceRef, config: SystemStatsServiceConfig) -> Self {
        Self { source, config }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(
        self,
        commands: Receiver<Infallible>,
        events: impl Into<Emitter<SystemStatsEvent>>,
    ) {
        let events = events.into();
        let mut sampler = Sampler::new(self.source);

        loop {
            if let Some(stats) = sampler.sample().await {
                if events.send(SystemStatsEvent::Changed(stats)).await.is_err() {
                    return;
                }
            }

            let wait = if sampler.awaits_cpu_delta() {
                BASELINE_INTERVAL.min(self.config.interval)
            } else {
                self.config.interval
            };
            if wait_or_closed(&commands, wait).await {
                return;
            }
        }
    }
}

struct Sampler {
    source: StatsSourceRef,
    previous_cpu: Option<CpuTimes>,
    stats: SystemStats,
    cpu_failed: bool,
    memory_failed: bool,
}

impl Sampler {
    fn new(source: StatsSourceRef) -> Self {
        Self {
            source,
            previous_cpu: None,
            stats: SystemStats::default(),
            cpu_failed: false,
            memory_failed: false,
        }
    }

    /// True while the CPU has a baseline but no percentage yet.
    fn awaits_cpu_delta(&self) -> bool {
        self.previous_cpu.is_some() && self.stats.cpu_percent.is_none()
    }

    /// Reads both sources and returns the stats when a value changed.
    async fn sample(&mut self) -> Option<SystemStats> {
        let mut next = self.stats;

        match self.source.read_cpu().await {
            Ok(current) => {
                self.cpu_failed = false;
                if let Some(percent) = cpu_percent(self.previous_cpu, current) {
                    next.cpu_percent = Some(percent);
                }
                self.previous_cpu = Some(current);
            }
            Err(error) => {
                if !self.cpu_failed {
                    tracing::warn!(
                        backend = self.source.name(),
                        %error,
                        "a system stats CPU read failed"
                    );
                    self.cpu_failed = true;
                }
            }
        }

        match self.source.read_memory().await {
            Ok(info) => {
                self.memory_failed = false;
                next.mem_percent = Some(info.percent());
            }
            Err(error) => {
                if !self.memory_failed {
                    tracing::warn!(
                        backend = self.source.name(),
                        %error,
                        "a system stats memory read failed"
                    );
                    self.memory_failed = true;
                }
            }
        }

        if next == self.stats {
            return None;
        }
        self.stats = next;
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tokio::sync::Mutex;

    use super::*;
    use crate::error::StatsError;
    use crate::event::Event;
    use crate::stats::backend::StatsSource;
    use crate::stats::model::MemoryInfo;

    struct FakeSource {
        cpu: Mutex<Vec<CpuTimes>>,
        index: AtomicUsize,
        cpu_error: AtomicBool,
        memory: Mutex<Result<MemoryInfo, StatsError>>,
    }

    impl FakeSource {
        fn new(cpu: Vec<CpuTimes>, memory: MemoryInfo) -> Self {
            Self {
                cpu: Mutex::new(cpu),
                index: AtomicUsize::new(0),
                cpu_error: AtomicBool::new(false),
                memory: Mutex::new(Ok(memory)),
            }
        }

        fn failing() -> Self {
            Self {
                cpu: Mutex::new(Vec::new()),
                index: AtomicUsize::new(0),
                cpu_error: AtomicBool::new(false),
                memory: Mutex::new(Err(read_error())),
            }
        }

        async fn set_cpu(&self, readings: Vec<CpuTimes>) {
            self.index.store(0, Ordering::SeqCst);
            *self.cpu.lock().await = readings;
        }

        async fn set_memory(&self, memory: Result<MemoryInfo, StatsError>) {
            *self.memory.lock().await = memory;
        }

        fn set_cpu_error(&self, failed: bool) {
            self.cpu_error.store(failed, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl StatsSource for FakeSource {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn read_cpu(&self) -> Result<CpuTimes, StatsError> {
            if self.cpu_error.load(Ordering::SeqCst) {
                return Err(read_error());
            }

            let index = self.index.fetch_add(1, Ordering::SeqCst);
            let readings = self.cpu.lock().await;
            if readings.is_empty() {
                return Err(read_error());
            }
            Ok(readings[index.min(readings.len() - 1)])
        }

        async fn read_memory(&self) -> Result<MemoryInfo, StatsError> {
            self.memory.lock().await.clone()
        }
    }

    fn read_error() -> StatsError {
        StatsError::Read {
            path: "/proc/stat".to_string(),
            message: "test".to_string(),
        }
    }

    fn times(total: u64, idle: u64) -> CpuTimes {
        CpuTimes { total, idle }
    }

    fn memory(total: u64, available: u64) -> MemoryInfo {
        MemoryInfo {
            total_kib: total,
            available_kib: available,
        }
    }

    fn service(source: Arc<FakeSource>) -> SystemStatsService {
        service_at(source, Duration::from_millis(10))
    }

    fn service_at(source: Arc<FakeSource>, interval: Duration) -> SystemStatsService {
        SystemStatsService::with_source(source, SystemStatsServiceConfig { interval })
    }

    fn start(
        service: SystemStatsService,
    ) -> (
        async_channel::Sender<Infallible>,
        async_channel::Receiver<Event>,
    ) {
        let (commands, command_rx) = async_channel::unbounded();
        let (events, event_rx) = async_channel::unbounded();
        tokio::spawn(service.run(command_rx, events));
        (commands, event_rx)
    }

    async fn next_event(events: &async_channel::Receiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("no event arrived")
            .expect("the event channel closed")
    }

    async fn next_stats(events: &async_channel::Receiver<Event>) -> SystemStats {
        loop {
            match next_event(events).await {
                Event::SystemStats(SystemStatsEvent::Changed(stats)) => return stats,
                _ => continue,
            }
        }
    }

    /// Fails when a stats update arrives before the timeout. Other events, such
    /// as the startup snapshot, are ignored.
    async fn expect_no_stats(events: &async_channel::Receiver<Event>, duration: Duration) {
        let deadline = tokio::time::Instant::now() + duration;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return;
            }

            match tokio::time::timeout(remaining, events.recv()).await {
                Err(_) => return,
                Ok(Err(_)) => panic!("the event channel closed"),
                Ok(Ok(Event::SystemStats(_))) => {
                    panic!("a failed read must not emit a stats value")
                }
                Ok(Ok(_)) => continue,
            }
        }
    }

    #[tokio::test]
    async fn startup_shows_memory_and_no_cpu_value_yet() {
        let source = Arc::new(FakeSource::new(vec![times(100, 40)], memory(1000, 250)));
        let (_commands, events) = start(service(source));

        let stats = match next_event(&events).await {
            Event::SystemStats(SystemStatsEvent::Changed(stats)) => stats,
            other => panic!("expected a stats update, got {other:?}"),
        };
        assert_eq!(
            stats,
            SystemStats {
                cpu_percent: None,
                mem_percent: Some(75),
            }
        );
    }

    #[tokio::test]
    async fn the_next_sample_uses_cpu_counter_deltas() {
        let source = Arc::new(FakeSource::new(
            vec![times(100, 40), times(200, 60)],
            memory(1000, 250),
        ));
        let (_commands, events) = start(service(source));

        assert_eq!(next_stats(&events).await.cpu_percent, None);
        let stats = next_stats(&events).await;
        assert_eq!(stats.cpu_percent, Some(80));
        assert_eq!(stats.mem_percent, Some(75));
    }

    #[tokio::test]
    async fn the_first_cpu_value_comes_before_a_full_interval() {
        let source = Arc::new(FakeSource::new(
            vec![times(100, 40), times(200, 60)],
            memory(1000, 250),
        ));
        let (_commands, events) = start(service_at(source, Duration::from_secs(60)));

        assert_eq!(next_stats(&events).await.cpu_percent, None);
        assert_eq!(next_stats(&events).await.cpu_percent, Some(80));
    }

    #[tokio::test]
    async fn an_unchanged_sample_sends_nothing() {
        let source = Arc::new(FakeSource::new(
            vec![times(100, 40), times(200, 60), times(300, 80)],
            memory(1000, 250),
        ));
        let (_commands, events) = start(service(source));

        assert_eq!(next_stats(&events).await.cpu_percent, None);
        assert_eq!(next_stats(&events).await.cpu_percent, Some(80));
        expect_no_stats(&events, Duration::from_millis(60)).await;
    }

    #[tokio::test]
    async fn a_counter_reset_keeps_the_previous_percentage() {
        let source = Arc::new(FakeSource::new(
            vec![
                times(100, 40),
                times(200, 60),
                times(50, 20),
                times(150, 60),
            ],
            memory(1000, 250),
        ));
        let (_commands, events) = start(service(source));

        assert_eq!(next_stats(&events).await.cpu_percent, None);
        assert_eq!(next_stats(&events).await.cpu_percent, Some(80));
        // The reset sample keeps 80 and sends nothing; the next one gives 60.
        assert_eq!(next_stats(&events).await.cpu_percent, Some(60));
    }

    #[tokio::test]
    async fn a_read_failure_keeps_the_last_value_and_recovers() {
        let source = Arc::new(FakeSource::new(vec![times(100, 40)], memory(1000, 250)));
        let (_commands, events) = start(service_at(source.clone(), Duration::from_millis(100)));

        let first = next_stats(&events).await;
        assert_eq!(
            first,
            SystemStats {
                cpu_percent: None,
                mem_percent: Some(75),
            }
        );

        source.set_cpu_error(true);
        source.set_memory(Err(read_error())).await;
        expect_no_stats(&events, Duration::from_millis(60)).await;

        source.set_cpu_error(false);
        source.set_cpu(vec![times(200, 60)]).await;
        source.set_memory(Ok(memory(1000, 500))).await;

        let recovered = next_stats(&events).await;
        assert_eq!(recovered.cpu_percent, Some(80));
        assert_eq!(recovered.mem_percent, Some(50));
    }

    #[tokio::test]
    async fn an_unreadable_proc_tree_recovers() {
        let source = Arc::new(FakeSource::failing());
        let (commands, events) = start(service(source.clone()));

        tokio::time::sleep(Duration::from_millis(50)).await;
        expect_no_stats(&events, Duration::from_millis(20)).await;

        source.set_cpu(vec![times(100, 40)]).await;
        source.set_memory(Ok(memory(1000, 250))).await;

        assert_eq!(
            next_stats(&events).await,
            SystemStats {
                cpu_percent: None,
                mem_percent: Some(75),
            }
        );

        drop(commands);
    }
}

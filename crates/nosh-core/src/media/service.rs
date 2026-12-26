use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::Receiver;

use crate::backoff::{Backoff, RetryPolicy};
use crate::event::Emitter;
use crate::media::backend::MediaBackendRef;
use crate::media::model::MediaModel;
use crate::media::mpris::MprisBackend;
use crate::media::MediaCommand;
use crate::media::MediaEvent;
use crate::service::{seed, stop_task};

const SETTLE_POLLS: u8 = 5;
const SLOW_POLL_FACTOR: u32 = 5;
const WATCH_DEBOUNCE: Duration = Duration::from_millis(50);
const PAUSED_POLL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct MediaServiceConfig {
    pub retry: RetryPolicy,
    pub stable_connection: Duration,
    pub poll: Duration,
}

impl Default for MediaServiceConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            stable_connection: Duration::from_secs(5),
            poll: Duration::from_secs(1),
        }
    }
}

pub struct MediaService {
    backend: MediaBackendRef,
    config: MediaServiceConfig,
}

impl MediaService {
    pub fn from_env() -> Self {
        Self::from_env_with(MediaServiceConfig::default())
    }

    pub fn from_env_with(config: MediaServiceConfig) -> Self {
        Self::with_backend(Arc::new(MprisBackend::new()), config)
    }

    pub fn with_backend(backend: MediaBackendRef, config: MediaServiceConfig) -> Self {
        Self { backend, config }
    }

    pub async fn run(
        self,
        commands: Receiver<MediaCommand>,
        events: impl Into<Emitter<MediaEvent>>,
    ) {
        let events = events.into();
        let mut backoff = Backoff::new(self.config.retry, seed());
        let mut visible = false;

        loop {
            if commands.is_closed() || events.is_closed() {
                return;
            }

            if let Err(error) = self.backend.probe().await {
                tracing::debug!(
                    backend = self.backend.name(),
                    %error,
                    "the media player bus is not available"
                );
                if report_unavailable(&events).await.is_err() {
                    return;
                }
                let delay = backoff.next_delay();
                if wait_or_closed(&commands, delay, &mut visible).await {
                    return;
                }
                continue;
            }

            // Subscribe before the first read, so a change that lands between
            // the read and the subscription is not missed.
            let (watch_tx, watch_rx) = async_channel::bounded(32);
            let backend = Arc::clone(&self.backend);
            let mut watch = tokio::spawn(async move { backend.watch(watch_tx).await });

            let mut state = match self.backend.read().await {
                Ok(model) => model,
                Err(error) => {
                    tracing::warn!(
                        backend = self.backend.name(),
                        %error,
                        "the initial media read failed"
                    );
                    stop_task(&mut watch).await;
                    if report_unavailable(&events).await.is_err() {
                        return;
                    }
                    let delay = backoff.next_delay();
                    if wait_or_closed(&commands, delay, &mut visible).await {
                        return;
                    }
                    continue;
                }
            };
            if emit_snapshot(&events, &state).await.is_err() {
                stop_task(&mut watch).await;
                return;
            }

            let connected_at = Instant::now();
            // Players publish metadata in stages right after a change, so the
            // watch and command paths are followed by a burst of fast polls
            // before the interval backs off. Only those paths reset it: a
            // playing position changes on every read and would otherwise keep
            // the fast interval forever.
            let mut settle = SETTLE_POLLS;

            let shutdown = loop {
                tokio::select! {
                    result = commands.recv() => {
                        let Ok(command) = result else {
                            break true;
                        };
                        let command = match command {
                            MediaCommand::SetVisible(shown) => {
                                if shown != visible {
                                    visible = shown;
                                    settle = SETTLE_POLLS;
                                    if shown
                                        && refresh(&self.backend, &mut state, &events)
                                            .await
                                            .is_err()
                                    {
                                        break true;
                                    }
                                }
                                continue;
                            }
                            command => command,
                        };
                        settle = SETTLE_POLLS;
                        let mut batch = vec![command];
                        while let Ok(command) = commands.try_recv() {
                            batch.push(command);
                        }
                        let mut failed = false;
                        for command in coalesce(batch) {
                            if let MediaCommand::SetVisible(shown) = command {
                                visible = shown;
                                continue;
                            }
                            if handle_command(&self.backend, command, &state, &events)
                                .await
                                .is_err()
                            {
                                failed = true;
                                break;
                            }
                        }
                        if failed {
                            break true;
                        }
                        if refresh(&self.backend, &mut state, &events).await.is_err() {
                            break true;
                        }
                    }
                    event = watch_rx.recv() => {
                        if event.is_err() {
                            break false;
                        }
                        tokio::time::sleep(WATCH_DEBOUNCE).await;
                        while watch_rx.try_recv().is_ok() {}
                        settle = SETTLE_POLLS;
                        if refresh(&self.backend, &mut state, &events).await.is_err() {
                            break true;
                        }
                    }
                    _ = poll_sleep(poll_delay(&state, self.config.poll, settle, visible)) => {
                        settle = settle.saturating_sub(1);
                        if refresh(&self.backend, &mut state, &events).await.is_err() {
                            break true;
                        }
                    }
                    result = &mut watch => {
                        match result {
                            Ok(Ok(())) => {
                                tracing::debug!(
                                    backend = self.backend.name(),
                                    "the media watch ended"
                                );
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(
                                    backend = self.backend.name(),
                                    %error,
                                    "the media watch failed"
                                );
                            }
                            Err(error) => {
                                tracing::warn!(
                                    backend = self.backend.name(),
                                    %error,
                                    "the media watch task panicked"
                                );
                            }
                        }
                        break false;
                    }
                }
            };

            stop_task(&mut watch).await;
            if shutdown {
                return;
            }
            if events.send(MediaEvent::Unavailable).await.is_err() {
                return;
            }

            if connected_at.elapsed() >= self.config.stable_connection {
                backoff.reset();
            }
            let delay = backoff.next_delay();
            tracing::debug!(?delay, "reconnecting the media backend");
            if wait_or_closed(&commands, delay, &mut visible).await {
                return;
            }
        }
    }
}

async fn wait_or_closed(
    commands: &Receiver<MediaCommand>,
    duration: Duration,
    visible: &mut bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            result = commands.recv() => match result {
                Ok(MediaCommand::SetVisible(shown)) => *visible = shown,
                Ok(_) => tracing::debug!("dropping a media command while the service reconnects"),
                Err(_) => return true,
            },
        }
    }
}

fn coalesce(batch: Vec<MediaCommand>) -> Vec<MediaCommand> {
    let mut kept: Vec<MediaCommand> = Vec::with_capacity(batch.len());
    for command in batch.into_iter().rev() {
        let superseded = match command {
            MediaCommand::SetVolume(_) => kept
                .iter()
                .any(|later| matches!(later, MediaCommand::SetVolume(_))),
            MediaCommand::Seek(_) => kept
                .iter()
                .rev()
                .take_while(|later| !matches!(later, MediaCommand::Next | MediaCommand::Previous))
                .any(|later| matches!(later, MediaCommand::Seek(_))),
            _ => false,
        };
        if !superseded {
            kept.push(command);
        }
    }
    kept.reverse();
    kept
}

async fn handle_command(
    backend: &MediaBackendRef,
    command: MediaCommand,
    state: &MediaModel,
    events: &Emitter<MediaEvent>,
) -> Result<(), ()> {
    let Some(player) = state.player.as_deref() else {
        return Ok(());
    };
    let result = match command {
        MediaCommand::PlayPause => backend.play_pause(player).await,
        MediaCommand::Next => backend.next(player).await,
        MediaCommand::Previous => backend.previous(player).await,
        MediaCommand::Seek(millis) => {
            backend
                .seek(player, &state.track_id, Duration::from_millis(millis))
                .await
        }
        MediaCommand::SetVolume(volume) => backend.set_volume(player, volume).await,
        _ => return Ok(()),
    };

    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::warn!(
                backend = backend.name(),
                %error,
                "a media command failed"
            );
            events
                .send(MediaEvent::WriteFailed(error.to_string()))
                .await
                .map_err(|_| ())
        }
    }
}

async fn refresh(
    backend: &MediaBackendRef,
    state: &mut MediaModel,
    events: &Emitter<MediaEvent>,
) -> Result<(), ()> {
    let next = match backend.read().await {
        Ok(model) => model,
        Err(error) => {
            tracing::warn!(
                backend = backend.name(),
                %error,
                "a media read after a change failed"
            );
            return Ok(());
        }
    };

    if next == *state {
        return Ok(());
    }
    *state = next.clone();
    events.send(MediaEvent::Changed(next)).await.map_err(|_| ())
}

async fn emit_snapshot(events: &Emitter<MediaEvent>, state: &MediaModel) -> Result<(), ()> {
    events
        .send(MediaEvent::Snapshot(state.clone()))
        .await
        .map_err(|_| ())
}

async fn report_unavailable(events: &Emitter<MediaEvent>) -> Result<(), ()> {
    events.send(MediaEvent::Unavailable).await.map_err(|_| ())
}

fn poll_delay(state: &MediaModel, active: Duration, settle: u8, visible: bool) -> Option<Duration> {
    if !visible {
        return None;
    }
    if state.status.is_playing() {
        if settle > 0 {
            Some(active)
        } else {
            Some(active * SLOW_POLL_FACTOR)
        }
    } else if state.is_active() {
        Some(active.max(PAUSED_POLL))
    } else {
        None
    }
}

async fn poll_sleep(delay: Option<Duration>) {
    match delay {
        Some(delay) => tokio::time::sleep(delay).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::error::BackendError;
    use crate::event::Event;
    use crate::media::backend::test_support::{FakeMediaBackend, FakeWrite};
    use crate::media::model::{MediaModel, PlaybackStatus};
    use crate::media::MediaEvent;
    use async_channel::Sender;

    fn track(title: &str) -> MediaModel {
        MediaModel {
            player: Some("org.mpris.MediaPlayer2.test".to_string()),
            identity: "Test".to_string(),
            title: title.to_string(),
            artist: "Artist".to_string(),
            length: Some(Duration::from_secs(200)),
            status: PlaybackStatus::Playing,
            can_next: true,
            ..MediaModel::default()
        }
    }

    fn service(backend: &Arc<FakeMediaBackend>) -> MediaService {
        MediaService::with_backend(
            Arc::clone(backend) as MediaBackendRef,
            MediaServiceConfig {
                retry: RetryPolicy {
                    initial: Duration::from_millis(10),
                    max: Duration::from_millis(20),
                    jitter: false,
                },
                stable_connection: Duration::from_millis(10),
                poll: Duration::from_secs(60),
            },
        )
    }

    fn start(service: MediaService) -> (Sender<MediaCommand>, async_channel::Receiver<Event>) {
        let (commands, command_receiver) = async_channel::unbounded();
        let (events, event_receiver) = async_channel::unbounded();
        tokio::spawn(service.run(command_receiver, events));
        (commands, event_receiver)
    }

    async fn next_media(events: &async_channel::Receiver<Event>) -> MediaEvent {
        loop {
            match events.recv().await.unwrap() {
                Event::Media(MediaEvent::Snapshot(_)) => continue,
                Event::Media(event) => return event,
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn startup_reports_availability_and_a_snapshot() {
        let backend = FakeMediaBackend::new("fake", track("First")).arc();
        let (_commands, events) = start(service(&backend));

        let model = loop {
            match events.recv().await.unwrap() {
                Event::Media(MediaEvent::Snapshot(model)) => break model,
                _ => continue,
            }
        };
        assert_eq!(model.title, "First");
    }

    #[tokio::test]
    async fn an_external_change_emits_the_new_model() {
        let backend = FakeMediaBackend::new("fake", track("First")).arc();
        let (_commands, events) = start(service(&backend));
        backend.wait_until_watching().await;

        backend.set_model(track("Second")).await;
        backend.push_external().await;

        assert_eq!(
            next_media(&events).await,
            MediaEvent::Changed(track("Second"))
        );
    }

    #[tokio::test]
    async fn transport_commands_reach_the_backend() {
        let backend = FakeMediaBackend::new("fake", track("First")).arc();
        let (commands, events) = start(service(&backend));
        backend.wait_until_watching().await;

        commands.send(MediaCommand::Next).await.unwrap();
        commands.send(MediaCommand::Previous).await.unwrap();
        commands.send(MediaCommand::Seek(90_000)).await.unwrap();
        commands.send(MediaCommand::SetVolume(0.3)).await.unwrap();
        commands.send(MediaCommand::PlayPause).await.unwrap();

        let expected = vec![
            FakeWrite::Next,
            FakeWrite::Previous,
            FakeWrite::Seek(Duration::from_secs(90)),
            FakeWrite::Volume(0.3),
            FakeWrite::PlayPause,
        ];
        let mut writes = Vec::new();
        for _ in 0..50 {
            writes = backend.writes().await;
            if writes == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(writes, expected);
        let _ = events;
    }

    #[tokio::test]
    async fn a_late_metadata_change_is_found_without_a_signal() {
        let backend = FakeMediaBackend::new("fake", track("First")).arc();
        let service = MediaService::with_backend(
            Arc::clone(&backend) as MediaBackendRef,
            MediaServiceConfig {
                retry: RetryPolicy {
                    initial: Duration::from_millis(10),
                    max: Duration::from_millis(20),
                    jitter: false,
                },
                stable_connection: Duration::from_millis(10),
                poll: Duration::from_millis(20),
            },
        );
        let (commands, events) = start(service);
        backend.wait_until_watching().await;
        commands.send(MediaCommand::SetVisible(true)).await.unwrap();

        // A player may add a field such as the cover art URL without sending
        // another change signal. The poll still has to pick it up.
        backend.set_model(track("Second")).await;

        assert_eq!(
            next_media(&events).await,
            MediaEvent::Changed(track("Second"))
        );
    }

    #[tokio::test]
    async fn a_hidden_media_view_does_not_poll() {
        let backend = FakeMediaBackend::new("fake", track("First")).arc();
        let service = MediaService::with_backend(
            Arc::clone(&backend) as MediaBackendRef,
            MediaServiceConfig {
                retry: RetryPolicy {
                    initial: Duration::from_millis(10),
                    max: Duration::from_millis(20),
                    jitter: false,
                },
                stable_connection: Duration::from_millis(10),
                poll: Duration::from_millis(20),
            },
        );
        let (_commands, events) = start(service);
        backend.wait_until_watching().await;

        backend.set_model(track("Second")).await;
        let quiet = tokio::time::timeout(Duration::from_millis(100), next_media(&events)).await;
        assert!(quiet.is_err(), "the hidden service polled the player");
    }

    #[test]
    fn a_run_of_seeks_and_volume_changes_keeps_the_last() {
        use MediaCommand::*;
        assert_eq!(
            coalesce(vec![
                Seek(1_000),
                SetVolume(0.2),
                Seek(2_000),
                SetVolume(0.3),
                Seek(3_000),
            ]),
            vec![SetVolume(0.3), Seek(3_000)]
        );
    }

    #[test]
    fn a_seek_before_a_track_change_is_kept() {
        use MediaCommand::*;
        assert_eq!(
            coalesce(vec![Seek(1_000), Seek(2_000), Next, Seek(3_000), PlayPause]),
            vec![Seek(2_000), Next, Seek(3_000), PlayPause]
        );
    }

    #[tokio::test]
    async fn visibility_set_while_reconnecting_is_kept() {
        let (commands, command_receiver) = async_channel::unbounded();
        let mut visible = false;

        commands.send(MediaCommand::SetVisible(true)).await.unwrap();
        commands.send(MediaCommand::Next).await.unwrap();
        let closed =
            wait_or_closed(&command_receiver, Duration::from_millis(20), &mut visible).await;

        assert!(!closed);
        assert!(visible);
        assert!(command_receiver.is_empty());
    }

    #[tokio::test]
    async fn a_missing_backend_reports_unavailable_and_retries() {
        let mut fake = FakeMediaBackend::new("fake", track("First"));
        fake.probe_result = Err(BackendError::Unavailable("no bus".to_string()));
        let backend = fake.arc();
        let (_commands, events) = start(service(&backend));

        assert_eq!(next_media(&events).await, MediaEvent::Unavailable);
    }
}

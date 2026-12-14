//! Runs the panel feed script and relays its snapshots.
//!
//! The script is long-lived and owns its own timing. nosh writes `open` or
//! `close` to its stdin whenever the centre panel opens or closes, and once
//! right after the start, so the script can poll only while it is seen. Each
//! line the script prints on stdout is one JSON snapshot. Its stderr goes to
//! the log. When the script exits it is started again after a backoff.
//!
//! The script runs in its own process group, and the whole group is killed
//! when a run ends, so whatever the script started in the background does not
//! outlive it.
//!
//! Without a configured command the service only drains its commands.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_channel::Receiver;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::watch;

use crate::backoff::{Backoff, RetryPolicy};
use crate::event::Emitter;
use crate::panel_feed::model::{parse_snapshot, resolve_program, FeedSnapshot, PanelFeedConfig};
use crate::panel_feed::PanelFeedCommand;
use crate::panel_feed::PanelFeedEvent;

/// A longer line is dropped, so a runaway script cannot grow memory.
const MAX_LINE_BYTES: usize = 1024 * 1024;
const RESTART: RetryPolicy = RetryPolicy {
    initial: Duration::from_secs(1),
    max: Duration::from_secs(60),
    jitter: true,
};
/// How long an exiting script gets after its stdout closes.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// A run that printed a snapshot and lasted this long resets the backoff, so
/// a script that prints once and exits is not restarted every second.
const STABLE_RUN: Duration = Duration::from_secs(10);

pub struct PanelFeedService {
    config: PanelFeedConfig,
}

enum RunEnd {
    /// The script exited or could not start.
    Exited,
    /// The shell is shutting down.
    Stop,
}

/// What the UI last heard, so repeats are not sent.
#[derive(PartialEq)]
enum Published {
    Nothing,
    Unavailable,
    Snapshot(FeedSnapshot),
}

struct Relay<'a> {
    events: &'a Emitter<PanelFeedEvent>,
    published: Published,
}

impl Relay<'_> {
    /// Returns false when the event receiver is gone.
    async fn publish(&mut self, next: Published) -> bool {
        if self.published == next {
            return true;
        }
        let event = match &next {
            Published::Nothing => return true,
            Published::Unavailable => PanelFeedEvent::Unavailable,
            Published::Snapshot(snapshot) => PanelFeedEvent::Snapshot(snapshot.clone()),
        };
        self.published = next;
        self.events.send(event).await.is_ok()
    }
}

impl PanelFeedService {
    pub fn new(config: PanelFeedConfig) -> Self {
        Self { config }
    }

    pub async fn run(
        self,
        commands: Receiver<PanelFeedCommand>,
        events: impl Into<Emitter<PanelFeedEvent>>,
    ) {
        let events = events.into();
        let Some(argv) = self.config.command.filter(|argv| !argv.is_empty()) else {
            // Keep the channel open, so the router does not log every panel
            // open as a send to a closed service.
            while commands.recv().await.is_ok() {}
            return;
        };
        let working_dir = self.config.working_dir;

        let (panel, _) = watch::channel(false);
        let mut backoff = Backoff::new(RESTART, crate::service::seed());
        let mut relay = Relay {
            events: &events,
            published: Published::Nothing,
        };

        loop {
            let end = run_script(
                &argv,
                working_dir.as_deref(),
                &commands,
                &panel,
                &mut relay,
                &mut backoff,
            )
            .await;
            if matches!(end, RunEnd::Stop) || !relay.publish(Published::Unavailable).await {
                return;
            }

            let delay = backoff.next_delay();
            tracing::debug!(?delay, "restarting the panel feed script after a delay");
            let sleep = tokio::time::sleep(delay);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    _ = &mut sleep => break,
                    command = commands.recv() => match command {
                        Ok(command) => apply(command, &panel),
                        Err(_) => return,
                    },
                }
            }
        }
    }
}

fn apply(command: PanelFeedCommand, panel: &watch::Sender<bool>) {
    match command {
        PanelFeedCommand::Opened => {
            panel.send_replace(true);
        }
        PanelFeedCommand::Closed => {
            panel.send_replace(false);
        }
    }
}

async fn run_script(
    argv: &[String],
    working_dir: Option<&Path>,
    commands: &Receiver<PanelFeedCommand>,
    panel: &watch::Sender<bool>,
    relay: &mut Relay<'_>,
    backoff: &mut Backoff,
) -> RunEnd {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let program = resolve_program(&argv[0], working_dir, home.as_deref());
    let mut command = tokio::process::Command::new(&program);
    command
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    if let Some(directory) = working_dir {
        command.current_dir(directory);
    }

    let started = Instant::now();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(program = %program.display(), %error, "the panel feed script could not start");
            return RunEnd::Exited;
        }
    };
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return RunEnd::Exited;
    };
    // The script leads its own group, so its pid is the group id.
    let group = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok());
    tracing::info!(program = %program.display(), "started the panel feed script");

    let writer = tokio::spawn(write_panel_state(stdin, panel.subscribe()));
    let logger = tokio::spawn(log_stderr(BufReader::new(stderr)));
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut overflow = false;
    let mut warned = false;
    let mut printed = false;

    let end = loop {
        tokio::select! {
            read = next_line(&mut stdout, &mut line, &mut overflow) => match read {
                Ok(true) => {
                    if std::mem::take(&mut overflow) {
                        tracing::warn!("dropped a panel feed line longer than {MAX_LINE_BYTES} bytes");
                    } else if let Some(snapshot) = parse_line(&line, &mut warned) {
                        printed = true;
                        if !relay.publish(Published::Snapshot(snapshot)).await {
                            break RunEnd::Stop;
                        }
                    }
                    line.clear();
                }
                Ok(false) => break RunEnd::Exited,
                Err(error) => {
                    tracing::warn!(%error, "cannot read the panel feed script");
                    break RunEnd::Exited;
                }
            },
            command = commands.recv() => match command {
                Ok(command) => apply(command, panel),
                Err(_) => break RunEnd::Stop,
            },
            // Something the script left running in the background can hold
            // stdout open after the script itself has exited.
            _ = child.wait() => break RunEnd::Exited,
        }
    };

    // Dropping stdin tells a script that reads it to stop.
    writer.abort();
    reap(&mut child, group).await;
    // The group is gone, so stderr reaches EOF; this keeps the last words.
    let _ = tokio::time::timeout(EXIT_GRACE, logger).await;
    if printed && started.elapsed() >= STABLE_RUN {
        backoff.reset();
    }
    end
}

fn parse_line(line: &[u8], warned: &mut bool) -> Option<FeedSnapshot> {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    match parse_snapshot(text) {
        Ok(snapshot) => Some(snapshot),
        // Warn once per run, so a script that prints junk every second does
        // not flood the log.
        Err(error) if !*warned => {
            *warned = true;
            tracing::warn!(%error, "the panel feed printed a line that is not a snapshot");
            None
        }
        Err(error) => {
            tracing::debug!(%error, "the panel feed printed a line that is not a snapshot");
            None
        }
    }
}

/// Gives the script [`EXIT_GRACE`] to exit, then kills its process group,
/// and reports how it ended. The group is killed even when the script exited
/// by itself, to end anything it left running in the background.
async fn reap(child: &mut Child, group: Option<libc::pid_t>) {
    let status = match tokio::time::timeout(EXIT_GRACE, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            kill_group(group);
            let _ = child.start_kill();
            child.wait().await
        }
    };
    kill_group(group);
    match status {
        Ok(status) if status.success() => tracing::info!("the panel feed script exited"),
        Ok(status) => tracing::warn!(%status, "the panel feed script exited"),
        Err(error) => tracing::warn!(%error, "cannot wait for the panel feed script"),
    }
}

/// Sends SIGKILL to every process left in the script's group.
///
/// Linux does not reuse a pid while it is still a live process group id, so
/// once the group is empty this finds nothing (`ESRCH`) and does no harm.
fn kill_group(group: Option<libc::pid_t>) {
    if let Some(group) = group.filter(|group| *group > 0) {
        // SAFETY: kill only sends a signal; a negative pid names a group.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
}

/// Writes the current panel state, then every change. Only the latest state
/// is written, and a script that never reads stdin blocks this task alone.
async fn write_panel_state(mut stdin: ChildStdin, mut panel: watch::Receiver<bool>) {
    loop {
        let line: &[u8] = if *panel.borrow_and_update() {
            b"open\n"
        } else {
            b"close\n"
        };
        if stdin.write_all(line).await.is_err() || stdin.flush().await.is_err() {
            return;
        }
        if panel.changed().await.is_err() {
            return;
        }
    }
}

async fn log_stderr<R: AsyncBufRead + Unpin>(mut stderr: R) {
    let mut line = Vec::new();
    let mut overflow = false;
    while let Ok(true) = next_line(&mut stderr, &mut line, &mut overflow).await {
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if !text.is_empty() {
            tracing::info!(target: "nosh_core::panel_feed::script", "{text}");
        }
        line.clear();
        overflow = false;
    }
}

/// Reads up to the next newline into `line`, without the newline. Returns
/// false at end of input. Bytes past [`MAX_LINE_BYTES`] are discarded and
/// `overflow` is set.
///
/// Cancel safe: bytes read before a cancellation stay in `line`, and the next
/// call continues the same line.
async fn next_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
    overflow: &mut bool,
) -> std::io::Result<bool> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            // A final line without a newline still counts.
            return Ok(!line.is_empty());
        }
        let (chunk, used, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&available[..end], end + 1, true),
            None => (available, available.len(), false),
        };
        if line.len() + chunk.len() > MAX_LINE_BYTES {
            *overflow = true;
        } else if !*overflow {
            line.extend_from_slice(chunk);
        }
        reader.consume(used);
        if done {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::event::Event;

    fn script(dir: &Path, body: &str) -> PanelFeedConfig {
        let path = dir.join("feed.sh");
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, "#!/bin/sh\n{body}").unwrap();
        drop(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        PanelFeedConfig {
            command: Some(vec!["./feed.sh".to_string()]),
            working_dir: Some(dir.to_path_buf()),
        }
    }

    async fn next_feed(events: &Receiver<Event>) -> PanelFeedEvent {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .expect("no panel feed event in time")
                .unwrap();
            if let Event::PanelFeed(event) = event {
                return event;
            }
        }
    }

    fn snapshot_title(event: PanelFeedEvent) -> Option<String> {
        match event {
            PanelFeedEvent::Snapshot(snapshot) => snapshot.title,
            PanelFeedEvent::Unavailable => panic!("expected a snapshot"),
        }
    }

    #[tokio::test]
    async fn the_script_hears_the_panel_state_and_its_snapshots_arrive() {
        let dir = tempfile::tempdir().unwrap();
        // Echoes each panel state back as the title.
        let config = script(
            dir.path(),
            r#"while read -r state; do printf '{"title":"%s"}\n' "$state"; done"#,
        );
        let (command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(PanelFeedService::new(config).run(command_rx, event_tx));

        assert_eq!(
            snapshot_title(next_feed(&event_rx).await).as_deref(),
            Some("close")
        );
        command_tx.send(PanelFeedCommand::Opened).await.unwrap();
        assert_eq!(
            snapshot_title(next_feed(&event_rx).await).as_deref(),
            Some("open")
        );
        command_tx.send(PanelFeedCommand::Closed).await.unwrap();
        assert_eq!(
            snapshot_title(next_feed(&event_rx).await).as_deref(),
            Some("close")
        );

        command_tx.close();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_repeated_snapshot_is_sent_once_and_an_exit_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let config = script(
            dir.path(),
            r#"echo '{"title":"a"}'; echo '{"title":"a"}'; echo 'junk'; echo '{"title":"b"}'"#,
        );
        let (_command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        tokio::spawn(PanelFeedService::new(config).run(command_rx, event_tx));

        assert_eq!(
            snapshot_title(next_feed(&event_rx).await).as_deref(),
            Some("a")
        );
        assert_eq!(
            snapshot_title(next_feed(&event_rx).await).as_deref(),
            Some("b")
        );
        assert_eq!(next_feed(&event_rx).await, PanelFeedEvent::Unavailable);
    }

    #[tokio::test]
    async fn an_exit_is_seen_and_background_processes_are_killed() {
        let dir = tempfile::tempdir().unwrap();
        // The background sleep inherits stdout, so stdout never closes on
        // its own.
        let config = script(
            dir.path(),
            r#"sleep 300 & echo $! > child.pid; echo '{"title":"a"}'; exit 0"#,
        );
        let (_command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        tokio::spawn(PanelFeedService::new(config).run(command_rx, event_tx));

        assert_eq!(
            snapshot_title(next_feed(&event_rx).await).as_deref(),
            Some("a")
        );
        assert_eq!(next_feed(&event_rx).await, PanelFeedEvent::Unavailable);

        let pid = std::fs::read_to_string(dir.path().join("child.pid")).unwrap();
        let stat = format!("/proc/{}/stat", pid.trim());
        // Gone, or a zombie waiting for whoever adopted it.
        let alive = || {
            std::fs::read_to_string(&stat)
                .ok()
                .and_then(|text| {
                    let state = text.rsplit_once(") ")?.1.chars().next()?;
                    Some(state != 'Z')
                })
                .unwrap_or(false)
        };
        for _ in 0..50 {
            if !alive() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the background process outlived the script");
    }

    #[tokio::test]
    async fn a_missing_program_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let config = PanelFeedConfig {
            command: Some(vec!["./does-not-exist".to_string()]),
            working_dir: Some(dir.path().to_path_buf()),
        };
        let (_command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        tokio::spawn(PanelFeedService::new(config).run(command_rx, event_tx));
        assert_eq!(next_feed(&event_rx).await, PanelFeedEvent::Unavailable);
    }

    #[tokio::test]
    async fn without_a_command_nothing_is_published() {
        let (command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(
            PanelFeedService::new(PanelFeedConfig::default()).run(command_rx, event_tx),
        );
        command_tx.send(PanelFeedCommand::Opened).await.unwrap();
        command_tx.close();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn long_lines_are_dropped_and_reading_continues() {
        let mut input = vec![b'x'; MAX_LINE_BYTES + 10];
        input.extend_from_slice(b"\nok\nlast");
        let mut reader = BufReader::new(&input[..]);
        let (mut line, mut overflow) = (Vec::new(), false);

        assert!(next_line(&mut reader, &mut line, &mut overflow)
            .await
            .unwrap());
        assert!(overflow);
        line.clear();
        overflow = false;
        assert!(next_line(&mut reader, &mut line, &mut overflow)
            .await
            .unwrap());
        assert_eq!(line, b"ok");
        line.clear();
        assert!(next_line(&mut reader, &mut line, &mut overflow)
            .await
            .unwrap());
        assert_eq!(line, b"last");
        line.clear();
        assert!(!next_line(&mut reader, &mut line, &mut overflow)
            .await
            .unwrap());
    }
}

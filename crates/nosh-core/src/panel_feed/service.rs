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
//! outlive it. The script gets SIGTERM when nosh dies without a shutdown.
//!
//! Snapshots are relayed at most once per [`PUBLISH_INTERVAL`], latest wins,
//! and stderr lines are cut short and rate limited.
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
/// How long stdout is still read after the script exits, for output that is
/// still in the pipe. A background process can hold stdout open for good.
const DRAIN_GRACE: Duration = Duration::from_millis(500);
/// How long a script gets after SIGTERM when the shell shuts down.
const STOP_GRACE: Duration = Duration::from_millis(500);
/// The UI hears at most one snapshot per interval, always the latest, so a
/// chatty script cannot flood the event channel.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(150);
/// A longer stderr line is cut short in the log.
const MAX_LOG_LINE_BYTES: usize = 2048;
/// At most this many stderr lines are logged per [`LOG_WINDOW`].
const LOG_BURST: u32 = 50;
const LOG_WINDOW: Duration = Duration::from_secs(10);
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

struct Relay<'a> {
    events: &'a Emitter<PanelFeedEvent>,
    /// What the UI last heard, so repeats are not sent. `None` before the
    /// first event.
    published: Option<PanelFeedEvent>,
}

impl Relay<'_> {
    /// Returns false when the event receiver is gone.
    async fn publish(&mut self, next: PanelFeedEvent) -> bool {
        if self.published.as_ref() == Some(&next) {
            return true;
        }
        self.published = Some(next.clone());
        self.events.send(next).await.is_ok()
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
            published: None,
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
            if matches!(end, RunEnd::Stop) || !relay.publish(PanelFeedEvent::Unavailable).await {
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
    let parent = libc::pid_t::try_from(std::process::id()).unwrap_or(0);
    // SAFETY: the hook runs between fork and exec and calls only prctl,
    // getppid and raise, which are async-signal-safe.
    unsafe {
        command.pre_exec(move || terminate_with_parent(parent));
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
    // A snapshot that arrived too soon after the last one waits here until
    // `next_publish`; a newer one replaces it.
    let mut pending: Option<FeedSnapshot> = None;
    let mut next_publish = tokio::time::Instant::now();
    // Set once the script itself has exited; stdout is still read until
    // `drain_until`.
    let mut exited: Option<std::io::Result<std::process::ExitStatus>> = None;
    let mut drain_until = tokio::time::Instant::now();

    let end = loop {
        tokio::select! {
            read = next_line(&mut stdout, &mut line, &mut overflow) => match read {
                Ok(true) => {
                    if std::mem::take(&mut overflow) {
                        tracing::warn!("dropped a panel feed line longer than {MAX_LINE_BYTES} bytes");
                    } else if let Some(snapshot) = parse_line(&line, &mut warned) {
                        printed = true;
                        let now = tokio::time::Instant::now();
                        if pending.is_none() && now >= next_publish {
                            next_publish = now + PUBLISH_INTERVAL;
                            if !relay.publish(PanelFeedEvent::Snapshot(snapshot)).await {
                                break RunEnd::Stop;
                            }
                        } else {
                            pending = Some(snapshot);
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
            _ = tokio::time::sleep_until(next_publish), if pending.is_some() => {
                next_publish = tokio::time::Instant::now() + PUBLISH_INTERVAL;
                if let Some(snapshot) = pending.take() {
                    if !relay.publish(PanelFeedEvent::Snapshot(snapshot)).await {
                        break RunEnd::Stop;
                    }
                }
            },
            command = commands.recv() => match command {
                Ok(command) => apply(command, panel),
                Err(_) => break RunEnd::Stop,
            },
            status = child.wait(), if exited.is_none() => {
                exited = Some(status);
                drain_until = tokio::time::Instant::now() + DRAIN_GRACE;
            },
            // Something the script left running in the background can hold
            // stdout open after the script itself has exited.
            _ = tokio::time::sleep_until(drain_until), if exited.is_some() => {
                break RunEnd::Exited;
            },
        }
    };

    // The last snapshot is shown even when it came in quick succession.
    let end = match (end, pending) {
        (RunEnd::Exited, Some(snapshot)) => {
            if relay.publish(PanelFeedEvent::Snapshot(snapshot)).await {
                RunEnd::Exited
            } else {
                RunEnd::Stop
            }
        }
        (end, _) => end,
    };

    // Dropping stdin tells a script that reads it to stop. Waiting for the
    // aborted task makes sure stdin is closed before any signal is sent.
    writer.abort();
    let _ = writer.await;
    match end {
        RunEnd::Exited => {
            reap(&mut child, group, exited, EXIT_GRACE).await;
            // The group is gone, so stderr reaches EOF; this keeps the last
            // words.
            let _ = tokio::time::timeout(EXIT_GRACE, logger).await;
        }
        RunEnd::Stop => {
            if exited.is_none() {
                signal_group(group, libc::SIGTERM);
            }
            reap(&mut child, group, exited, STOP_GRACE).await;
            logger.abort();
        }
    }
    if printed && started.elapsed() >= STABLE_RUN {
        backoff.reset();
    }
    end
}

/// Runs in the forked child before exec: asks the kernel to send SIGTERM to
/// the script when nosh dies, so a killed nosh does not leave it running.
///
/// The signal follows the thread that spawned the script, which is a tokio
/// worker that lives as long as the runtime.
fn terminate_with_parent(parent: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: prctl, getppid and raise are async-signal-safe and take no
    // pointers here.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // nosh died between fork and prctl.
        if libc::getppid() != parent {
            libc::raise(libc::SIGTERM);
        }
    }
    Ok(())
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

/// Gives the script `grace` to exit, then kills its process group, and
/// reports how it ended. The group is killed even when the script exited by
/// itself, to end anything it left running in the background. `status` is
/// the exit status when the script is already known to have exited.
async fn reap(
    child: &mut Child,
    group: Option<libc::pid_t>,
    status: Option<std::io::Result<std::process::ExitStatus>>,
    grace: Duration,
) {
    let status = match status {
        Some(status) => status,
        None => match tokio::time::timeout(grace, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                signal_group(group, libc::SIGKILL);
                let _ = child.start_kill();
                child.wait().await
            }
        },
    };
    signal_group(group, libc::SIGKILL);
    match status {
        Ok(status) if status.success() => tracing::info!("the panel feed script exited"),
        Ok(status) => tracing::warn!(%status, "the panel feed script exited"),
        Err(error) => tracing::warn!(%error, "cannot wait for the panel feed script"),
    }
}

/// Sends `signal` to every process left in the script's group.
///
/// Linux does not reuse a pid while it is still a live process group id, so
/// once the group is empty this finds nothing (`ESRCH`) and does no harm.
fn signal_group(group: Option<libc::pid_t>, signal: libc::c_int) {
    if let Some(group) = group.filter(|group| *group > 0) {
        // SAFETY: kill only sends a signal; a negative pid names a group.
        unsafe {
            libc::kill(-group, signal);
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
    let mut budget = LogBudget::new(tokio::time::Instant::now());
    while let Ok(true) = next_line(&mut stderr, &mut line, &mut overflow).await {
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if !text.is_empty() {
            match budget.take(tokio::time::Instant::now()) {
                Allowance::Log { suppressed } => {
                    if suppressed > 0 {
                        tracing::warn!(
                            target: "nosh_core::panel_feed::script",
                            "suppressed {suppressed} lines of panel feed stderr"
                        );
                    }
                    let shown = truncate(text, MAX_LOG_LINE_BYTES);
                    if shown.len() < text.len() {
                        tracing::info!(target: "nosh_core::panel_feed::script", "{shown}…");
                    } else {
                        tracing::info!(target: "nosh_core::panel_feed::script", "{shown}");
                    }
                }
                Allowance::Suppress => {}
            }
        }
        line.clear();
        overflow = false;
    }
}

/// At most [`LOG_BURST`] stderr lines per [`LOG_WINDOW`] reach the log, so a
/// script that prints in a tight loop does not flood the journal.
struct LogBudget {
    window_start: tokio::time::Instant,
    logged: u32,
    suppressed: u32,
}

enum Allowance {
    /// Log the line, after noting how many were dropped before it.
    Log {
        suppressed: u32,
    },
    Suppress,
}

impl LogBudget {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            window_start: now,
            logged: 0,
            suppressed: 0,
        }
    }

    fn take(&mut self, now: tokio::time::Instant) -> Allowance {
        if now.duration_since(self.window_start) >= LOG_WINDOW {
            self.window_start = now;
            self.logged = 0;
        }
        if self.logged >= LOG_BURST {
            self.suppressed += 1;
            return Allowance::Suppress;
        }
        self.logged += 1;
        Allowance::Log {
            suppressed: std::mem::take(&mut self.suppressed),
        }
    }
}

/// The longest prefix of `text` that fits in `max` bytes and ends on a
/// character boundary.
fn truncate(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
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
        // Run through sh rather than exec the file: another test forking at
        // the same moment can still hold the file open for writing, and the
        // exec would then fail with ETXTBSY.
        PanelFeedConfig {
            command: Some(vec!["sh".to_string(), "./feed.sh".to_string()]),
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
    async fn a_burst_is_coalesced_and_the_last_snapshot_survives_the_exit() {
        let dir = tempfile::tempdir().unwrap();
        let config = script(
            dir.path(),
            r#"i=0; while [ $i -lt 200 ]; do i=$((i+1)); printf '{"title":"%s"}\n' $i; done"#,
        );
        let (_command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        tokio::spawn(PanelFeedService::new(config).run(command_rx, event_tx));

        let mut titles = Vec::new();
        while let PanelFeedEvent::Snapshot(snapshot) = next_feed(&event_rx).await {
            titles.push(snapshot.title.unwrap());
        }
        assert_eq!(titles.last().map(String::as_str), Some("200"));
        assert!(titles.len() < 50, "{} snapshots were sent", titles.len());
    }

    #[tokio::test]
    async fn shutdown_terminates_a_script_that_ignores_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let config = script(
            dir.path(),
            r#"trap 'echo term > got.term; exit 0' TERM; echo '{"title":"a"}'; while :; do sleep 0.05; done"#,
        );
        let (command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(PanelFeedService::new(config).run(command_rx, event_tx));
        assert_eq!(
            snapshot_title(next_feed(&event_rx).await).as_deref(),
            Some("a")
        );

        let started = Instant::now();
        command_tx.close();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < EXIT_GRACE);
        assert!(dir.path().join("got.term").exists());
    }

    #[test]
    fn the_script_is_terminated_when_its_parent_dies() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        let parent = libc::pid_t::try_from(std::process::id()).unwrap();
        // The death signal follows the spawning thread, so a thread that
        // ends stands in for nosh dying.
        let mut child = std::thread::spawn(move || {
            let mut command = std::process::Command::new("sleep");
            command.arg("300");
            // SAFETY: see run_script.
            unsafe {
                command.pre_exec(move || terminate_with_parent(parent));
            }
            command.spawn().unwrap()
        })
        .join()
        .unwrap();

        for _ in 0..250 {
            if let Some(status) = child.try_wait().unwrap() {
                assert_eq!(status.signal(), Some(libc::SIGTERM));
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        panic!("the script outlived its parent");
    }

    #[test]
    fn the_stderr_log_is_rate_limited() {
        let start = tokio::time::Instant::now();
        let mut budget = LogBudget::new(start);
        for _ in 0..LOG_BURST {
            assert!(matches!(
                budget.take(start),
                Allowance::Log { suppressed: 0 }
            ));
        }
        assert!(matches!(budget.take(start), Allowance::Suppress));
        assert!(matches!(budget.take(start), Allowance::Suppress));
        assert!(matches!(
            budget.take(start + LOG_WINDOW),
            Allowance::Log { suppressed: 2 }
        ));
    }

    #[test]
    fn long_stderr_lines_are_cut_on_a_character_boundary() {
        assert_eq!(truncate("short", 8), "short");
        assert_eq!(truncate("abcdef", 3), "abc");
        // "é" is two bytes, so a cut through it backs off.
        assert_eq!(truncate("aé", 2), "a");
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

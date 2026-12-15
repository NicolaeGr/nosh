//! Hyprland workspace backend: `j/workspaces` reads, shared event updates, and
//! workspace dispatches.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_channel::Sender;
use async_trait::async_trait;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Mutex;
use tokio::time::{sleep_until, Instant};

use crate::error::{BackendError, PathError};
use crate::hyprland::connection::{Hyprland, HyprlandState};
use crate::hyprland::dispatch::Dispatch;
use crate::hyprland::events::HyprlandEvent;
use crate::hyprland::json::{build_workspace_state, HyprClient, HyprMonitor, HyprWorkspace};
use crate::paths::HyprlandPaths;
use crate::workspaces::backend::{WorkspaceBackend, WorkspaceBackendEvent};
use crate::workspaces::model::WorkspaceCapabilities;
use crate::workspaces::state::WorkspaceState;

pub struct HyprlandWorkspaceBackend {
    hypr: Arc<Hyprland>,
    state: Mutex<WorkspaceState>,
}

impl HyprlandWorkspaceBackend {
    /// Returns `None` when Hyprland is not the running compositor.
    pub fn detect() -> Result<Option<Self>, PathError> {
        Ok(Hyprland::detect()?.map(Self::with_connection))
    }

    pub fn new(paths: HyprlandPaths) -> Self {
        Self::with_connection(Hyprland::connect(paths))
    }

    pub fn with_connection(hypr: Arc<Hyprland>) -> Self {
        Self {
            hypr,
            state: Mutex::new(WorkspaceState::default()),
        }
    }

    pub fn paths(&self) -> &HyprlandPaths {
        self.hypr.paths()
    }

    /// Reads the state and sends it as one snapshot. Returns `false` when the
    /// receiver is gone.
    async fn refresh_and_emit(
        &self,
        events: &Sender<WorkspaceBackendEvent>,
    ) -> Result<bool, BackendError> {
        let state = self.read().await?;
        Ok(events
            .send(WorkspaceBackendEvent::Snapshot(state))
            .await
            .is_ok())
    }

    /// Marks the client's workspace urgent. Returns `None` when nothing
    /// changed, else whether the receiver is still there.
    async fn emit_urgent(
        &self,
        address: &str,
        events: &Sender<WorkspaceBackendEvent>,
    ) -> Option<bool> {
        let workspace = self.state.lock().await.apply_urgent(address)?;
        Some(
            events
                .send(WorkspaceBackendEvent::UrgentChanged {
                    workspace,
                    urgent: true,
                })
                .await
                .is_ok(),
        )
    }

    /// The dispatch selector for a workspace key: the number, or
    /// `name:<name>` for a named workspace (Hyprland gives those negative ids,
    /// which a dispatch would read as a relative move).
    async fn selector(&self, workspace: &str) -> String {
        match workspace.parse::<i64>() {
            Ok(id) if id < 0 => {
                let state = self.state.lock().await;
                match state.workspaces.iter().find(|item| item.id == workspace) {
                    Some(item) => format!("name:{}", item.name),
                    None => workspace.to_string(),
                }
            }
            _ => workspace.to_string(),
        }
    }
}

#[async_trait]
impl WorkspaceBackend for HyprlandWorkspaceBackend {
    fn name(&self) -> &'static str {
        "hyprland"
    }

    /// A `j/status` round trip, so a compositor that does not answer fails
    /// the probe and a fallback is used until it recovers.
    async fn probe(&self) -> Result<WorkspaceCapabilities, BackendError> {
        self.hypr.try_refresh_provider().await?;

        Ok(WorkspaceCapabilities::READ
            | WorkspaceCapabilities::WATCH
            | WorkspaceCapabilities::ACTIVATE
            | WorkspaceCapabilities::URGENT)
    }

    async fn read(&self) -> Result<WorkspaceState, BackendError> {
        let monitors: Vec<HyprMonitor> = self.hypr.query_json("j/monitors").await?;
        let workspaces: Vec<HyprWorkspace> = self.hypr.query_json("j/workspaces").await?;
        let clients: Vec<HyprClient> = match self.hypr.query_json("j/clients").await {
            Ok(clients) => clients,
            Err(error) => {
                tracing::debug!(%error, "Hyprland client query failed; urgency is degraded");
                Vec::new()
            }
        };
        let active: Option<HyprWorkspace> = match self.hypr.query_json("j/activeworkspace").await {
            Ok(active) => Some(active),
            Err(error) => {
                tracing::debug!(%error, "Hyprland active workspace query failed");
                None
            }
        };

        let (workspaces, monitors, clients, focused) =
            build_workspace_state(&monitors, &workspaces, active.as_ref(), &clients);

        let mut state = self.state.lock().await;
        state.replace(workspaces, monitors, clients, focused);
        Ok(state.clone())
    }

    /// Asks Hyprland to focus the workspace. A rejected dispatch is an
    /// error; focus is not set here but follows from the compositor's events.
    async fn activate(&self, workspace: &str) -> Result<(), BackendError> {
        let selector = self.selector(workspace).await;
        self.hypr
            .dispatch(Dispatch::FocusWorkspace(&selector))
            .await
    }

    async fn watch(&self, events: Sender<WorkspaceBackendEvent>) -> Result<(), BackendError> {
        let mut hypr_events = self.hypr.events();
        let mut state = self.hypr.state();
        let mut unknown = HashSet::new();
        // A burst of events (a window opening sends several) becomes one read
        // `REFRESH_DELAY` after its first event.
        let mut refresh_at: Option<Instant> = None;
        // Urgent clients the state does not know yet; retried after the
        // pending refresh, which may add them.
        let mut pending_urgent: Vec<String> = Vec::new();

        // Subscribed above, so no event between this read and the loop is
        // lost. A `Connected` that arrives later resyncs again.
        if !self.refresh_and_emit(&events).await? {
            return Ok(());
        }

        loop {
            if *state.borrow_and_update() == HyprlandState::Lost {
                return Err(BackendError::Unavailable(
                    "Hyprland event socket lost".to_string(),
                ));
            }

            tokio::select! {
                changed = state.changed() => {
                    if changed.is_err() {
                        return Err(BackendError::Unavailable(
                            "Hyprland event socket lost".to_string(),
                        ));
                    }
                }
                () = sleep_until(refresh_at.unwrap_or_else(Instant::now)), if refresh_at.is_some() => {
                    refresh_at = None;
                    match self.refresh_and_emit(&events).await {
                        Ok(true) => {}
                        Ok(false) => return Ok(()),
                        // Keep the last state; the next event retries. Only a
                        // lost event stream ends the watch.
                        Err(error) => {
                            tracing::warn!(%error, "workspace refresh failed; keeping the last state");
                            continue;
                        }
                    }
                    for address in std::mem::take(&mut pending_urgent) {
                        if self.emit_urgent(&address, &events).await == Some(false) {
                            return Ok(());
                        }
                    }
                }
                received = hypr_events.recv() => {
                    match received {
                        Ok(event) => match classify(&event) {
                            EventEffect::Refresh => {
                                refresh_at.get_or_insert_with(|| Instant::now() + REFRESH_DELAY);
                            }
                            EventEffect::Urgent(address) => {
                                match self.emit_urgent(address, &events).await {
                                    Some(false) => return Ok(()),
                                    Some(true) => {}
                                    None if refresh_at.is_some() => {
                                        pending_urgent.push(address.to_string());
                                    }
                                    None => {}
                                }
                            }
                            EventEffect::Ignore => {
                                if let HyprlandEvent::Unknown { name, .. } = &event {
                                    if unknown.insert(name.clone()) {
                                        tracing::debug!(event = %name, "ignoring unsupported Hyprland event");
                                    }
                                }
                            }
                        },
                        Err(RecvError::Lagged(_)) => {
                            tracing::debug!("workspace event stream lagged; resyncing");
                            refresh_at.get_or_insert_with(Instant::now);
                        }
                        Err(RecvError::Closed) => {
                            return Err(BackendError::Unavailable(
                                "Hyprland event socket lost".to_string(),
                            ));
                        }
                    }
                }
            }
        }
    }
}

/// How long a burst of events may wait before the one read it causes.
const REFRESH_DELAY: Duration = Duration::from_millis(16);

enum EventEffect<'a> {
    Refresh,
    Urgent(&'a str),
    Ignore,
}

/// Sorts events by whether they can change the workspace list, the monitor
/// view, focus or the client map used for urgency.
fn classify(event: &HyprlandEvent) -> EventEffect<'_> {
    match event {
        HyprlandEvent::Workspace { .. }
        | HyprlandEvent::FocusedMonitor { .. }
        | HyprlandEvent::CreateWorkspace { .. }
        | HyprlandEvent::DestroyWorkspace { .. }
        | HyprlandEvent::MoveWorkspace { .. }
        | HyprlandEvent::RenameWorkspace { .. }
        | HyprlandEvent::OpenWindow { .. }
        | HyprlandEvent::CloseWindow { .. }
        | HyprlandEvent::MoveWindow { .. }
        | HyprlandEvent::MonitorAdded { .. }
        | HyprlandEvent::MonitorRemoved { .. }
        | HyprlandEvent::ConfigReloaded
        | HyprlandEvent::Connected => EventEffect::Refresh,
        HyprlandEvent::Urgent { address } => EventEffect::Urgent(address),
        // Special workspaces are not shown; titles, floating, fullscreen,
        // the active window, submaps and layouts are not part of the model.
        HyprlandEvent::ActiveSpecial { .. }
        | HyprlandEvent::ActiveWindow { .. }
        | HyprlandEvent::ChangeFloatingMode { .. }
        | HyprlandEvent::Fullscreen { .. }
        | HyprlandEvent::WindowTitle { .. }
        | HyprlandEvent::Submap { .. }
        | HyprlandEvent::ActiveLayout { .. }
        | HyprlandEvent::Unknown { .. } => EventEffect::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_floating_and_fullscreen_events_do_not_refresh() {
        for line in [
            "windowtitlev2>>abc,title",
            "changefloatingmode>>abc,1",
            "fullscreen>>1",
            "activewindowv2>>abc",
            "activespecial>>special:magic,DP-1",
            "somefutureevent>>x",
        ] {
            let event = crate::hyprland::parse_event(line).unwrap();
            assert!(matches!(classify(&event), EventEffect::Ignore), "{line}");
        }
    }

    #[test]
    fn workspace_and_window_events_refresh() {
        for line in [
            "workspacev2>>1,1",
            "focusedmon>>DP-1,1",
            "createworkspacev2>>2,2",
            "openwindow>>abc,1,kitty,term",
            "movewindowv2>>abc,2,2",
            "configreloaded>>",
        ] {
            let event = crate::hyprland::parse_event(line).unwrap();
            assert!(matches!(classify(&event), EventEffect::Refresh), "{line}");
        }
    }
}

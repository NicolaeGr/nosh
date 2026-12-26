use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use futures_util::stream::{select_all, SelectAll};
use futures_util::StreamExt;
use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use zbus::proxy::OwnerChangedStream;
use zbus::proxy::SignalStream;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Proxy, Signature};

use crate::backoff::{Backoff, RetryPolicy};
use crate::error::BackendError;
use crate::event::Emitter;
use crate::properties::PropertyValue;
use crate::service::{seed, stop_task, wait_or_closed};
use crate::tray::focus::{HyprlandFocus, WindowFocus, WindowFocusRef, WindowHint};
use crate::tray::icon::{pick_pixmap, IconCache, PIXMAP_TARGET_SIZE};
use crate::tray::menu::{DbusMenuClient, MENU_TIMEOUT};
use crate::tray::model::IconPixmap;
use crate::tray::model::{TrayCategory, TrayItemModel, TrayMenu, TrayStatus};
use crate::tray::registration::Registration;
use crate::tray::watcher::bus_name_has_owner;
use crate::tray::watcher::{
    default_candidates, TrayCandidate, WatcherBackendRef, WatcherChange, WatcherSession,
};
use crate::tray::TrayCommand;
use crate::tray::TrayEvent;

pub const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

const COMMAND_CAPACITY: usize = 32;

const FOCUS_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct TrayServiceConfig {
    pub retry: RetryPolicy,
    pub stable_connection: Duration,
    pub debounce: Duration,
    pub item_timeout: Duration,
    pub menu_timeout: Duration,
}

impl Default for TrayServiceConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            stable_connection: Duration::from_secs(5),
            debounce: Duration::from_millis(50),
            item_timeout: Duration::from_secs(2),
            menu_timeout: MENU_TIMEOUT,
        }
    }
}

pub struct TrayService {
    candidates: Vec<TrayCandidate>,
    config: TrayServiceConfig,
    focus: Option<WindowFocusRef>,
}

impl TrayService {
    pub fn from_env() -> Self {
        Self::from_env_with(TrayServiceConfig::default())
    }

    pub fn from_env_with(config: TrayServiceConfig) -> Self {
        let mut service = Self::with_candidates(default_candidates(), config);
        service.focus = HyprlandFocus::from_env().map(|focus| Arc::new(focus) as WindowFocusRef);
        service
    }

    pub fn with_candidates(candidates: Vec<TrayCandidate>, config: TrayServiceConfig) -> Self {
        Self {
            candidates,
            config,
            focus: None,
        }
    }

    pub fn with_focus(mut self, focus: Option<WindowFocusRef>) -> Self {
        self.focus = focus;
        self
    }

    pub async fn run(self, commands: Receiver<TrayCommand>, events: impl Into<Emitter<TrayEvent>>) {
        let events = events.into();
        let mut backoff = Backoff::new(self.config.retry, seed());
        let focus = self.focus.clone();

        loop {
            if commands.is_closed() || events.is_closed() {
                return;
            }

            let Some(session) = self.start_session().await else {
                tracing::debug!("no tray watcher backend is available");
                if report_unavailable(&events).await.is_err() {
                    return;
                }
                let delay = backoff.next_delay();
                if wait_or_closed(&commands, delay).await {
                    return;
                }
                continue;
            };

            if announce_session(&events, session.name).await.is_err() {
                return;
            }

            let connected_at = Instant::now();
            if run_session(session, &commands, &events, &self.config, focus.clone())
                .await
                .is_err()
            {
                return;
            }

            if report_unavailable(&events).await.is_err() {
                return;
            }

            if connected_at.elapsed() >= self.config.stable_connection {
                backoff.reset();
            }
            let delay = backoff.next_delay();
            tracing::debug!(?delay, "reconnecting the tray watcher");
            if wait_or_closed(&commands, delay).await {
                return;
            }
        }
    }

    async fn start_session(&self) -> Option<WatcherSession> {
        for candidate in &self.candidates {
            let backend: WatcherBackendRef = candidate.create();
            if let Err(error) = backend.probe().await {
                tracing::debug!(
                    backend = candidate.name,
                    %error,
                    "tray backend probe failed"
                );
                continue;
            }

            match backend.start().await {
                Ok(session) => {
                    tracing::info!(backend = session.name, "selected tray backend");
                    return Some(session);
                }
                Err(error) => {
                    tracing::debug!(
                        backend = candidate.name,
                        %error,
                        "tray backend failed to start"
                    );
                }
            }
        }

        None
    }
}

async fn run_session(
    session: WatcherSession,
    commands: &Receiver<TrayCommand>,
    events: &Emitter<TrayEvent>,
    config: &TrayServiceConfig,
    focus: Option<WindowFocusRef>,
) -> Result<(), ()> {
    let WatcherSession {
        name: backend,
        connection,
        changes,
        mut task,
    } = session;

    let (item_events_tx, item_events) = async_channel::unbounded();
    let icons = Arc::new(IconCache::default());
    let mut items: BTreeMap<String, ItemRuntime> = BTreeMap::new();
    let mut visible: HashSet<String> = HashSet::new();
    // Tags each item task, so events a stopped task queued before it was
    // removed cannot bring its item back.
    let mut next_generation: u64 = 0;

    loop {
        tokio::select! {
            change = changes.recv() => {
                match change {
                    Ok(WatcherChange::Registered(registration)) => {
                        let item_id = registration.item_id();
                        if items.contains_key(&item_id) {
                            continue;
                        }

                        // An item can register once with its well-known name and
                        // once with its unique name plus a path. Resolve both to
                        // the same owner so only one button appears.
                        let dedupe_key = tokio::time::timeout(
                            config.item_timeout,
                            registration_key(&connection, &registration),
                        )
                        .await
                        .unwrap_or_else(|_| dedupe_key(None, &registration));
                        if items
                            .values()
                            .any(|runtime| runtime.dedupe_key == dedupe_key)
                        {
                            tracing::debug!(item_id, "ignoring a duplicate tray registration");
                            continue;
                        }

                        next_generation += 1;
                        let generation = next_generation;
                        let (command_tx, command_rx) = async_channel::bounded(COMMAND_CAPACITY);
                        let item_task = tokio::spawn(run_item(
                            connection.clone(),
                            registration.clone(),
                            command_rx,
                            ItemEvents {
                                generation,
                                sender: item_events_tx.clone(),
                            },
                            config.clone(),
                            Arc::clone(&icons),
                            focus.clone(),
                        ));
                        items.insert(
                            item_id,
                            ItemRuntime {
                                generation,
                                dedupe_key,
                                command_tx,
                                task: item_task,
                            },
                        );
                    }
                    Ok(WatcherChange::Unregistered(item_id)) => {
                        remove_item(&item_id, &mut items, &mut visible, events).await?;
                    }
                    Err(_) => break,
                }
            }
            command = commands.recv() => {
                match command {
                    Ok(command) => route_command(command, &items),
                    Err(_) => return Err(()),
                }
            }
            event = item_events.recv() => {
                let Ok((generation, event)) = event else { break };
                if !is_current(&items, generation, &event) {
                    continue;
                }
                apply_item_event(event, &mut items, &mut visible, events).await?;
            }
            _ = &mut task => {
                tracing::debug!(backend, "the tray watcher session ended");
                break;
            }
        }
    }

    for (_, mut runtime) in std::mem::take(&mut items) {
        stop_task(&mut runtime.task).await;
    }

    Ok(())
}

fn is_current(
    items: &BTreeMap<String, ItemRuntime>,
    generation: u64,
    event: &TrayItemEvent,
) -> bool {
    items
        .get(event.item_id())
        .is_some_and(|runtime| runtime.generation == generation)
}

async fn apply_item_event(
    event: TrayItemEvent,
    items: &mut BTreeMap<String, ItemRuntime>,
    visible: &mut HashSet<String>,
    events: &Emitter<TrayEvent>,
) -> Result<(), ()> {
    match event {
        TrayItemEvent::Added { item, menu } => {
            visible.insert(item.item_id.clone());
            if events
                .send(TrayEvent::ItemAdded { item, menu })
                .await
                .is_err()
            {
                return Err(());
            }
        }
        TrayItemEvent::Updated(item) => {
            visible.insert(item.item_id.clone());
            if events.send(TrayEvent::ItemUpdated { item }).await.is_err() {
                return Err(());
            }
        }
        TrayItemEvent::Menu { item_id, menu } => {
            if events
                .send(TrayEvent::MenuUpdated { item_id, menu })
                .await
                .is_err()
            {
                return Err(());
            }
        }
        TrayItemEvent::Removed(item_id) => {
            remove_item(&item_id, items, visible, events).await?;
        }
    }

    Ok(())
}

async fn remove_item(
    item_id: &str,
    items: &mut BTreeMap<String, ItemRuntime>,
    visible: &mut HashSet<String>,
    events: &Emitter<TrayEvent>,
) -> Result<(), ()> {
    if let Some(mut runtime) = items.remove(item_id) {
        stop_task(&mut runtime.task).await;
    }

    if visible.remove(item_id)
        && events
            .send(TrayEvent::ItemRemoved {
                item_id: item_id.to_string(),
            })
            .await
            .is_err()
    {
        return Err(());
    }

    Ok(())
}

fn route_command(command: TrayCommand, items: &BTreeMap<String, ItemRuntime>) {
    let (item_id, item_command) = match command {
        TrayCommand::Activate { item_id, x, y } => (item_id, TrayItemCommand::Activate { x, y }),
        TrayCommand::SecondaryActivate { item_id, x, y } => {
            (item_id, TrayItemCommand::SecondaryActivate { x, y })
        }
        TrayCommand::ContextMenu { item_id, x, y } => {
            (item_id, TrayItemCommand::ContextMenu { x, y })
        }
        TrayCommand::Scroll {
            item_id,
            delta,
            horizontal,
        } => (item_id, TrayItemCommand::Scroll { delta, horizontal }),
        TrayCommand::MenuAboutToShow { item_id } => (item_id, TrayItemCommand::MenuAboutToShow),
        TrayCommand::MenuEvent {
            item_id,
            menu_id,
            event,
        } => (item_id, TrayItemCommand::MenuEvent { menu_id, event }),
    };

    let Some(runtime) = items.get(&item_id) else {
        tracing::debug!(item_id, "a tray command arrived for a missing item");
        return;
    };
    if let Err(error) = runtime.command_tx.try_send(item_command) {
        tracing::debug!(%error, item_id, "a tray item command was dropped");
    }
}

async fn announce_session(events: &Emitter<TrayEvent>, backend: &'static str) -> Result<(), ()> {
    if events
        .send(TrayEvent::BackendChanged { backend })
        .await
        .is_err()
    {
        return Err(());
    }
    emit_snapshot(events, &[]).await
}

async fn emit_snapshot(events: &Emitter<TrayEvent>, models: &[TrayItemModel]) -> Result<(), ()> {
    events
        .send(TrayEvent::Snapshot(models.to_vec()))
        .await
        .map_err(|_| ())
}

async fn report_unavailable(events: &Emitter<TrayEvent>) -> Result<(), ()> {
    events.send(TrayEvent::Unavailable).await.map_err(|_| ())
}

struct ItemRuntime {
    generation: u64,
    dedupe_key: String,
    command_tx: Sender<TrayItemCommand>,
    task: tokio::task::JoinHandle<()>,
}

async fn registration_key(connection: &Connection, registration: &Registration) -> String {
    let owner = match zbus::fdo::DBusProxy::new(connection).await {
        Ok(dbus) => match zbus::names::BusName::try_from(registration.bus_name.clone()) {
            Ok(name) => dbus
                .get_name_owner(name)
                .await
                .ok()
                .map(|owner| owner.as_str().to_string()),
            Err(_) => None,
        },
        Err(_) => None,
    };

    dedupe_key(owner.as_deref(), registration)
}

fn dedupe_key(owner: Option<&str>, registration: &Registration) -> String {
    format!(
        "{}{}",
        owner.unwrap_or(&registration.bus_name),
        registration.object_path
    )
}

#[derive(Debug, Clone)]
enum TrayItemCommand {
    Activate { x: i32, y: i32 },
    SecondaryActivate { x: i32, y: i32 },
    ContextMenu { x: i32, y: i32 },
    Scroll { delta: i32, horizontal: bool },
    MenuAboutToShow,
    MenuEvent { menu_id: i32, event: String },
}

#[derive(Debug)]
enum TrayItemEvent {
    Added {
        item: TrayItemModel,
        menu: Option<TrayMenu>,
    },
    Updated(TrayItemModel),
    Menu {
        item_id: String,
        menu: Option<TrayMenu>,
    },
    Removed(String),
}

impl TrayItemEvent {
    fn item_id(&self) -> &str {
        match self {
            Self::Added { item, .. } | Self::Updated(item) => &item.item_id,
            Self::Menu { item_id, .. } | Self::Removed(item_id) => item_id,
        }
    }
}

#[derive(Clone)]
struct ItemEvents {
    generation: u64,
    sender: Sender<(u64, TrayItemEvent)>,
}

impl ItemEvents {
    async fn send(&self, event: TrayItemEvent) -> Result<(), ()> {
        self.sender
            .send((self.generation, event))
            .await
            .map_err(|_| ())
    }
}

/// Runs one item proxy until the item leaves the bus or the service stops.
///
/// A failed or slow property read keeps the last model and is retried with a
/// backoff. Only the owner leaving the bus removes the item.
async fn run_item(
    connection: Connection,
    registration: Registration,
    commands: Receiver<TrayItemCommand>,
    events: ItemEvents,
    config: TrayServiceConfig,
    icons: Arc<IconCache>,
    focus: Option<WindowFocusRef>,
) {
    let item_id = registration.item_id();

    let proxy = match Proxy::new_owned(
        connection.clone(),
        registration.bus_name.clone(),
        registration.object_path.clone(),
        ITEM_INTERFACE.to_string(),
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(error) => {
            tracing::debug!(item_id, %error, "a tray item proxy could not be created");
            let _ = events.send(TrayItemEvent::Removed(item_id)).await;
            return;
        }
    };

    let mut owner_changed = match proxy.receive_owner_changed().await {
        Ok(stream) => Some(stream),
        Err(error) => {
            tracing::debug!(item_id, %error, "cannot watch a tray item owner");
            None
        }
    };
    let signal_list = item_signal_streams(&proxy).await;
    let mut signals = (!signal_list.is_empty()).then(|| select_all(signal_list));

    // The owner may have left before the subscription was in place.
    if bus_name_has_owner(&connection, &registration.bus_name).await == Some(false) {
        let _ = events.send(TrayItemEvent::Removed(item_id)).await;
        return;
    }

    let mut backoff = Backoff::new(config.retry, seed());
    let mut model = loop {
        match read_model(&connection, &registration, &icons, config.item_timeout).await {
            Ok(model) => break model,
            Err(error) => {
                let delay = backoff.next_delay();
                tracing::debug!(item_id, %error, ?delay, "a tray item read failed, retrying");
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    owner = next_owner(&mut owner_changed) => {
                        if !matches!(owner, Some(Some(_))) {
                            let _ = events.send(TrayItemEvent::Removed(item_id)).await;
                            return;
                        }
                    }
                }
            }
        }
    };
    backoff.reset();

    let menu_client = match model.menu_path.as_deref() {
        Some(path) if !path.is_empty() && path != "/" => DbusMenuClient::new(
            &connection,
            &registration.bus_name,
            path,
            config.menu_timeout,
        )
        .await
        .ok(),
        _ => None,
    };

    // Subscribe before the first read, so a change in between is not missed.
    let mut menu_signals = match &menu_client {
        Some(client) => {
            let list = menu_signal_streams(client).await;
            (!list.is_empty()).then(|| select_all(list))
        }
        None => None,
    };

    if events
        .send(TrayItemEvent::Added {
            item: model.clone(),
            menu: None,
        })
        .await
        .is_err()
    {
        return;
    }

    let mut menu = match &menu_client {
        Some(client) => {
            client.about_to_show().await;
            client.layout().await
        }
        None => None,
    };
    if menu.is_some()
        && events
            .send(TrayItemEvent::Menu {
                item_id: item_id.clone(),
                menu: menu.clone(),
            })
            .await
            .is_err()
    {
        return;
    }

    let mut refresh_at: Option<Instant> = None;
    let mut menu_refresh_at: Option<Instant> = None;

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Ok(command) => {
                        handle_item_command(
                            command,
                            ItemContext {
                                proxy: &proxy,
                                menu_client: &menu_client,
                                menu: &mut menu,
                                item_id: &item_id,
                                events: &events,
                                model: &model,
                                focus: focus.as_deref(),
                                timeout: config.item_timeout,
                            },
                        )
                        .await;
                    }
                    Err(_) => break,
                }
            }
            signal = next_message(&mut signals) => {
                let Some(_) = signal else { break };
                // Signals that arrive before the read are merged into it.
                refresh_at.get_or_insert_with(|| Instant::now() + config.debounce);
            }
            _ = sleep_until(refresh_at), if refresh_at.is_some() => {
                match read_model(&connection, &registration, &icons, config.item_timeout).await {
                    Ok(updated) => {
                        refresh_at = None;
                        backoff.reset();
                        if updated != model {
                            model = updated;
                            if events
                                .send(TrayItemEvent::Updated(model.clone()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        let delay = backoff.next_delay();
                        tracing::debug!(item_id, %error, ?delay, "a tray item read failed, retrying");
                        refresh_at = Some(Instant::now() + delay);
                    }
                }
            }
            owner = next_owner(&mut owner_changed) => {
                match owner {
                    Some(Some(_)) => {}
                    Some(None) | None => break,
                }
            }
            message = next_message(&mut menu_signals) => {
                let Some(message) = message else { break };
                if handle_menu_message(&message, &mut menu, &item_id, &events).await {
                    // Layout signals that arrive before the read are merged
                    // into it.
                    menu_refresh_at.get_or_insert_with(|| Instant::now() + config.debounce);
                }
            }
            _ = sleep_until(menu_refresh_at), if menu_refresh_at.is_some() => {
                menu_refresh_at = None;
                if let Some(fresh) = match &menu_client {
                    Some(client) => client.layout().await,
                    None => None,
                } {
                    if menu.as_ref() != Some(&fresh) {
                        menu = Some(fresh.clone());
                        let _ = events
                            .send(TrayItemEvent::Menu {
                                item_id: item_id.clone(),
                                menu: Some(fresh),
                            })
                            .await;
                    }
                }
            }
        }
    }

    let _ = events.send(TrayItemEvent::Removed(item_id)).await;
}

struct ItemContext<'a> {
    proxy: &'a Proxy<'static>,
    menu_client: &'a Option<DbusMenuClient>,
    menu: &'a mut Option<TrayMenu>,
    item_id: &'a str,
    events: &'a ItemEvents,
    model: &'a TrayItemModel,
    focus: Option<&'a dyn WindowFocus>,
    timeout: Duration,
}

async fn handle_item_command(command: TrayItemCommand, context: ItemContext<'_>) {
    let ItemContext {
        proxy,
        menu_client,
        menu,
        item_id,
        events,
        model,
        focus,
        timeout,
    } = context;

    match command {
        TrayItemCommand::Activate { x, y } => {
            if let Some(focus) = focus {
                if focus_window(focus, proxy.connection(), model, timeout).await {
                    return;
                }
            }

            call_item(proxy, item_id, timeout, "Activate", x, y).await;
        }
        TrayItemCommand::SecondaryActivate { x, y } => {
            call_item(proxy, item_id, timeout, "SecondaryActivate", x, y).await;
        }
        TrayItemCommand::ContextMenu { x, y } => {
            call_item(proxy, item_id, timeout, "ContextMenu", x, y).await;
        }
        TrayItemCommand::Scroll { delta, horizontal } => {
            let orientation = if horizontal { "horizontal" } else { "vertical" };
            match tokio::time::timeout(timeout, proxy.call_method("Scroll", &(delta, orientation)))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::debug!(%error, item_id, "a tray item Scroll call failed")
                }
                Err(_) => tracing::debug!(item_id, "a tray item Scroll call timed out"),
            }
        }
        TrayItemCommand::MenuAboutToShow => {
            if let Some(client) = menu_client {
                client.about_to_show().await;
                if let Some(fresh) = client
                    .layout()
                    .await
                    .filter(|fresh| menu.as_ref() != Some(fresh))
                {
                    *menu = Some(fresh.clone());
                    let _ = events
                        .send(TrayItemEvent::Menu {
                            item_id: item_id.to_string(),
                            menu: Some(fresh),
                        })
                        .await;
                }
            }
        }
        TrayItemCommand::MenuEvent { menu_id, event } => {
            if let Some(client) = menu_client {
                client.send_event(menu_id, &event).await;
            }
        }
    }
}

async fn call_item(
    proxy: &Proxy<'static>,
    item_id: &str,
    timeout: Duration,
    method: &'static str,
    x: i32,
    y: i32,
) {
    match tokio::time::timeout(timeout, proxy.call_method(method, &(x, y))).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => tracing::debug!(%error, item_id, method, "a tray item call failed"),
        Err(_) => tracing::debug!(item_id, method, "a tray item call timed out"),
    }
}

async fn handle_menu_message(
    message: &zbus::Message,
    menu: &mut Option<TrayMenu>,
    item_id: &str,
    events: &ItemEvents,
) -> bool {
    let member = message
        .header()
        .member()
        .map(|member| member.as_str().to_string())
        .unwrap_or_default();

    match member.as_str() {
        "LayoutUpdated" => {
            let revision = message
                .body()
                .deserialize::<(u32, i32)>()
                .map(|(revision, _parent)| revision)
                .ok();
            layout_is_stale(menu.as_ref(), revision)
        }
        "ItemsPropertiesUpdated" => {
            let Ok((updated, removed)) = message.body().deserialize::<(
                Vec<(i32, HashMap<String, OwnedVariant>)>,
                Vec<(i32, Vec<String>)>,
            )>() else {
                return false;
            };

            let Some(current) = menu.as_mut() else {
                return true;
            };
            let changed = current.apply_updates(&updated) | current.apply_removed(&removed);
            if changed {
                let snapshot = current.clone();
                let _ = events
                    .send(TrayItemEvent::Menu {
                        item_id: item_id.to_string(),
                        menu: Some(snapshot),
                    })
                    .await;
            }
            false
        }
        _ => false,
    }
}

/// Whether a `LayoutUpdated` with `revision` makes the held menu stale. A
/// revision the menu already has is skipped; zero, or one that cannot be
/// read, always refetches, since some items never count revisions.
fn layout_is_stale(menu: Option<&TrayMenu>, revision: Option<u32>) -> bool {
    match (menu, revision) {
        (Some(menu), Some(revision)) if revision != 0 => revision > menu.revision,
        _ => true,
    }
}

async fn read_model(
    connection: &Connection,
    registration: &Registration,
    icons: &IconCache,
    timeout: Duration,
) -> Result<TrayItemModel, BackendError> {
    let read = async {
        let properties = Proxy::new_owned(
            connection.clone(),
            registration.bus_name.clone(),
            registration.object_path.clone(),
            PROPERTIES_INTERFACE.to_string(),
        )
        .await
        .map_err(unavailable)?;

        let values: TrayProperties = properties
            .call("GetAll", &(ITEM_INTERFACE,))
            .await
            .map_err(unavailable)?;

        Ok::<_, BackendError>(values)
    };

    let values = tokio::time::timeout(timeout, read)
        .await
        .map_err(|_| BackendError::Unavailable("a tray item property read timed out".into()))??;

    Ok(model_from_properties(registration, values, icons))
}

type PixmapSource = (i32, i32, Vec<u8>);
type RawToolTipTuple = (String, Vec<PixmapSource>, String, String);

/// The StatusNotifierItem properties `model_from_properties` reads.
///
/// Deserializing the whole `GetAll` reply as `HashMap<String, OwnedVariant>`
/// makes zbus store every byte of an icon pixmap as a separate variant, which
/// turns a 64 KiB icon into several megabytes of allocations. This type reads
/// each wanted property directly into its concrete type and skips the rest
/// without allocating, while still accepting missing or mistyped properties.
#[derive(Debug, Default)]
struct TrayProperties {
    id: Option<String>,
    title: Option<String>,
    status: Option<String>,
    category: Option<String>,
    tooltip: Option<RawToolTip>,
    icon_theme_path: Option<String>,
    icon_name: Option<String>,
    icon_pixmap: Option<Vec<PixmapSource>>,
    attention_icon_name: Option<String>,
    attention_icon_pixmap: Option<Vec<PixmapSource>>,
    menu: Option<OwnedObjectPath>,
    is_item_menu: Option<bool>,
}

#[derive(Debug)]
struct RawToolTip {
    title: String,
    description: String,
}

impl zbus::Type for RawToolTip {
    const SIGNATURE: &'static Signature = RawToolTipTuple::SIGNATURE;
}

impl<'de> Deserialize<'de> for RawToolTip {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ToolTipVisitor;

        impl<'de> Visitor<'de> for ToolTipVisitor {
            type Value = RawToolTip;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a StatusNotifierItem tooltip")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let _: IgnoredAny = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let _: IgnoredAny = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                let title: String = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(2, &self))?;
                let description: String = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(3, &self))?;
                Ok(RawToolTip { title, description })
            }
        }

        deserializer.deserialize_tuple(4, ToolTipVisitor)
    }
}

impl zbus::Type for TrayProperties {
    const SIGNATURE: &'static Signature = <HashMap<String, OwnedVariant>>::SIGNATURE;
}

impl<'de> Deserialize<'de> for TrayProperties {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PropertiesVisitor;

        impl<'de> Visitor<'de> for PropertiesVisitor {
            type Value = TrayProperties;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a StatusNotifierItem property map")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut properties = TrayProperties::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "Id" => properties.id = map.next_value::<PropertyValue<String>>()?.0,
                        "Title" => properties.title = map.next_value::<PropertyValue<String>>()?.0,
                        "Status" => {
                            properties.status = map.next_value::<PropertyValue<String>>()?.0
                        }
                        "Category" => {
                            properties.category = map.next_value::<PropertyValue<String>>()?.0
                        }
                        "ToolTip" => {
                            properties.tooltip = map.next_value::<PropertyValue<RawToolTip>>()?.0
                        }
                        "IconThemePath" => {
                            properties.icon_theme_path =
                                map.next_value::<PropertyValue<String>>()?.0
                        }
                        "IconName" => {
                            properties.icon_name = map.next_value::<PropertyValue<String>>()?.0
                        }
                        "IconPixmap" => {
                            properties.icon_pixmap =
                                map.next_value::<PropertyValue<Vec<PixmapSource>>>()?.0
                        }
                        "AttentionIconName" => {
                            properties.attention_icon_name =
                                map.next_value::<PropertyValue<String>>()?.0
                        }
                        "AttentionIconPixmap" => {
                            properties.attention_icon_pixmap =
                                map.next_value::<PropertyValue<Vec<PixmapSource>>>()?.0
                        }
                        "Menu" => {
                            properties.menu = map.next_value::<PropertyValue<OwnedObjectPath>>()?.0
                        }
                        "ItemIsMenu" => {
                            properties.is_item_menu = map.next_value::<PropertyValue<bool>>()?.0
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(properties)
            }
        }

        deserializer.deserialize_map(PropertiesVisitor)
    }
}

async fn focus_window(
    focus: &dyn WindowFocus,
    connection: &Connection,
    model: &TrayItemModel,
    timeout: Duration,
) -> bool {
    let timeout = timeout.min(FOCUS_TIMEOUT);
    let pid = connection_pid(connection, &model.bus_name, timeout).await;
    let hint = WindowHint::from_model(model, pid);

    match tokio::time::timeout(timeout, focus.focus(&hint)).await {
        Ok(Ok(focused)) => focused,
        Ok(Err(error)) => {
            tracing::debug!(%error, "a tray window lookup failed");
            false
        }
        Err(_) => {
            tracing::debug!("a tray window lookup timed out");
            false
        }
    }
}

async fn connection_pid(connection: &Connection, bus_name: &str, timeout: Duration) -> Option<u32> {
    let name = zbus::names::BusName::try_from(bus_name.to_string()).ok()?;
    let proxy = tokio::time::timeout(timeout, zbus::fdo::DBusProxy::new(connection))
        .await
        .ok()?
        .ok()?;
    tokio::time::timeout(timeout, proxy.get_connection_unix_process_id(name))
        .await
        .ok()?
        .ok()
}

fn model_from_properties(
    registration: &Registration,
    values: TrayProperties,
    icons: &IconCache,
) -> TrayItemModel {
    let TrayProperties {
        id,
        title,
        status,
        category,
        tooltip,
        icon_theme_path,
        icon_name,
        icon_pixmap,
        attention_icon_name,
        attention_icon_pixmap,
        menu,
        is_item_menu,
    } = values;

    let id = id.unwrap_or_default();
    let title = title.unwrap_or_default();
    let status = TrayStatus::parse(status.as_deref().unwrap_or_default());
    let category = TrayCategory::parse(category.as_deref().unwrap_or_default());

    let (tooltip_title, tooltip_description) = match tooltip {
        Some(tooltip) => (
            if tooltip.title.is_empty() {
                title.clone()
            } else {
                tooltip.title
            },
            tooltip.description,
        ),
        None => (title.clone(), String::new()),
    };

    let icon_theme_path = icon_theme_path
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);

    let normal_name = icon_name.filter(|name| !name.is_empty());
    let (icon_name, icon_pixmap) = if status == TrayStatus::NeedsAttention {
        let attention_name = attention_icon_name.filter(|name| !name.is_empty());
        if let Some(name) = attention_name {
            (Some(name), None)
        } else if let Some(pixmap) = attention_icon_pixmap
            .as_deref()
            .and_then(|pixmaps| pick_pixmap(pixmaps, PIXMAP_TARGET_SIZE))
        {
            (None, Some(pixmap))
        } else {
            decode_icon(normal_name, icon_pixmap.as_deref())
        }
    } else {
        decode_icon(normal_name, icon_pixmap.as_deref())
    };

    let icon_file = icon_name
        .as_deref()
        .and_then(|name| resolve_icon_file(name, icon_theme_path.as_deref(), icons));

    let menu_path = menu
        .map(|path| path.as_str().to_string())
        .filter(|path| !path.is_empty() && path != "/");
    let is_menu = is_item_menu.unwrap_or(false);

    TrayItemModel {
        item_id: registration.item_id(),
        bus_name: registration.bus_name.clone(),
        object_path: registration.object_path.clone(),
        id,
        title,
        status,
        category,
        tooltip_title,
        tooltip_description,
        icon_name,
        icon_theme_path,
        icon_pixmap,
        icon_file,
        menu_path,
        is_menu,
    }
}

fn decode_icon(
    name: Option<String>,
    pixmaps: Option<&[PixmapSource]>,
) -> (Option<String>, Option<IconPixmap>) {
    if name.is_some() {
        return (name, None);
    }
    let pixmap = pixmaps.and_then(|pixmaps| pick_pixmap(pixmaps, PIXMAP_TARGET_SIZE));
    (None, pixmap)
}

fn resolve_icon_file(name: &str, theme_path: Option<&Path>, icons: &IconCache) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() && path.is_file() {
        return Some(path.to_path_buf());
    }

    icons.find(theme_path?, name)
}

async fn item_signal_streams(proxy: &Proxy<'static>) -> Vec<SignalStream<'static>> {
    let mut streams = Vec::new();
    for name in [
        "NewTitle",
        "NewIcon",
        "NewAttentionIcon",
        "NewOverlayIcon",
        "NewToolTip",
        "NewStatus",
    ] {
        if let Ok(stream) = proxy.receive_signal(name).await {
            streams.push(stream);
        }
    }
    streams
}

async fn menu_signal_streams(client: &DbusMenuClient) -> Vec<SignalStream<'static>> {
    let mut streams = Vec::new();
    for name in ["LayoutUpdated", "ItemsPropertiesUpdated"] {
        if let Ok(stream) = client.proxy().receive_signal(name).await {
            streams.push(stream);
        }
    }
    streams
}

async fn next_owner(stream: &mut Option<OwnerChangedStream<'static>>) -> Option<Option<String>> {
    match stream {
        Some(stream) => stream
            .next()
            .await
            .map(|owner| owner.map(|name| name.to_string())),
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

async fn next_message(
    stream: &mut Option<SelectAll<SignalStream<'static>>>,
) -> Option<zbus::Message> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

fn unavailable(error: impl std::fmt::Display) -> BackendError {
    BackendError::Unavailable(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Variant;

    fn registration() -> Registration {
        Registration {
            bus_name: ":1.42".to_string(),
            object_path: "/StatusNotifierItem".to_string(),
        }
    }

    fn value<T: Into<Variant<'static>>>(value: T) -> OwnedVariant {
        OwnedVariant::try_from(value.into()).unwrap()
    }

    fn properties(entries: &[(&str, OwnedVariant)]) -> TrayProperties {
        use zbus::wire::{serialized::Context, to_bytes, LE};

        let map: HashMap<String, OwnedVariant> = entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();
        let bytes = to_bytes(Context::new(LE, 0), &map).unwrap();
        let (properties, _): (TrayProperties, usize) = bytes.deserialize().unwrap();
        properties
    }

    #[test]
    fn item_properties_map_to_the_model() {
        let cache = IconCache::default();
        let map = properties(&[
            ("Id", value("discord")),
            ("Title", value("Discord")),
            ("Status", value("Active")),
            ("Category", value("Communications")),
            (
                "ToolTip",
                value((
                    String::new(),
                    Vec::<(i32, i32, Vec<u8>)>::new(),
                    "Discord".to_string(),
                    "Chat".to_string(),
                )),
            ),
            ("IconName", value("discord")),
            (
                "Menu",
                value(OwnedObjectPath::try_from("/MenuBar").unwrap()),
            ),
            ("ItemIsMenu", value(false)),
        ]);

        let model = model_from_properties(&registration(), map, &cache);
        assert_eq!(model.item_id, ":1.42/StatusNotifierItem");
        assert_eq!(model.id, "discord");
        assert_eq!(model.title, "Discord");
        assert_eq!(model.status, TrayStatus::Active);
        assert_eq!(model.category, TrayCategory::Communications);
        assert_eq!(model.tooltip_title, "Discord");
        assert_eq!(model.tooltip_description, "Chat");
        assert_eq!(model.icon_name.as_deref(), Some("discord"));
        assert_eq!(model.menu_path.as_deref(), Some("/MenuBar"));
        assert!(!model.is_menu);
    }

    #[test]
    fn a_root_menu_path_is_not_a_menu() {
        let cache = IconCache::default();
        let map = properties(&[("Menu", value(OwnedObjectPath::try_from("/").unwrap()))]);
        let model = model_from_properties(&registration(), map, &cache);
        assert_eq!(model.menu_path, None);
    }

    #[test]
    fn the_tooltip_falls_back_to_the_item_title() {
        let cache = IconCache::default();
        let map = properties(&[
            ("Title", value("Item")),
            (
                "ToolTip",
                value((
                    String::new(),
                    Vec::<(i32, i32, Vec<u8>)>::new(),
                    String::new(),
                    "Description".to_string(),
                )),
            ),
        ]);

        let model = model_from_properties(&registration(), map, &cache);
        assert_eq!(model.tooltip_title, "Item");
        assert_eq!(model.tooltip_description, "Description");
    }

    #[test]
    fn a_needs_attention_item_prefers_the_attention_icon() {
        let cache = IconCache::default();
        let map = properties(&[
            ("Status", value("NeedsAttention")),
            ("IconName", value("normal")),
            ("AttentionIconName", value("attention")),
        ]);

        let model = model_from_properties(&registration(), map, &cache);
        assert_eq!(model.icon_name.as_deref(), Some("attention"));
    }

    #[test]
    fn a_needs_attention_item_without_an_attention_icon_uses_the_normal_one() {
        let cache = IconCache::default();
        let map = properties(&[
            ("Status", value("NeedsAttention")),
            ("IconName", value("normal")),
        ]);

        let model = model_from_properties(&registration(), map, &cache);
        assert_eq!(model.icon_name.as_deref(), Some("normal"));
    }

    #[test]
    fn a_zero_sized_pixmap_is_ignored() {
        let cache = IconCache::default();
        let map = properties(&[
            ("IconName", value("fallback")),
            ("IconPixmap", value(vec![(0i32, 0i32, Vec::<u8>::new())])),
        ]);

        let model = model_from_properties(&registration(), map, &cache);
        assert_eq!(model.icon_name.as_deref(), Some("fallback"));
        assert!(model.icon_pixmap.is_none());
        assert_eq!(
            model.icon(),
            Some(crate::tray::model::TrayIcon::Named("fallback".to_string()))
        );
    }

    #[test]
    fn a_missing_pixmap_property_does_not_break_the_model() {
        let cache = IconCache::default();
        let map = properties(&[("Title", value("Only a title"))]);
        let model = model_from_properties(&registration(), map, &cache);
        assert!(model.icon_pixmap.is_none());
        assert_eq!(model.icon(), None);
    }

    #[test]
    fn a_named_icon_drops_the_pixmap() {
        let cache = IconCache::default();
        let map = properties(&[
            ("IconName", value("named")),
            ("IconPixmap", value(vec![(1i32, 1i32, vec![0u8; 4])])),
        ]);

        let model = model_from_properties(&registration(), map, &cache);
        assert_eq!(model.icon_name.as_deref(), Some("named"));
        assert!(model.icon_pixmap.is_none());
    }

    #[test]
    fn a_tooltip_pixmap_and_unknown_properties_are_skipped() {
        let cache = IconCache::default();
        let map = properties(&[
            (
                "ToolTip",
                value((
                    "tooltip-icon".to_string(),
                    vec![(2i32, 2i32, vec![7u8; 16])],
                    "Title".to_string(),
                    "Description".to_string(),
                )),
            ),
            (
                "OverlayIconPixmap",
                value(vec![(4i32, 4i32, vec![1u8; 64])]),
            ),
        ]);

        let model = model_from_properties(&registration(), map, &cache);
        assert_eq!(model.tooltip_title, "Title");
        assert_eq!(model.tooltip_description, "Description");
    }

    #[test]
    fn a_mistyped_property_is_ignored() {
        let cache = IconCache::default();
        let map = properties(&[("Id", value(42i32)), ("Title", value("Title"))]);

        let model = model_from_properties(&registration(), map, &cache);
        assert!(model.id.is_empty());
        assert_eq!(model.title, "Title");
    }

    fn item(id: &str) -> TrayItemModel {
        TrayItemModel {
            item_id: id.to_string(),
            bus_name: ":1.1".to_string(),
            object_path: "/StatusNotifierItem".to_string(),
            id: id.to_string(),
            title: id.to_string(),
            status: TrayStatus::default(),
            category: TrayCategory::default(),
            tooltip_title: id.to_string(),
            tooltip_description: String::new(),
            icon_name: None,
            icon_theme_path: None,
            icon_pixmap: None,
            icon_file: None,
            menu_path: None,
            is_menu: false,
        }
    }

    #[tokio::test]
    async fn events_from_a_replaced_item_task_are_not_current() {
        let (command_tx, _command_rx) = async_channel::bounded(1);
        let mut items = BTreeMap::new();
        items.insert(
            "a".to_string(),
            ItemRuntime {
                generation: 2,
                dedupe_key: "a".to_string(),
                command_tx,
                task: tokio::spawn(async {}),
            },
        );

        let event = TrayItemEvent::Updated(item("a"));
        assert!(is_current(&items, 2, &event));
        assert!(!is_current(&items, 1, &event));
        assert!(!is_current(
            &items,
            2,
            &TrayItemEvent::Removed("b".to_string())
        ));
    }

    #[test]
    fn a_layout_revision_the_menu_already_has_is_skipped() {
        let menu = TrayMenu {
            revision: 5,
            items: Vec::new(),
        };
        assert!(!layout_is_stale(Some(&menu), Some(4)));
        assert!(!layout_is_stale(Some(&menu), Some(5)));
        assert!(layout_is_stale(Some(&menu), Some(6)));
        assert!(layout_is_stale(Some(&menu), Some(0)));
        assert!(layout_is_stale(Some(&menu), None));
        assert!(layout_is_stale(None, Some(3)));
    }

    #[test]
    fn equivalent_registrations_share_a_dedupe_key() {
        let well_known = Registration {
            bus_name: "org.example.App".to_string(),
            object_path: "/StatusNotifierItem".to_string(),
        };
        let unique = Registration {
            bus_name: ":1.42".to_string(),
            object_path: "/StatusNotifierItem".to_string(),
        };

        assert_eq!(
            dedupe_key(Some(":1.42"), &well_known),
            dedupe_key(Some(":1.42"), &unique)
        );
        assert_ne!(
            dedupe_key(Some(":1.42"), &well_known),
            dedupe_key(Some(":1.43"), &unique)
        );
        assert_eq!(
            dedupe_key(None, &well_known),
            "org.example.App/StatusNotifierItem"
        );
    }
}

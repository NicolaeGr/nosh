use std::convert::Infallible;
use std::future::Future;
use std::sync::{mpsc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use tokio::task::JoinHandle;

use async_channel::{Receiver, Sender};

use crate::audio::service::{AudioService, AudioServiceConfig};
use crate::audio::AudioCommand;
use crate::auth::service::{AuthService, AuthServiceConfig};
use crate::auth::AuthCommand;
use crate::battery::service::{BatteryService, BatteryServiceConfig};
use crate::bluetooth::service::{BluetoothService, BluetoothServiceConfig};
use crate::bluetooth::BluetoothCommand;
use crate::brightness::service::{BrightnessService, BrightnessServiceConfig};
use crate::brightness::BrightnessCommand;
use crate::command::Command;
use crate::error::CoreError;
use crate::event::Event;
use crate::hyprland::{binds, Hyprland};
use crate::idle_inhibit::service::{IdleInhibitService, IdleInhibitServiceConfig};
use crate::idle_inhibit::IdleInhibitCommand;
use crate::kdeconnect::service::{KdeConnectService, KdeConnectServiceConfig};
use crate::kdeconnect::KdeConnectCommand;
use crate::media::service::{MediaService, MediaServiceConfig};
use crate::media::MediaCommand;
use crate::menu::service::{MenuService, MenuServiceConfig};
use crate::menu::MenuCommand;
use crate::monitors::service::{MonitorService, MonitorServiceConfig};
use crate::monitors::MonitorCommand;
use crate::network::service::{NetworkService, NetworkServiceConfig};
use crate::network::NetworkCommand;
use crate::notifications::service::{NotificationService, NotificationServiceConfig};
use crate::notifications::NotificationCommand;
use crate::panel_feed::{
    load_panel_feed_config, PanelFeedCommand, PanelFeedConfig, PanelFeedService,
};
use crate::polkit::service::PolkitService;
use crate::polkit::PolkitCommand;
use crate::power::model::PowerAction;
use crate::power::service::{PowerService, PowerServiceConfig};
use crate::power_profiles::service::{PowerProfilesService, PowerProfilesServiceConfig};
use crate::power_profiles::PowerProfileCommand;
use crate::session_lock::service::SessionLockService;
use crate::session_lock::SessionLockCommand;
use crate::stats::service::{SystemStatsService, SystemStatsServiceConfig};
use crate::tray::service::{TrayService, TrayServiceConfig};
use crate::tray::TrayCommand;
use crate::workspaces::service::{WorkspaceService, WorkspaceServiceConfig};
use crate::workspaces::WorkspaceCommand;

#[derive(Debug, Clone, Default)]
pub struct CoreSettings {
    pub workspaces: WorkspaceServiceConfig,
    pub monitors: MonitorServiceConfig,
    pub audio: AudioServiceConfig,
    pub brightness: BrightnessServiceConfig,
    pub battery: BatteryServiceConfig,
    pub stats: SystemStatsServiceConfig,
    pub panel_feed: PanelFeedConfig,
    pub idle_inhibit: IdleInhibitServiceConfig,
    pub power_profiles: PowerProfilesServiceConfig,
    pub network: NetworkServiceConfig,
    pub bluetooth: BluetoothServiceConfig,
    pub kdeconnect: KdeConnectServiceConfig,
    pub tray: TrayServiceConfig,
    pub media: MediaServiceConfig,
    pub menu: MenuServiceConfig,
    pub notifications: NotificationServiceConfig,
    pub auth: AuthServiceConfig,
    pub power: PowerServiceConfig,
}

/// Capacity of each service's command queue.
///
/// Commands are user actions, so a small bound is plenty. When a service falls
/// behind, its queue fills and further commands for it are dropped and logged;
/// the other services are not held up.
const COMMAND_CAPACITY: usize = 64;
/// How long the services get to finish when the shell quits. It covers the
/// grace period of the panel feed script and the last state writes.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
/// How long blocking work, such as a password check, may still hold the
/// runtime after the services have returned.
const BLOCKING_TIMEOUT: Duration = Duration::from_millis(500);

/// Handle to the core thread.
///
/// The core runs on its own Tokio runtime. The UI subscribes to events before
/// creating windows, sends commands, and never blocks waiting for a reply.
pub struct Core {
    commands: ServiceSenders,
    events: Receiver<Event>,
    /// Reports that the core thread is done. `None` after the shutdown.
    done: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Core {
    pub fn start() -> Result<Self, CoreError> {
        let mut settings = CoreSettings::default();

        match crate::paths::NoshPaths::from_env() {
            Ok(paths) => {
                match crate::menu::load_menu_config(&paths.config_dir) {
                    Ok(config) => settings.menu.menus = Some(config.menus),
                    Err(error) => tracing::error!(%error, "the menu config could not be loaded"),
                }
                match load_panel_feed_config(&paths.config_dir) {
                    Ok(config) => settings.panel_feed = config,
                    Err(error) => {
                        tracing::error!(%error, "the panel feed config could not be loaded")
                    }
                }
                settings.menu.paths = Some(paths.clone());
                settings.notifications.paths = Some(paths);
            }
            Err(error) => tracing::error!(%error, "the config paths could not be resolved"),
        }

        Self::start_with(settings)
    }

    pub fn start_with(settings: CoreSettings) -> Result<Self, CoreError> {
        let menu_map = settings.menu.menus.clone().unwrap_or_default();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("nosh-core")
            .build()?;

        // Events stay unbounded because several services use `try_send` for
        // them and would silently drop state updates under load.
        let (service_events, events) = async_channel::unbounded();
        let (workspace_commands, workspace_receiver) = queue();
        let (monitor_commands, monitor_receiver) = queue();
        let (audio_commands, audio_receiver) = queue();
        let (brightness_commands, brightness_receiver) = queue();
        let (battery_commands, battery_receiver) = queue();
        let (stats_commands, stats_receiver) = queue();
        let (panel_feed_commands, panel_feed_receiver) = queue();
        let (idle_inhibit_commands, idle_inhibit_receiver) = queue();
        let (power_profiles_commands, power_profiles_receiver) = queue();
        let (network_commands, network_receiver) = queue();
        let (bluetooth_commands, bluetooth_receiver) = queue();
        let (kdeconnect_commands, kdeconnect_receiver) = queue();
        let (tray_commands, tray_receiver) = queue();
        let (media_commands, media_receiver) = queue();
        let (menu_commands, menu_receiver) = queue();
        let (notification_commands, notification_receiver) = queue();
        let (auth_commands, auth_receiver) = queue();
        let (polkit_commands, polkit_receiver) = queue();
        let (power_commands, power_receiver) = queue();
        let (session_lock_commands, session_lock_receiver) = queue();

        let commands = ServiceSenders {
            workspaces: workspace_commands,
            monitors: monitor_commands,
            audio: audio_commands,
            brightness: brightness_commands,
            idle_inhibit: idle_inhibit_commands,
            power_profiles: power_profiles_commands,
            network: network_commands,
            bluetooth: bluetooth_commands,
            kdeconnect: kdeconnect_commands,
            tray: tray_commands,
            media: media_commands,
            menu: menu_commands,
            notifications: notification_commands,
            auth: auth_commands,
            polkit: polkit_commands,
            power: power_commands,
            panel_feed: panel_feed_commands,
            session_lock: session_lock_commands,
            passive: [battery_commands, stats_commands],
        };

        let (done_tx, done) = mpsc::channel();
        thread::Builder::new()
            .name("nosh-core".to_string())
            .spawn(move || {
                // Dropped when the thread ends, also by a panic.
                let _done = done_tx;
                runtime.block_on(async move {
                    let bind_sync = Hyprland::detect()
                        .ok()
                        .flatten()
                        .map(|hypr| tokio::spawn(binds::run(hypr, menu_map)));

                    let events = &service_events;
                    let services = [
                        spawn_service(
                            "workspaces",
                            WorkspaceService::from_env_with(settings.workspaces)
                                .run(workspace_receiver, events.clone()),
                        ),
                        spawn_service(
                            "monitors",
                            MonitorService::from_env_with(settings.monitors)
                                .run(monitor_receiver, events.clone()),
                        ),
                        spawn_service(
                            "audio",
                            AudioService::from_env_with(settings.audio)
                                .run(audio_receiver, events.clone()),
                        ),
                        spawn_service(
                            "brightness",
                            BrightnessService::from_env_with(settings.brightness)
                                .run(brightness_receiver, events.clone()),
                        ),
                        spawn_service(
                            "battery",
                            BatteryService::from_env_with(settings.battery)
                                .run(battery_receiver, events.clone()),
                        ),
                        spawn_service(
                            "stats",
                            SystemStatsService::from_env_with(settings.stats)
                                .run(stats_receiver, events.clone()),
                        ),
                        spawn_service(
                            "panel_feed",
                            PanelFeedService::new(settings.panel_feed)
                                .run(panel_feed_receiver, events.clone()),
                        ),
                        spawn_service(
                            "idle_inhibit",
                            IdleInhibitService::from_env_with(settings.idle_inhibit)
                                .run(idle_inhibit_receiver, events.clone()),
                        ),
                        spawn_service(
                            "power_profiles",
                            PowerProfilesService::from_env_with(settings.power_profiles)
                                .run(power_profiles_receiver, events.clone()),
                        ),
                        spawn_service(
                            "network",
                            NetworkService::from_env_with(settings.network)
                                .run(network_receiver, events.clone()),
                        ),
                        spawn_service(
                            "bluetooth",
                            BluetoothService::from_env_with(settings.bluetooth)
                                .run(bluetooth_receiver, events.clone()),
                        ),
                        spawn_service(
                            "kdeconnect",
                            KdeConnectService::from_env_with(settings.kdeconnect)
                                .run(kdeconnect_receiver, events.clone()),
                        ),
                        spawn_service(
                            "tray",
                            TrayService::from_env_with(settings.tray)
                                .run(tray_receiver, events.clone()),
                        ),
                        spawn_service(
                            "media",
                            MediaService::from_env_with(settings.media)
                                .run(media_receiver, events.clone()),
                        ),
                        spawn_service(
                            "menu",
                            MenuService::new(settings.menu).run(menu_receiver, events.clone()),
                        ),
                        spawn_service(
                            "notifications",
                            NotificationService::from_env_with(settings.notifications)
                                .run(notification_receiver, events.clone()),
                        ),
                        spawn_service(
                            "auth",
                            AuthService::from_env_with(settings.auth)
                                .run(auth_receiver, events.clone()),
                        ),
                        spawn_service(
                            "polkit",
                            PolkitService::from_env().run(polkit_receiver, events.clone()),
                        ),
                        spawn_service(
                            "power",
                            PowerService::from_env_with(settings.power)
                                .run(power_receiver, events.clone()),
                        ),
                        spawn_service(
                            "session_lock",
                            SessionLockService::from_env()
                                .run(session_lock_receiver, events.clone()),
                        ),
                    ];
                    // The services own a clone. Dropping the original closes the
                    // channel when every service returns.
                    drop(service_events);

                    for (name, service) in services {
                        if service.await.is_err_and(|error| error.is_panic()) {
                            tracing::error!(service = name, "a core service panicked");
                        }
                    }
                    if let Some(bind_sync) = bind_sync {
                        bind_sync.abort();
                        let _ = bind_sync.await;
                    }
                });
                runtime.shutdown_timeout(BLOCKING_TIMEOUT);
            })?;

        Ok(Self {
            commands,
            events,
            done: Mutex::new(Some(done)),
        })
    }

    pub fn subscribe(&self) -> Receiver<Event> {
        self.events.clone()
    }

    /// Queues a command for its service without blocking.
    ///
    /// Each service has its own bounded queue, so a command is dropped (and
    /// logged) when that service is overwhelmed or has stopped, and no other
    /// service is affected.
    pub fn send(&self, command: impl Into<Command>) {
        if let Err(error) = self.commands.route(command.into()) {
            tracing::warn!(
                service = error.service,
                "core command was not delivered: {}",
                error.reason
            );
        }
    }
}

impl Core {
    /// Stops every service and waits for them, for a limited time. Later
    /// calls do nothing, and commands sent afterwards are dropped.
    ///
    /// The application calls this itself when it quits. `Drop` alone is not
    /// enough, because any widget closure may still hold a reference.
    pub fn shutdown(&self) {
        let done = self
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(done) = done else {
            return;
        };

        // A closed queue is how a service learns the shell is shutting down.
        self.commands.close();
        self.events.close();

        // Nothing is ever sent: the channel closes when the thread ends.
        if done.recv_timeout(SHUTDOWN_TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout) {
            tracing::warn!("the core did not stop in time");
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn queue<T>() -> (Sender<T>, Receiver<T>) {
    async_channel::bounded(COMMAND_CAPACITY)
}

/// Runs one service as its own task, so the services run in parallel and a
/// panic stops only the service that panicked.
fn spawn_service(
    name: &'static str,
    service: impl Future<Output = ()> + Send + 'static,
) -> (&'static str, JoinHandle<()>) {
    (name, tokio::spawn(service))
}

/// One typed command queue per service. The battery and stats services take
/// no commands; their senders are held so their receivers stay open until
/// shutdown.
struct ServiceSenders {
    workspaces: Sender<WorkspaceCommand>,
    monitors: Sender<MonitorCommand>,
    audio: Sender<AudioCommand>,
    brightness: Sender<BrightnessCommand>,
    idle_inhibit: Sender<IdleInhibitCommand>,
    power_profiles: Sender<PowerProfileCommand>,
    network: Sender<NetworkCommand>,
    bluetooth: Sender<BluetoothCommand>,
    kdeconnect: Sender<KdeConnectCommand>,
    tray: Sender<TrayCommand>,
    media: Sender<MediaCommand>,
    menu: Sender<MenuCommand>,
    notifications: Sender<NotificationCommand>,
    auth: Sender<AuthCommand>,
    polkit: Sender<PolkitCommand>,
    power: Sender<PowerAction>,
    panel_feed: Sender<PanelFeedCommand>,
    session_lock: Sender<SessionLockCommand>,
    passive: [Sender<Infallible>; 2],
}

/// Why [`ServiceSenders::route`] could not queue a command.
#[derive(Debug, PartialEq, Eq)]
struct RouteError {
    service: &'static str,
    reason: &'static str,
}

fn enqueue<T>(sender: &Sender<T>, service: &'static str, command: T) -> Result<(), RouteError> {
    sender.try_send(command).map_err(|error| RouteError {
        service,
        reason: if error.is_full() {
            "the service is busy"
        } else {
            "the service has stopped"
        },
    })
}

impl ServiceSenders {
    /// Queues the command for its service, without waiting.
    fn route(&self, command: Command) -> Result<(), RouteError> {
        match command {
            Command::Workspaces(command) => enqueue(&self.workspaces, "workspaces", command),
            Command::Monitors(command) => enqueue(&self.monitors, "monitors", command),
            Command::Audio(command) => enqueue(&self.audio, "audio", command),
            Command::Brightness(command) => enqueue(&self.brightness, "brightness", command),
            Command::IdleInhibit(command) => enqueue(&self.idle_inhibit, "idle_inhibit", command),
            Command::PowerProfiles(command) => {
                enqueue(&self.power_profiles, "power_profiles", command)
            }
            Command::Network(command) => enqueue(&self.network, "network", command),
            Command::Bluetooth(command) => enqueue(&self.bluetooth, "bluetooth", command),
            Command::KdeConnect(command) => enqueue(&self.kdeconnect, "kdeconnect", command),
            Command::Tray(command) => enqueue(&self.tray, "tray", command),
            Command::Media(command) => enqueue(&self.media, "media", command),
            Command::Menu(command) => enqueue(&self.menu, "menu", command),
            Command::Notifications(command) => {
                enqueue(&self.notifications, "notifications", command)
            }
            Command::Auth(command) => enqueue(&self.auth, "auth", command),
            Command::Polkit(command) => enqueue(&self.polkit, "polkit", command),
            Command::Power(action) => enqueue(&self.power, "power", action),
            Command::PanelFeed(command) => enqueue(&self.panel_feed, "panel_feed", command),
            Command::SessionLock(command) => enqueue(&self.session_lock, "session_lock", command),
        }
    }

    /// Closes every queue, which stops the services.
    fn close(&self) {
        self.workspaces.close();
        self.monitors.close();
        self.audio.close();
        self.brightness.close();
        self.idle_inhibit.close();
        self.power_profiles.close();
        self.network.close();
        self.bluetooth.close();
        self.kdeconnect.close();
        self.tray.close();
        self.media.close();
        self.menu.close();
        self.notifications.close();
        self.auth.close();
        self.polkit.close();
        self.power.close();
        self.panel_feed.close();
        self.session_lock.close();
        for sender in &self.passive {
            sender.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every queue holds one command; the receivers are returned so the
    /// queues stay open.
    #[allow(clippy::type_complexity)]
    fn senders() -> (
        ServiceSenders,
        Receiver<WorkspaceCommand>,
        Receiver<AudioCommand>,
        Receiver<PowerAction>,
        Vec<Box<dyn std::any::Any>>,
    ) {
        let mut keep: Vec<Box<dyn std::any::Any>> = Vec::new();
        macro_rules! channel {
            () => {{
                let (tx, rx) = async_channel::bounded(1);
                keep.push(Box::new(rx));
                tx
            }};
        }
        let (workspaces, workspace_rx) = async_channel::bounded(1);
        let (audio, audio_rx) = async_channel::bounded(1);
        let (power, power_rx) = async_channel::bounded(1);
        let senders = ServiceSenders {
            workspaces,
            monitors: channel!(),
            audio,
            brightness: channel!(),
            idle_inhibit: channel!(),
            power_profiles: channel!(),
            network: channel!(),
            bluetooth: channel!(),
            kdeconnect: channel!(),
            tray: channel!(),
            media: channel!(),
            menu: channel!(),
            notifications: channel!(),
            auth: channel!(),
            polkit: channel!(),
            power,
            panel_feed: channel!(),
            session_lock: channel!(),
            passive: [channel!(), channel!()],
        };
        (senders, workspace_rx, audio_rx, power_rx, keep)
    }

    #[test]
    fn commands_reach_their_own_service() {
        let (senders, workspace_rx, audio_rx, power_rx, _keep) = senders();
        senders
            .route(WorkspaceCommand::Activate("1".to_string()).into())
            .unwrap();
        senders.route(AudioCommand::SetVolume(0.5).into()).unwrap();
        senders.route(PowerAction::Suspend.into()).unwrap();

        assert_eq!(
            workspace_rx.try_recv(),
            Ok(WorkspaceCommand::Activate("1".to_string()))
        );
        assert_eq!(audio_rx.try_recv(), Ok(AudioCommand::SetVolume(0.5)));
        assert_eq!(power_rx.try_recv(), Ok(PowerAction::Suspend));
    }

    #[test]
    fn a_full_service_drops_only_its_own_commands() {
        let (senders, workspace_rx, audio_rx, _power_rx, _keep) = senders();
        senders.route(AudioCommand::SetVolume(0.1).into()).unwrap();
        assert_eq!(
            senders.route(AudioCommand::SetVolume(0.2).into()),
            Err(RouteError {
                service: "audio",
                reason: "the service is busy",
            })
        );
        // Another service still takes commands while audio is full.
        senders
            .route(WorkspaceCommand::Activate("2".to_string()).into())
            .unwrap();
        assert_eq!(
            workspace_rx.try_recv(),
            Ok(WorkspaceCommand::Activate("2".to_string()))
        );
        assert_eq!(audio_rx.try_recv(), Ok(AudioCommand::SetVolume(0.1)));
    }

    #[test]
    fn a_stopped_service_is_reported() {
        let (senders, _workspace_rx, audio_rx, _power_rx, _keep) = senders();
        drop(audio_rx);
        assert_eq!(
            senders.route(AudioCommand::SetVolume(0.5).into()),
            Err(RouteError {
                service: "audio",
                reason: "the service has stopped",
            })
        );
    }

    #[test]
    fn closing_stops_every_queue() {
        let (senders, workspace_rx, audio_rx, power_rx, _keep) = senders();
        senders.close();
        assert!(workspace_rx.is_closed());
        assert!(audio_rx.is_closed());
        assert!(power_rx.is_closed());
        assert!(senders.passive.iter().all(Sender::is_closed));
    }
}

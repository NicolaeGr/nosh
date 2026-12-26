use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use nosh_core::notifications::{NOTIFICATION_INTERFACE, NOTIFICATION_PATH, NOTIFICATION_SERVICE};
use nosh_core::{
    Event, NoshPaths, NotificationCommand, NotificationEvent, NotificationService,
    NotificationServiceConfig,
};
use zbus::{OwnedVariant, Variant};

struct PrivateBus(Child);

impl PrivateBus {
    fn start() -> Option<Self> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let mut address = String::new();
        let stdout = child.stdout.take()?;
        let bus = Self(child);
        BufReader::new(stdout).read_line(&mut address).ok()?;
        if address.trim().is_empty() {
            return None;
        }
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", address.trim());
        Some(bus)
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn the_daemon_answers_the_freedesktop_interface() {
    let Some(_bus) = PrivateBus::start() else {
        eprintln!("skipped: dbus-daemon could not be started");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let paths = NoshPaths {
        config_dir: temp.path().join("config"),
        data_dir: temp.path().join("data"),
        cache_dir: temp.path().join("cache"),
        state_dir: temp.path().join("state"),
        runtime_dir: None,
    };
    let service = NotificationService::from_env_with(NotificationServiceConfig {
        paths: Some(paths),
        ..NotificationServiceConfig::default()
    });
    let (commands, command_rx) = async_channel::unbounded();
    let (events, event_rx) = async_channel::unbounded();
    let handle = tokio::spawn(service.run(command_rx, events));

    let connection = zbus::Connection::session().await.unwrap();
    let proxy = zbus::Proxy::new(
        &connection,
        NOTIFICATION_SERVICE,
        NOTIFICATION_PATH,
        NOTIFICATION_INTERFACE,
    )
    .await
    .unwrap();

    wait_for_daemon(&proxy).await;

    let info = proxy
        .call_method("GetServerInformation", &())
        .await
        .unwrap()
        .body()
        .deserialize::<(String, String, String, String)>()
        .unwrap();
    assert_eq!(info.0, "nosh");
    assert_eq!(info.3, "1.2");

    let capabilities = proxy
        .call_method("GetCapabilities", &())
        .await
        .unwrap()
        .body()
        .deserialize::<Vec<String>>()
        .unwrap();
    assert!(capabilities.iter().any(|value| value == "actions"));
    assert!(capabilities.iter().any(|value| value == "body-markup"));

    let mut closed = proxy.receive_signal("NotificationClosed").await.unwrap();

    let image: (i32, i32, i32, bool, i32, i32, Vec<u8>) = (1, 1, 3, false, 8, 3, vec![255, 0, 0]);
    let hints = HashMap::from([(
        "image-data".to_string(),
        OwnedVariant::try_from(Variant::from(image)).unwrap(),
    )]);
    let id = proxy
        .call_method(
            "Notify",
            &(
                "integration",
                0u32,
                "",
                "hello from the daemon test",
                "<b>body</b>",
                vec!["default".to_string(), "Open".to_string()],
                hints,
                0i32,
            ),
        )
        .await
        .unwrap()
        .body()
        .deserialize::<u32>()
        .unwrap();
    assert_eq!(id, 1);

    let received = next_notification_event(&event_rx).await;
    match received {
        NotificationEvent::Received {
            notification,
            replaced,
            suppress_popup,
        } => {
            assert_eq!(notification.id, 1);
            assert_eq!(notification.summary, "hello from the daemon test");
            assert_eq!(notification.body, "<b>body</b>");
            assert_eq!(notification.actions.len(), 1);
            assert_eq!(notification.actions[0].id, "default");
            assert!(!notification.hints.contains_key("image-data"));
            let image_path = notification
                .hints
                .get("image-path")
                .and_then(|value| String::try_from(value.clone()).ok())
                .expect("the raw image should become a cached path");
            assert!(std::path::Path::new(&image_path).exists());
            assert!(!replaced);
            assert!(!suppress_popup);
        }
        other => panic!("expected a received event, got {other:?}"),
    }

    commands
        .send(NotificationCommand::Dismiss(id))
        .await
        .unwrap();

    let message = tokio::time::timeout(Duration::from_secs(2), closed.next())
        .await
        .expect("the close signal timed out")
        .expect("the signal stream ended");
    let (closed_id, reason) = message.body().deserialize::<(u32, u32)>().unwrap();
    assert_eq!(closed_id, id);
    assert_eq!(reason, 2);

    let unknown = proxy.call_method("CloseNotification", &(id,)).await;
    assert!(unknown.is_err(), "closing a closed notification must fail");

    commands.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

async fn wait_for_daemon(proxy: &zbus::Proxy<'_>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if proxy.call_method("GetServerInformation", &()).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the notification daemon did not appear");
}

async fn next_notification_event(events: &async_channel::Receiver<Event>) -> NotificationEvent {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("timed out waiting for an event")
            .expect("the event channel closed");
        if let Event::Notifications(event) = event {
            if matches!(
                event,
                NotificationEvent::Snapshot(_) | NotificationEvent::Unavailable
            ) {
                continue;
            }
            return event;
        }
    }
}

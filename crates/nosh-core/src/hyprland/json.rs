//! Hyprland JSON shapes and conversion to core models.
//!
//! Hyprland mixes key styles: most keys are camelCase, but some are all
//! lowercase (`hasfullscreen`, `lastwindow`), end in an upper-case `ID`
//! (`monitorID`, `focusHistoryID`) or use snake case (`catch_all`). Every
//! struct defaults to camelCase and renames the exceptions explicitly; the
//! tests parse samples captured from `hyprctl -j` on Hyprland 0.57.

use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;

use crate::monitors::{MonitorId, MonitorLayout, MonitorModel, Transform};
use crate::workspaces::model::{normalize_address, WorkspaceModel, WorkspaceMonitor};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HyprMonitor {
    pub id: i32,
    pub name: String,
    pub description: String,
    pub make: String,
    pub model: String,
    pub serial: String,
    pub width: i32,
    pub height: i32,
    pub refresh_rate: f64,
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: i32,
    pub focused: bool,
    pub dpms_status: bool,
    pub disabled: bool,
    pub mirror_of: Option<String>,
    pub active_workspace: Option<HyprWorkspace>,
    pub special_workspace: Option<HyprWorkspace>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HyprWorkspace {
    pub id: i64,
    pub name: String,
    #[serde(rename = "monitorID")]
    pub monitor_id: i32,
    pub monitor: Option<String>,
    #[serde(rename = "hasfullscreen")]
    pub has_fullscreen: bool,
    #[serde(rename = "lastwindow")]
    pub last_window: String,
    pub windows: i32,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HyprClient {
    pub address: String,
    pub mapped: bool,
    pub hidden: bool,
    pub workspace: Option<HyprWorkspace>,
    pub floating: bool,
    pub monitor: i32,
    pub class: String,
    pub title: String,
    pub initial_class: String,
    pub initial_title: String,
    /// Hyprland reports `-1` for a client without a known process.
    pub pid: i32,
    pub xwayland: bool,
    pub pinned: bool,
    pub fullscreen: i32,
    pub fullscreen_client: i32,
    pub inhibiting_idle: bool,
    pub swallowing: String,
    #[serde(rename = "focusHistoryID")]
    pub focus_history_id: i32,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HyprBind {
    pub locked: bool,
    pub mouse: bool,
    pub release: bool,
    pub repeat: bool,
    pub long_press: bool,
    #[serde(rename = "non_consuming", alias = "nonConsuming")]
    pub non_consuming: bool,
    #[serde(rename = "has_description", alias = "hasDescription")]
    pub has_description: bool,
    pub modmask: u32,
    pub submap: String,
    pub key: String,
    pub keycode: u32,
    #[serde(rename = "catch_all")]
    pub catch_all: bool,
    pub description: String,
    pub dispatcher: String,
    pub arg: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HyprStatus {
    pub config_provider: Option<String>,
}

/// Builds the workspace models, monitor models, client map, and focus key from
/// a Hyprland read.
pub fn build_workspace_state(
    monitors: &[HyprMonitor],
    workspaces: &[HyprWorkspace],
    active: Option<&HyprWorkspace>,
    clients: &[HyprClient],
) -> (
    Vec<WorkspaceModel>,
    Vec<WorkspaceMonitor>,
    BTreeMap<String, String>,
    Option<String>,
) {
    let monitor_names: HashMap<i32, String> = monitors
        .iter()
        .map(|monitor| (monitor.id, monitor.name.clone()))
        .collect();

    let monitor_models = monitors
        .iter()
        .filter(|monitor| !monitor.disabled)
        .map(|monitor| WorkspaceMonitor {
            id: monitor.id,
            connector: monitor.name.clone(),
            focused: monitor.focused,
            active_workspace: monitor
                .active_workspace
                .as_ref()
                .filter(|workspace| is_normal_workspace(workspace))
                .map(|workspace| workspace.id.to_string()),
        })
        .collect();

    let workspace_models = workspaces
        .iter()
        .filter(|workspace| is_normal_workspace(workspace))
        .map(|workspace| WorkspaceModel {
            id: workspace.id.to_string(),
            name: workspace.name.clone(),
            monitor: workspace
                .monitor
                .clone()
                .or_else(|| monitor_names.get(&workspace.monitor_id).cloned()),
            focused: false,
            urgent: false,
        })
        .collect();

    let clients = clients
        .iter()
        .filter_map(|client| {
            client
                .workspace
                .as_ref()
                .map(|workspace| (normalize_address(&client.address), workspace.id.to_string()))
        })
        .collect();

    let focused = active
        .filter(|workspace| is_normal_workspace(workspace))
        .map(|workspace| workspace.id.to_string());

    (workspace_models, monitor_models, clients, focused)
}

/// A workspace is normal unless it is a special workspace or has no valid id.
///
/// Named workspaces have negative ids (-1337 and below) and are normal.
/// Special workspaces are named `special:<name>`; 0 and -1 are not real ids.
pub fn is_normal_workspace(workspace: &HyprWorkspace) -> bool {
    !matches!(workspace.id, 0 | -1) && !workspace.name.starts_with("special:")
}

/// Maps a raw `j/monitors` response to the core layout.
///
/// Disabled monitors stay in the list with `enabled = false`, and callers filter
/// them out. The layout is sorted by compositor id so numeric targets keep the
/// same meaning.
pub fn build_monitor_layout(monitors: &[HyprMonitor]) -> MonitorLayout {
    let mut models: Vec<MonitorModel> = monitors.iter().map(monitor_model).collect();
    models.sort_by_key(|monitor| monitor.id.compositor_id);

    let mut layout = MonitorLayout {
        monitors: models,
        primary: None,
    };
    let _ = layout.apply_primary(None);
    layout
}

fn monitor_model(monitor: &HyprMonitor) -> MonitorModel {
    MonitorModel {
        id: MonitorId {
            compositor_id: monitor.id,
            connector: monitor.name.clone(),
            description: monitor.description.clone(),
            make: monitor.make.clone(),
            model: monitor.model.clone(),
            serial: monitor.serial.clone(),
        },
        enabled: !monitor.disabled,
        focused: monitor.focused,
        primary: false,
        x: monitor.x,
        y: monitor.y,
        width: monitor.width,
        height: monitor.height,
        scale: monitor.scale,
        transform: Transform::from_value(monitor.transform).unwrap_or_default(),
        refresh_rate: monitor.refresh_rate,
        mirror_of: mirror_source(monitor),
    }
}

fn mirror_source(monitor: &HyprMonitor) -> Option<String> {
    monitor
        .mirror_of
        .as_deref()
        .map(str::trim)
        .filter(|source| !source.is_empty() && !source.eq_ignore_ascii_case("none"))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(id: i32, name: &str, focused: bool, disabled: bool) -> HyprMonitor {
        HyprMonitor {
            id,
            name: name.to_string(),
            focused,
            disabled,
            ..HyprMonitor::default()
        }
    }

    fn workspace(id: i64, name: &str, monitor_id: i32) -> HyprWorkspace {
        HyprWorkspace {
            id,
            name: name.to_string(),
            monitor_id,
            ..HyprWorkspace::default()
        }
    }

    /// Trimmed from `hyprctl -j workspaces`, `clients`, `monitors all` and
    /// `binds` on Hyprland 0.57.2.
    const REAL_WORKSPACE: &str = r#"{
        "address": "9", "id": 9, "type": "normal", "name": "9",
        "monitor": "DP-1", "monitorID": 1, "windows": 1,
        "hasfullscreen": true, "lastwindow": "0x612dc35a4f80",
        "lastwindowtitle": "nosh", "ispersistent": false, "tiledLayout": "dwindle"
    }"#;

    const REAL_CLIENT: &str = r#"{
        "address": "0x612dc35b8920", "mapped": true, "hidden": false,
        "visible": true, "acceptsInput": true, "at": [13, 54], "size": [2534, 1373],
        "workspace": {"address": "10", "id": 10, "type": "normal", "name": "10"},
        "floating": false, "monitor": 1, "class": "dev.zed.Zed", "title": "flake",
        "initialClass": "dev.zed.Zed", "initialTitle": "flake", "pid": -1,
        "xwayland": false, "pinned": false, "pinFullscreened": false,
        "fullscreen": 0, "fullscreenClient": 0, "fullscreenHandler": "default",
        "allowedOverFullscreen": true, "grouped": [], "tags": [], "swallowing": "0x0",
        "focusHistoryID": 2, "inhibitingIdle": true, "xdgTag": "", "xdgDescription": "",
        "contentType": "none", "tearingHint": false, "stableId": "18000003"
    }"#;

    const REAL_MONITOR: &str = r#"{
        "id": 1, "name": "DP-1", "description": "AOC Q27G42XE 2S6R7HA018852",
        "make": "AOC", "model": "Q27G42XE", "serial": "2S6R7HA018852",
        "width": 2560, "height": 1440, "physicalWidth": 600, "physicalHeight": 340,
        "refreshRate": 180.00200, "x": 0, "y": 0,
        "activeWorkspace": {"address": "6", "id": 6, "type": "normal", "name": "6"},
        "specialWorkspace": {"address": "", "type": "", "name": ""},
        "reserved": [0, 53, 0, 0], "scale": 1, "transform": 0, "focused": true,
        "dpmsStatus": true, "vrr": false, "disabled": false, "mirrorOf": "none"
    }"#;

    const REAL_BIND: &str = r#"{
        "locked": false, "mouse": false, "release": false, "repeat": true,
        "longPress": false, "non_consuming": true, "auto_consuming": false,
        "has_description": true, "modmask": 64, "submap": "",
        "submap_universal": "false", "key": "B", "keycode": 0, "catch_all": true,
        "description": "browser", "allow_input_capture": false,
        "dispatcher": "HL.Dispatcher(exec_cmd)", "arg": "8"
    }"#;

    #[test]
    fn real_hyprland_workspace_json_keeps_every_field() {
        let workspace: HyprWorkspace = serde_json::from_str(REAL_WORKSPACE).unwrap();

        assert_eq!(workspace.id, 9);
        assert_eq!(workspace.name, "9");
        assert_eq!(workspace.monitor.as_deref(), Some("DP-1"));
        assert_eq!(workspace.monitor_id, 1);
        assert_eq!(workspace.windows, 1);
        assert!(workspace.has_fullscreen);
        assert_eq!(workspace.last_window, "0x612dc35a4f80");
    }

    #[test]
    fn real_hyprland_client_json_keeps_every_field() {
        let clients: Vec<HyprClient> = serde_json::from_str(&format!("[{REAL_CLIENT}]")).unwrap();
        let client = &clients[0];

        assert_eq!(client.address, "0x612dc35b8920");
        assert!(client.mapped);
        assert_eq!(client.workspace.as_ref().unwrap().id, 10);
        assert_eq!(client.monitor, 1);
        assert_eq!(client.class, "dev.zed.Zed");
        assert_eq!(client.initial_class, "dev.zed.Zed");
        assert_eq!(client.initial_title, "flake");
        assert_eq!(client.pid, -1);
        assert_eq!(client.focus_history_id, 2);
        assert!(client.inhibiting_idle);
        assert_eq!(client.swallowing, "0x0");
    }

    #[test]
    fn real_hyprland_monitor_json_keeps_every_field() {
        let monitor: HyprMonitor = serde_json::from_str(REAL_MONITOR).unwrap();

        assert_eq!(monitor.id, 1);
        assert_eq!(monitor.serial, "2S6R7HA018852");
        assert_eq!(monitor.refresh_rate, 180.002);
        assert!(monitor.focused);
        assert!(monitor.dpms_status);
        assert_eq!(monitor.mirror_of.as_deref(), Some("none"));
        assert_eq!(monitor.active_workspace.unwrap().id, 6);
        let special = monitor.special_workspace.unwrap();
        assert_eq!((special.id, special.name.as_str()), (0, ""));
    }

    #[test]
    fn real_hyprland_bind_json_keeps_every_field() {
        let bind: HyprBind = serde_json::from_str(REAL_BIND).unwrap();

        assert!(bind.repeat);
        assert!(bind.non_consuming);
        assert!(bind.has_description);
        assert!(bind.catch_all);
        assert_eq!(bind.modmask, 64);
        assert_eq!(bind.key, "B");
        assert_eq!(bind.description, "browser");
        assert_eq!(bind.dispatcher, "HL.Dispatcher(exec_cmd)");
    }

    #[test]
    fn json_fields_use_camel_case() {
        let monitor: HyprMonitor = serde_json::from_str(
            r#"{"id":1,"name":"DP-1","refreshRate":144.0,"dpmsStatus":true,"activeWorkspace":{"id":2,"name":"2"}}"#,
        )
        .unwrap();

        assert_eq!(monitor.name, "DP-1");
        assert_eq!(monitor.refresh_rate, 144.0);
        assert!(monitor.dpms_status);
        assert_eq!(monitor.active_workspace.unwrap().id, 2);
    }

    #[test]
    fn a_bind_is_parsed_with_its_mixed_field_names() {
        let json = r#"{"locked":false,"mouse":false,"release":false,"repeat":false,"longPress":false,"non_consuming":false,"has_description":false,"modmask":64,"submap":"","key":"SPACE","keycode":0,"catch_all":false,"description":"","dispatcher":"exec","arg":"kitty"}"#;
        let bind: HyprBind = serde_json::from_str(json).unwrap();

        assert_eq!(bind.modmask, 64);
        assert_eq!(bind.key, "SPACE");
        assert_eq!(bind.dispatcher, "exec");
        assert_eq!(bind.arg, "kitty");
        assert!(!bind.non_consuming);
        assert!(!bind.has_description);
    }

    #[test]
    fn missing_optional_fields_use_defaults() {
        let monitor: HyprMonitor = serde_json::from_str(r#"{"id":1,"name":"DP-1"}"#).unwrap();
        assert_eq!(monitor.width, 0);
        assert_eq!(monitor.scale, 0.0);
    }

    #[test]
    fn special_and_invalid_workspaces_are_filtered_but_named_ones_stay() {
        let monitors = vec![monitor(0, "DP-1", true, false)];
        let workspaces = vec![
            workspace(1, "1", 0),
            workspace(0, "0", 0),
            workspace(-1, "-1", 0),
            workspace(-98, "special:magic", 0),
            workspace(-99, "special:scratch", 0),
            workspace(2, "special:name", 0),
            workspace(-1337, "web", 0),
        ];

        let (models, _, _, _) = build_workspace_state(&monitors, &workspaces, None, &[]);

        let ids: Vec<&str> = models
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect();
        assert_eq!(ids, ["1", "-1337"]);
    }

    #[test]
    fn workspaces_keep_their_monitor_connector() {
        let monitors = vec![
            monitor(0, "DP-1", true, false),
            monitor(1, "HDMI-A-1", false, false),
        ];
        let workspaces = vec![workspace(1, "1", 0), workspace(2, "2", 1)];

        let (models, _, _, _) = build_workspace_state(&monitors, &workspaces, None, &[]);

        assert_eq!(models[0].monitor.as_deref(), Some("DP-1"));
        assert_eq!(models[1].monitor.as_deref(), Some("HDMI-A-1"));
    }

    #[test]
    fn disabled_monitors_are_not_exposed() {
        let monitors = vec![
            monitor(0, "DP-1", true, false),
            monitor(1, "DP-2", false, true),
        ];

        let (_, models, _, _) = build_workspace_state(&monitors, &[], None, &[]);

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].connector, "DP-1");
    }

    #[test]
    fn each_monitor_reports_the_workspace_it_shows() {
        let mut left = monitor(0, "DP-1", true, false);
        left.active_workspace = Some(workspace(1, "1", 0));
        let mut right = monitor(1, "DP-2", false, false);
        right.active_workspace = Some(workspace(-1337, "web", 1));
        let mut special = monitor(2, "DP-3", false, false);
        special.active_workspace = Some(workspace(-98, "special:magic", 2));

        let (_, monitors, _, _) = build_workspace_state(&[left, right, special], &[], None, &[]);

        let active: Vec<Option<&str>> = monitors
            .iter()
            .map(|monitor| monitor.active_workspace.as_deref())
            .collect();
        assert_eq!(active, [Some("1"), Some("-1337"), None]);
    }

    #[test]
    fn the_active_workspace_sets_focus() {
        let monitors = vec![monitor(0, "DP-1", true, false)];
        let workspaces = vec![workspace(1, "1", 0), workspace(2, "2", 0)];
        let active = workspace(2, "2", 0);

        let (_, _, _, focused) = build_workspace_state(&monitors, &workspaces, Some(&active), &[]);

        assert_eq!(focused.as_deref(), Some("2"));
    }

    #[test]
    fn special_active_workspaces_do_not_set_focus() {
        let monitors = vec![monitor(0, "DP-1", true, false)];
        let active = workspace(-1, "special:magic", 0);

        let (_, _, _, focused) = build_workspace_state(&monitors, &[], Some(&active), &[]);

        assert_eq!(focused, None);
    }

    #[test]
    fn clients_map_to_workspace_keys() {
        let clients = vec![HyprClient {
            address: "0xABC".to_string(),
            workspace: Some(workspace(2, "2", 0)),
            ..HyprClient::default()
        }];

        let (_, _, map, _) = build_workspace_state(&[], &[], None, &clients);

        assert_eq!(map.get("abc").map(String::as_str), Some("2"));
    }

    #[test]
    fn monitor_json_maps_every_model_field() {
        let json = r#"[{
            "id": 3,
            "name": "DP-2",
            "description": "Dell Inc. DELL U2720Q",
            "make": "Dell Inc.",
            "model": "DELL U2720Q",
            "serial": "ABC123",
            "width": 3840,
            "height": 2160,
            "refreshRate": 59.997,
            "x": 2560,
            "y": -100,
            "scale": 1.5,
            "transform": 2,
            "focused": true,
            "disabled": false,
            "mirrorOf": "DP-1"
        }]"#;
        let monitors: Vec<HyprMonitor> = serde_json::from_str(json).unwrap();

        let layout = build_monitor_layout(&monitors);
        let monitor = &layout.monitors[0];

        assert_eq!(monitor.id.compositor_id, 3);
        assert_eq!(monitor.connector(), "DP-2");
        assert_eq!(monitor.id.description, "Dell Inc. DELL U2720Q");
        assert_eq!(monitor.id.make, "Dell Inc.");
        assert_eq!(monitor.id.model, "DELL U2720Q");
        assert_eq!(monitor.id.serial, "ABC123");
        assert!(monitor.enabled);
        assert!(monitor.focused);
        assert!(monitor.primary);
        assert_eq!((monitor.x, monitor.y), (2560, -100));
        assert_eq!((monitor.width, monitor.height), (3840, 2160));
        assert_eq!(monitor.scale, 1.5);
        assert_eq!(monitor.transform, Transform::Rotate180);
        assert_eq!(monitor.refresh_rate, 59.997);
        assert_eq!(monitor.mirror_of.as_deref(), Some("DP-1"));
    }

    #[test]
    fn disabled_monitors_remain_visible_but_are_not_enabled() {
        let monitors = vec![
            monitor(0, "DP-1", true, false),
            monitor(1, "HDMI-A-1", false, true),
        ];

        let layout = build_monitor_layout(&monitors);

        assert_eq!(layout.monitors.len(), 2);
        assert_eq!(layout.enabled().count(), 1);
        assert!(!layout.monitor("HDMI-A-1").unwrap().enabled);
    }

    #[test]
    fn the_hyprland_mirror_none_sentinel_is_not_a_mirror() {
        let json = r#"[{"id":0,"name":"DP-1","mirrorOf":"none"}]"#;
        let monitors: Vec<HyprMonitor> = serde_json::from_str(json).unwrap();

        assert_eq!(build_monitor_layout(&monitors).monitors[0].mirror_of, None);
    }

    #[test]
    fn a_missing_mirror_field_is_not_a_mirror() {
        let json = r#"[{"id":0,"name":"DP-1"}]"#;
        let monitors: Vec<HyprMonitor> = serde_json::from_str(json).unwrap();

        assert_eq!(build_monitor_layout(&monitors).monitors[0].mirror_of, None);
    }

    #[test]
    fn the_mapped_layout_uses_focus_then_the_first_enabled_monitor() {
        let focused = vec![
            monitor(0, "DP-1", false, false),
            monitor(1, "HDMI-A-1", true, false),
        ];
        assert_eq!(
            build_monitor_layout(&focused).primary.as_deref(),
            Some("HDMI-A-1")
        );

        let unfocused = vec![
            monitor(2, "DP-2", false, false),
            monitor(1, "HDMI-A-1", false, false),
        ];
        assert_eq!(
            build_monitor_layout(&unfocused).primary.as_deref(),
            Some("HDMI-A-1")
        );
    }
}

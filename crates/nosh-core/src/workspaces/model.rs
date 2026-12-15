//! Workspace models shared by the backend and the service.

use std::cmp::Ordering;

use bitflags::bitflags;

bitflags! {
    /// Capabilities a workspace backend provides.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct WorkspaceCapabilities: u8 {
        const READ = 1 << 0;
        const WATCH = 1 << 1;
        const ACTIVATE = 1 << 2;
        const URGENT = 1 << 4;
    }
}

impl WorkspaceCapabilities {
    /// Read and watch, the minimum the service needs to publish a snapshot.
    pub const OBSERVE: Self = Self::READ.union(Self::WATCH);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceModel {
    /// The Hyprland backend stores the numeric workspace id as a decimal string.
    /// Named workspaces have negative ids.
    pub id: String,
    pub name: String,
    /// Connector name when known.
    pub monitor: Option<String>,
    pub focused: bool,
    pub urgent: bool,
}

/// The monitor view used by the workspace service.
///
/// The full layout lives in [`crate::monitors`], so workspace filtering does
/// not depend on placement details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMonitor {
    pub id: i32,
    pub connector: String,
    pub focused: bool,
    /// The workspace this monitor shows, focused or not.
    pub active_workspace: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub workspaces: Vec<WorkspaceModel>,
    pub monitors: Vec<WorkspaceMonitor>,
    pub focused_workspace: Option<String>,
}

impl WorkspaceSnapshot {
    pub fn workspace(&self, id: &str) -> Option<&WorkspaceModel> {
        self.workspaces.iter().find(|workspace| workspace.id == id)
    }
}

/// Canonical client address: no `0x` prefix, lowercase.
pub fn normalize_address(address: &str) -> String {
    address
        .strip_prefix("0x")
        .unwrap_or(address)
        .to_ascii_lowercase()
}

/// Sorts numbered workspaces by number, then named workspaces by name.
pub fn sort_workspaces(workspaces: &mut [WorkspaceModel]) {
    workspaces.sort_by(compare_workspaces);
}

/// The order of [`sort_workspaces`]: positive numeric ids first, by number,
/// then every other workspace (named ones have negative ids) by name.
pub fn compare_workspaces(left: &WorkspaceModel, right: &WorkspaceModel) -> Ordering {
    match (left.number(), right.number()) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => left.name.cmp(&right.name),
    }
}

impl WorkspaceModel {
    /// The workspace number, for a numbered (not named) workspace.
    pub fn number(&self) -> Option<i64> {
        self.id.parse::<i64>().ok().filter(|number| *number > 0)
    }

    /// The text a bar shows: the number, or the name of a named workspace.
    pub fn label(&self) -> &str {
        if self.number().is_some() || self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }
}

/// A command for the workspace service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceCommand {
    Activate(String),
}

#[derive(Debug, Clone)]
pub enum WorkspaceEvent {
    /// Fresh state after a resync or reconnect.
    Snapshot {
        state: WorkspaceSnapshot,
        backend: &'static str,
    },
    FocusedChanged {
        workspace: Option<String>,
    },
    UrgentChanged {
        workspace: String,
        urgent: bool,
    },
    BackendChanged {
        backend: &'static str,
    },
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(id: &str, name: &str) -> WorkspaceModel {
        WorkspaceModel {
            id: id.to_string(),
            name: name.to_string(),
            monitor: None,
            focused: false,
            urgent: false,
        }
    }

    #[test]
    fn addresses_lose_the_prefix_and_case() {
        assert_eq!(normalize_address("0xABC123"), "abc123");
        assert_eq!(normalize_address("abc123"), "abc123");
    }

    #[test]
    fn numeric_ids_sort_numerically() {
        let mut workspaces = vec![
            workspace("10", "10"),
            workspace("2", "2"),
            workspace("1", "1"),
        ];

        sort_workspaces(&mut workspaces);

        let ids: Vec<&str> = workspaces.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "10"]);
    }

    #[test]
    fn named_workspaces_sort_after_numeric_ones() {
        let mut workspaces = vec![
            workspace("browser", "browser"),
            workspace("2", "2"),
            workspace("editor", "editor"),
        ];

        sort_workspaces(&mut workspaces);

        let ids: Vec<&str> = workspaces.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["2", "browser", "editor"]);
    }

    #[test]
    fn hyprland_named_workspaces_sort_by_name_after_numbered_ones() {
        let mut workspaces = vec![
            workspace("-1338", "mail"),
            workspace("3", "3"),
            workspace("-1337", "web"),
        ];

        sort_workspaces(&mut workspaces);

        let labels: Vec<&str> = workspaces.iter().map(WorkspaceModel::label).collect();
        assert_eq!(labels, ["3", "mail", "web"]);
    }
}

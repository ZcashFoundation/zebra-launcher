//! What the website (`zeal-headless`, docs/WEB.md) answers that the desktop app never sends.

use serde::{Deserialize, Serialize};

use crate::{NodeEvent, NodeId, NodeInfo, Status, Tick, herd::HerdView};

/// What a session may do: a viewer reads, and an admin also changes things.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Viewer,
    Admin,
}

impl Role {
    /// `viewer` or `admin`, as the logs name it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Admin => "admin",
        }
    }
}

/// The website's commands that change something (docs/WEB.md, "Commands"): the server runs them
/// in the writes' pool, which a stop drains, and while one runs the page polls every second.
pub const WRITES: [&str; 15] = [
    "add_node",
    "update_node",
    "remove_node",
    "start_node",
    "start_node_killing_stale",
    "stop_node",
    "restart_node",
    "apply_config",
    "reset_config",
    "set_settings",
    "choose_data_dir",
    "delete_node_data",
    "fetch_release",
    "refresh_releases",
    "geoip",
];

/// `GET api/v1/session`: the session, and what the desktop's backend would tell the UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSession {
    pub role: Role,
    /// Seconds until the session ends, whatever it does meanwhile.
    pub expires_in: u64,
    /// The name the server's config gives this Zeal.
    pub name: String,
    /// zeal-headless's version.
    pub version: String,
    /// The UI the server embeds; `None` for its placeholder page.
    pub ui_build: Option<String>,
    /// Zeal's data folder on the server, where new nodes' folders go by default.
    pub default_data_dir: String,
}

/// [`WebPoll::owns`]'s key in the answer, and the event the UI's page feeds it to.
pub const OWNS: &str = "owns";

/// What `headless.toml` owns now (docs/WEB.md, "What headless.toml owns"): the website shows it
/// read-only, and the server refuses a change to it (422). The desktop has no such file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileOwns {
    /// The nodes the file names, or follow mode runs: their program, ports, network, data
    /// folder and start when Zeal opens are the file's, and they cannot be removed.
    pub nodes: Vec<NodeId>,
    /// `status_addr`.
    pub status_addr: bool,
    /// `[alerts]`.
    pub alerts: bool,
    /// `[perf]`: measuring block arrival.
    pub perf: bool,
    /// `[map] crawl`: network crawling.
    pub crawl: bool,
    /// `[map] geoip = true` in the file Zeal started with: Zeal keeps the GeoIP table current.
    pub geoip: bool,
}

impl FileOwns {
    /// Whether the file owns `node`.
    pub fn node(&self, node: &NodeId) -> bool {
        self.nodes.contains(node)
    }
}

/// `web_poll`: whole, what the desktop's `nodes`, `status`, `herd` and `tick` events bring.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WebPoll {
    /// The server's clock, in ms since the Unix epoch, which the UI's clock follows.
    pub server_now_ms: u64,
    pub nodes: Vec<NodeInfo>,
    pub statuses: Vec<NodeEvent<Status>>,
    pub herds: Vec<HerdView>,
    /// A full tick; `None`, and no key, while there is nothing to tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick: Option<Tick>,
    /// What `headless.toml` owns now.
    #[serde(default)]
    pub owns: FileOwns,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_round_trips_with_the_keys_the_ui_reads() {
        let session = WebSession {
            role: Role::Viewer,
            expires_in: 86_400,
            name: "bench".into(),
            version: "1.0.0".into(),
            ui_build: Some("0123456789abcdef".into()),
            default_data_dir: "/var/lib/zeal".into(),
        };
        let json = serde_json::to_value(&session).expect("a session serializes");
        let mut keys: Vec<&str> = (json.as_object().expect("an object").keys())
            .map(String::as_str)
            .collect();
        let mut expected = [
            "role",
            "expires_in",
            "name",
            "version",
            "ui_build",
            "default_data_dir",
        ];
        keys.sort_unstable();
        expected.sort_unstable();
        assert_eq!(keys, expected);
        assert_eq!(json["role"], "viewer");
        let back: WebSession = serde_json::from_value(json).expect("it reads back");
        assert_eq!(back, session);
        let admin = serde_json::to_value(Role::Admin).expect("a role serializes");
        assert_eq!(admin, "admin");
        assert_eq!(
            [Role::Admin, Role::Viewer].map(Role::as_str),
            ["admin", "viewer"]
        );
    }
}

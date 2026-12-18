//! What the website (`zeal-headless`, docs/WEB.md) answers that the desktop app never sends.

use serde::{Deserialize, Serialize};

use crate::{NodeEvent, NodeInfo, Status, Tick, herd::HerdView};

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
    /// Whether the server runs the releases Zeal downloads.
    pub releases_offered: bool,
    /// Whether the server offers a bundled zebrad: never.
    pub bundled_offered: bool,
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
            releases_offered: true,
            bundled_offered: false,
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
            "releases_offered",
            "bundled_offered",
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

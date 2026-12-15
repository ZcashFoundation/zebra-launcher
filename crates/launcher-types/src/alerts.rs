//! Zeal's alerts (docs/ALERTS.md): what its rules raise about the nodes and their chains, for
//! the webhook, `events.jsonl`, the status document and the desktop's alert list.

use serde::{Deserialize, Serialize};

use crate::{Network, NodeId, status::Mode};

/// The longest webhook or heartbeat URL Zeal takes, in bytes.
pub const MAX_URL_LEN: usize = 2048;

/// Where and how Zeal sends its alerts (docs/ALERTS.md, "Webhook"). Missing fields take their
/// default, so older files keep loading.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertSettings {
    /// The URL alerts are POSTed to, a secret: never logged, and shown elsewhere only hashed.
    pub webhook_url: Option<String>,
    pub webhook_format: WebhookFormat,
    /// A URL Zeal GETs every 5 minutes while its alerts work, for a dead man's switch.
    pub heartbeat_url: Option<String>,
    /// A digest of every node goes out 10 minutes after the start, then every 24 h.
    pub digest: bool,
    /// UNREACHABLE and REACHABLE are sent too; they are recorded either way.
    pub unreachable: bool,
}

impl AlertSettings {
    /// The defaults in `mode`: UNREACHABLE is sent from `zeal-headless` only, as a desktop
    /// behind NAT is unreachable by design.
    pub fn for_mode(mode: Mode) -> Self {
        Self {
            webhook_url: None,
            webhook_format: WebhookFormat::Text,
            heartbeat_url: None,
            digest: true,
            unreachable: mode == Mode::Headless,
        }
    }
}

impl Default for AlertSettings {
    fn default() -> Self {
        Self::for_mode(Mode::Desktop)
    }
}

/// The body of a webhook POST.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookFormat {
    /// `{"text":"[<name>] <text>"}`, for Slack and Google Chat.
    #[default]
    Text,
    /// `{"zeal":"<name>","alert":<Alert>}`.
    Json,
}

/// Whether `url` is one Zeal sends to: `http://` or `https://` with something after it, at
/// most [`MAX_URL_LEN`] bytes, with no whitespace or control character.
pub fn is_webhook_url(url: &str) -> bool {
    let rest = ["http://", "https://"].iter().find_map(|scheme| {
        url.get(..scheme.len())
            .filter(|s| s.eq_ignore_ascii_case(scheme))
            .map(|_| &url[scheme.len()..])
    });
    let clean = !url.chars().any(|c| c.is_whitespace() || c.is_control());
    url.len() <= MAX_URL_LEN && clean && rest.is_some_and(|rest| !rest.is_empty())
}

/// One alert.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    /// When it was raised, in Unix seconds.
    pub at: u64,
    pub kind: AlertKind,
    /// The network it is about; `None`, and absent on the wire, for one about Zeal itself, a
    /// volume or a release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
    /// The node it is about; `None`, and absent on the wire, for one about a network or Zeal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    /// One line, built only from typed values: the kind, node ids, the network, heights, hex
    /// hashes, the phase, exit classes and codes, counts and times. Never what a node or the
    /// system wrote, so it is safe to show and send anywhere.
    pub text: String,
    /// What the node or the system said about it, free text: an exit's detail, a panic message.
    /// Only the webhook and `events.jsonl` append it to `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What an alert is about; docs/ALERTS.md says when each is raised. On the wire it is the
/// snake_case name (`chain_split`, ...), and an alert's text starts with it in capitals and
/// words ("CHAIN SPLIT"). Each clear follows its raise: SplitResolved after ChainSplit,
/// ChainResumed after ChainStalled, Recovered after Stalled, DiskOk after DiskLow, PeersOk after
/// NoOutbound, Spread after Concentrated, Reachable after Unreachable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    ChainSplit,
    SplitResolved,
    ChainStalled,
    ChainResumed,
    Stalled,
    Recovered,
    Synced,
    SyncTimeout,
    EndOfSupport,
    Retired,
    GaveUp,
    DiskLow,
    DiskOk,
    VerifyFailed,
    ZealError,
    NoOutbound,
    PeersOk,
    Concentrated,
    Spread,
    Unreachable,
    Reachable,
    Versions,
    Digest,
    /// `zeal-headless notify-test`'s; no rule raises it.
    Test,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_urls_are_http_or_https_and_bounded() {
        for good in [
            "https://hooks.slack.com/services/T0/B0/x",
            "HTTP://127.0.0.1:9/h",
        ] {
            assert!(is_webhook_url(good), "{good}");
        }
        let long = format!("https://h/{}", "a".repeat(MAX_URL_LEN));
        for bad in [
            "",
            "https://",
            "ftp://h/x",
            "https://h/a b",
            "https://h/\n",
            "h/x",
            &long,
        ] {
            assert!(!is_webhook_url(bad), "{bad}");
        }
        // UNREACHABLE is sent from headless only, and an older file without the section
        // reads as the desktop's defaults.
        assert!(AlertSettings::for_mode(Mode::Headless).unreachable);
        let settings: AlertSettings = serde_json::from_str("{}").expect("all defaults");
        assert_eq!(settings, AlertSettings::default());
        assert!(settings.digest && !settings.unreachable);
    }

    #[test]
    fn an_alert_travels_without_an_empty_detail_node_or_network() {
        let alert = Alert {
            at: 1_765_000_000,
            kind: AlertKind::GaveUp,
            network: Some(Network::Mainnet),
            node: NodeId::new("zebrad-mainnet"),
            text: "GAVE UP zebrad-mainnet: port_in_use after 0 restarts".into(),
            detail: None,
        };
        let json = serde_json::to_value(&alert).unwrap();
        assert_eq!(json["kind"], "gave_up");
        assert_eq!(json["network"], "mainnet");
        assert!(json.get("detail").is_none());
        assert_eq!(serde_json::from_value::<Alert>(json).unwrap(), alert);
        // An alert about a network has no node; one about Zeal, no network either.
        for network in [Some(Network::Mainnet), None] {
            let alert = Alert {
                network,
                node: None,
                ..alert.clone()
            };
            let json = serde_json::to_value(&alert).unwrap();
            assert!(json.get("node").is_none(), "{json}");
            assert_eq!(json.get("network").is_some(), network.is_some(), "{json}");
            assert_eq!(serde_json::from_value::<Alert>(json).unwrap(), alert);
        }
    }
}

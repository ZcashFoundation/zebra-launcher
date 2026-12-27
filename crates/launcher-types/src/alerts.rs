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

/// One alert (docs/ALERTS.md, "An alert").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub at: u64,
    pub kind: AlertKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    /// Built only from typed values, never what a node or the system wrote: safe to show and
    /// send anywhere.
    pub text: String,
    /// Free text from the node or the system, which only the webhook and `events.jsonl` add.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What an alert is about (docs/ALERTS.md, "Rules"): the snake_case name on the wire, and in
/// capitals and words at the start of its text ("CHAIN SPLIT"). Each clear follows its raise.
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

/// A kind's name in words: its label in the alert's text ("CHAIN SPLIT") in sentence case.
pub fn kind_label(kind: AlertKind) -> &'static str {
    use AlertKind::*;
    match kind {
        ChainSplit => "Chain split",
        SplitResolved => "Split resolved",
        ChainStalled => "Chain stalled",
        ChainResumed => "Chain resumed",
        Stalled => "Stalled",
        Recovered => "Recovered",
        Synced => "Synced",
        SyncTimeout => "Sync timeout",
        EndOfSupport => "End of support",
        Retired => "Retired",
        GaveUp => "Gave up",
        DiskLow => "Disk low",
        DiskOk => "Disk OK",
        VerifyFailed => "Verify failed",
        ZealError => "Zeal error",
        NoOutbound => "No outbound",
        PeersOk => "Peers OK",
        Concentrated => "Concentrated",
        Spread => "Spread",
        Unreachable => "Unreachable",
        Reachable => "Reachable",
        Versions => "Versions",
        Digest => "Digest",
        Test => "Test",
    }
}

/// The alert that closes `kind`, for a kind that stays open until then.
pub fn closed_by(kind: AlertKind) -> Option<AlertKind> {
    use AlertKind::*;
    Some(match kind {
        ChainSplit => SplitResolved,
        ChainStalled => ChainResumed,
        Stalled => Recovered,
        DiskLow => DiskOk,
        NoOutbound => PeersOk,
        Concentrated => Spread,
        Unreachable => Reachable,
        _ => return None,
    })
}

/// `alert`'s text after its kind's label, and after its node's id when it names one.
pub fn rest(alert: &Alert) -> &str {
    let label = kind_label(alert.kind).to_uppercase();
    let text = alert
        .text
        .strip_prefix(&label)
        .unwrap_or(&alert.text)
        .trim_start();
    let text = match &alert.node {
        Some(id) => text.strip_prefix(id.as_str()).unwrap_or(text),
        None => text,
    };
    text.trim_start_matches(':').trim()
}

/// What an alert is about besides its node: the volume or nodes before the colon of an alert
/// about no node (DISK LOW's), so DISK OK closes the DISK LOW of its volume only.
fn subject(alert: &Alert) -> &str {
    match alert.node {
        Some(_) => "",
        None => rest(alert).split(':').next().unwrap_or(""),
    }
}

/// The alerts about `network` or about none (Zeal, a volume), newest first.
pub fn about(alerts: &[Alert], network: Network) -> Vec<&Alert> {
    let about = |alert: &&Alert| alert.network.is_none_or(|of| of == network);
    alerts.iter().rev().filter(about).collect()
}

/// The alerts of `alerts` (newest first) still open: raised, and not closed since by the alert
/// that closes them for the same node, network and volume. Newest first.
pub fn open(alerts: &[&Alert]) -> Vec<Alert> {
    let mut open: Vec<&Alert> = Vec::new();
    let same = |a: &Alert, b: &Alert, kind| {
        a.kind == kind && a.node == b.node && a.network == b.network && subject(a) == subject(b)
    };
    for alert in alerts.iter().rev() {
        if closed_by(alert.kind).is_some() {
            open.retain(|held| !same(held, alert, alert.kind));
            open.push(alert);
        } else if let Some(raised) = (open.iter())
            .find(|held| closed_by(held.kind) == Some(alert.kind) && same(held, alert, held.kind))
            .map(|held| held.kind)
        {
            open.retain(|held| !same(held, alert, raised));
        }
    }
    open.into_iter().rev().cloned().collect()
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

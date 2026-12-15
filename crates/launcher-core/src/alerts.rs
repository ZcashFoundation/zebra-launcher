//! Zeal's alerts (docs/ALERTS.md). [`rules`] decides, from what the nodes and the herds show,
//! which alerts to raise; [`status`] builds the status document from the same view. Both are
//! pure, so every rule and field is a test with a fake clock. [`actor`] runs them on what Zeal's
//! other actors publish, and keeps their state and every alert on disk ([`store`]).
//! [`notifier`] sends the alerts to a webhook, with a heartbeat and a daily [`digest`].

pub mod actor;
pub mod digest;
pub mod notifier;
pub mod rules;
pub mod status;
pub mod store;

pub use actor::{AlertsConfig, Forget, NotifierHealth, Sources, channel, spawn};
pub use rules::{Clock, NodeObs, Observation, RuleState, Rules, SyncRecord, Thresholds, ZealObs};

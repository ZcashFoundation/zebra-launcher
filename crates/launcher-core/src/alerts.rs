//! Zeal's alerts (docs/ALERTS.md). [`rules`] decides, from what the nodes and the herds show,
//! which alerts to raise; [`status`] builds the status document from the same view. Both are
//! pure, so every rule and field is a test with a fake clock.

pub mod rules;
pub mod status;

pub use rules::{Clock, NodeObs, Observation, RuleState, Rules, SyncRecord, Thresholds, ZealObs};

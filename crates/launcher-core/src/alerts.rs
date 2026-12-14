//! Zeal's alerts (docs/ALERTS.md). [`rules`] decides, from what the nodes and the herds show,
//! which alerts to raise; it is pure, so every rule is a test with a fake clock.

pub mod rules;

pub use rules::{Clock, NodeObs, Observation, RuleState, Rules, SyncRecord, Thresholds, ZealObs};

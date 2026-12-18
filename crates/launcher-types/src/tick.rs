//! One coalesced update of what changed: each node's statistics, details, RPC problem,
//! metrics and resources, the last sample of its newest run that ended and its log counts, the
//! computer's resources and Zeal's own row, carried only when they changed since the previous
//! tick. The backend builds it every 5 s
//! (`launcher_core::tick::TickBuilder`) and sends it as the `tick` event
//! ([`events::TICK`](crate::events::TICK)).
//!
//! Every value can be unchanged, `None` (no node is running, say) or a new value, so each is
//! an `Option<Option<T>>`: the outer `None` means unchanged. On the wire an unchanged value
//! has no key at all and a `None` is `null`, which plain serde could not tell apart. A node's log
//! counts are never `None`, so they are an `Option<LogCounts>`, `None` when unchanged.

use serde::{Deserialize, Serialize};

use crate::{
    LogCounts, MachineResources, MetricsSnapshot, NodeDetails, NodeId, NodeResources, NodeStats,
    RpcProblem,
};

/// What changed since the previous tick. A value left out (`None`) is unchanged; a node left
/// out of [`Tick::nodes`] has no changed value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tick {
    /// When the backend built the tick, in milliseconds since the Unix epoch on its clock.
    pub at_ms: u64,
    /// The nodes with a changed value, in the node list's order.
    pub nodes: Vec<NodeTick>,
    /// The computer's resources ([`MachineResources`]).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "change")]
    pub machine: Option<Option<MachineResources>>,
    /// Zeal's own row ([`NodeResources`] of run 0).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "change")]
    pub zeal: Option<Option<NodeResources>>,
}

/// One node's changed values. Each field is `None` when it is unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeTick {
    /// The node.
    pub id: NodeId,
    /// The latest RPC poll ([`NodeStats`]).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "change")]
    pub stats: Option<Option<NodeStats>>,
    /// The details behind the statistics ([`NodeDetails`]).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "change")]
    pub details: Option<Option<NodeDetails>>,
    /// Zeal's RPC calls to the node are failing ([`RpcProblem`]); `None` once the tip answers
    /// again, or the node stops.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "change")]
    pub rpc_error: Option<Option<RpcProblem>>,
    /// The latest read of its metrics page ([`MetricsSnapshot`]).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "change")]
    pub metrics: Option<Option<MetricsSnapshot>>,
    /// The newest sample of its process tree ([`NodeResources`]).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "change")]
    pub resources: Option<Option<NodeResources>>,
    /// The last sample of its newest run whose sample was withdrawn ([`NodeResources`]): the
    /// run ended, or its reader failed. A run's final reading comes milliseconds before its
    /// `resources` turns `None`, so both usually change within one tick, which then carries
    /// only that `None` in `resources`: this carries the final reading. A viewer files it
    /// before `resources`. A tick with every value carries it again. `None` until a run's
    /// sample was withdrawn.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "change")]
    pub ended: Option<Option<NodeResources>>,
    /// How many WARN, ERROR and stderr lines its current run logged, and WARN and ERROR lines
    /// all its runs logged ([`LogCounts`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs: Option<LogCounts>,
}

/// Serde for a value that may be unchanged: `None` has no key, so the field needs
/// `#[serde(default, skip_serializing_if = "Option::is_none")]`, and `Some(value)` is the
/// value as `Option<T>` writes it, `null` for `Some(None)`.
mod change {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::Error};

    pub fn serialize<S: Serializer, T: Serialize>(
        value: &Option<Option<T>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => value.serialize(serializer),
            // Written as anything, it would read back as a change.
            None => Err(S::Error::custom(
                "an unchanged value has no key: skip it with `skip_serializing_if`",
            )),
        }
    }

    /// A key that is present, `null` included, is a change.
    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::{MetricFamily, MetricKind, MetricSample, Platform, RpcProblemKind};

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn id(name: &str) -> NodeId {
        NodeId::new(name).expect("the test's ids are valid")
    }

    fn metrics() -> MetricsSnapshot {
        MetricsSnapshot {
            at: at(1_800_000_000),
            families: vec![MetricFamily {
                name: "zcash_net_peers".into(),
                kind: MetricKind::Gauge,
                help: None,
                samples: vec![MetricSample {
                    name: "zcash_net_peers".into(),
                    labels: Vec::new(),
                    value: 8.0,
                }],
            }],
            peers: None,
            turned_away: None,
            handshake: None,
        }
    }

    fn zeal() -> NodeResources {
        NodeResources {
            run: 0,
            at: at(1_800_000_000),
            spawned_at: at(1_799_999_000),
            run_secs: 1_000.0,
            platform: Platform::Linux,
            cpu_secs: 3.5,
            cpu_cores: Some(0.002),
            memory_bytes: 41_000_000,
            peak_memory_bytes: 43_000_000,
            committed_bytes: None,
            read_bytes: Some(1_000),
            written_bytes: Some(20_000),
            processes: 1,
            threads: Some(24),
            descriptors: Some(60),
            fd_limit: None,
            members: Vec::new(),
        }
    }

    #[test]
    fn a_tick_round_trips_unchanged_and_none_apart() {
        let tick = Tick {
            at_ms: 1_800_000_000_123,
            nodes: vec![NodeTick {
                id: id("zebrad-mainnet"),
                stats: Some(None),
                details: None,
                rpc_error: Some(Some(RpcProblem {
                    message: "could not read the RPC cookie".into(),
                    since: at(1_799_999_990),
                    failures: 4,
                    kind: RpcProblemKind::Cookie,
                })),
                metrics: Some(Some(metrics())),
                resources: None,
                ended: Some(Some(zeal())),
                logs: Some(LogCounts {
                    warn: 2,
                    problems_total: 9,
                    ..LogCounts::new(7)
                }),
            }],
            machine: None,
            zeal: Some(Some(zeal())),
        };
        let json = serde_json::to_value(&tick).expect("a tick serializes");
        assert_eq!(json["at_ms"], 1_800_000_000_123u64);
        assert!(
            json.get("machine").is_none(),
            "unchanged has no key: {json}"
        );
        assert_eq!(json["zeal"]["run"], 0);
        let node = &json["nodes"][0];
        assert_eq!(node["id"], "zebrad-mainnet");
        assert!(node["stats"].is_null(), "None is null: {json}");
        assert!(node.get("stats").is_some(), "None has its key: {json}");
        assert!(
            node.get("details").is_none(),
            "unchanged has no key: {json}"
        );
        assert!(
            node.get("resources").is_none(),
            "unchanged has no key: {json}"
        );
        assert_eq!(node["metrics"]["families"][0]["name"], "zcash_net_peers");
        assert_eq!(node["rpc_error"]["kind"], "cookie");
        assert_eq!(node["rpc_error"]["failures"], 4);
        assert_eq!(node["ended"]["cpu_secs"], 3.5);
        assert_eq!(
            node["logs"],
            serde_json::json!({"run": 7, "warn": 2, "error": 0, "stderr": 0, "problems_total": 9})
        );
        let back: Tick = serde_json::from_value(json).expect("a tick deserializes");
        assert_eq!(back, tick);

        // The other way round: a `null` machine is now `None`, an absent Zeal row unchanged.
        let tick = Tick {
            at_ms: 0,
            nodes: Vec::new(),
            machine: Some(None),
            zeal: None,
        };
        let text = serde_json::to_string(&tick).expect("a tick serializes");
        assert_eq!(text, r#"{"at_ms":0,"nodes":[],"machine":null}"#);
        let back: Tick = serde_json::from_str(&text).expect("a tick deserializes");
        assert_eq!(back, tick);

        // A node with only its id: nothing about it changed.
        let back: Tick = serde_json::from_str(r#"{"at_ms":5,"nodes":[{"id":"zakura"}]}"#)
            .expect("a tick deserializes");
        assert_eq!(
            back.nodes,
            vec![NodeTick {
                id: id("zakura"),
                stats: None,
                details: None,
                rpc_error: None,
                metrics: None,
                resources: None,
                ended: None,
                logs: None,
            }]
        );
        assert_eq!((back.machine, back.zeal), (None, None));
    }

    #[test]
    fn an_unchanged_value_written_without_its_skip_is_an_error() {
        #[derive(Serialize)]
        struct Forgot {
            #[serde(with = "change")]
            value: Option<Option<u32>>,
        }
        assert!(serde_json::to_string(&Forgot { value: None }).is_err());
        assert_eq!(
            serde_json::to_string(&Forgot { value: Some(None) }).expect("a change serializes"),
            r#"{"value":null}"#
        );
    }
}

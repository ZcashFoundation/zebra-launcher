//! The history Recorder: a row every 10 s for each node, for Zeal and for the computer,
//! stored on disk so charts reach past a restart of Zeal.
//!
//! [`store`] holds the files: each series' rows in three tiers, its `node.json` (the
//! lifetime counters the rows count from) and its `runs.jsonl`, with their bounds and the
//! recovery after a crash of Zeal.

pub mod store;

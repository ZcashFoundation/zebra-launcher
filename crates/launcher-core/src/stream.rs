//! The app's stream helpers that do not depend on Tauri: the log batching loop
//! behind its log channel, and the throttle behind its herd events.

use std::{sync::Arc, time::Duration};

use launcher_types::LogLine;
use tokio::{
    sync::{broadcast::error::RecvError, watch},
    time::MissedTickBehavior,
};

use crate::supervisor::LogSubscription;

/// How long log lines are collected before a batch is sent.
pub const LOG_BATCH_INTERVAL: Duration = Duration::from_millis(100);
/// A batch is sent early once it holds this many lines.
pub const MAX_LOG_BATCH: usize = 1000;

/// Sends the watch's value now and after every change, waiting `interval` after each send: the
/// latest value always arrives, and the ones in between may not.
pub async fn throttle<T: Clone>(
    mut rx: watch::Receiver<T>,
    interval: Duration,
    mut send: impl FnMut(T),
) {
    loop {
        let value = rx.borrow_and_update().clone();
        send(value);
        tokio::time::sleep(interval).await;
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// The batching loop behind the bridge's `forward_logs`, independent of Tauri.
///
/// `send` returns false when the receiver is gone; `active` returns false
/// when this forwarder has been replaced. When the live feed lags, a
/// [`gap_marker`] takes the place of the dropped lines.
pub async fn pump_logs(
    subscription: LogSubscription,
    mut send: impl FnMut(Vec<LogLine>) -> bool,
    active: impl Fn() -> bool,
) {
    let LogSubscription { history, mut live } = subscription;
    for chunk in history.chunks(MAX_LOG_BATCH) {
        if !active() || !send(chunk.iter().map(|line| LogLine::clone(line)).collect()) {
            return;
        }
    }

    let mut batch = Vec::new();
    let mut dropped = 0u64;
    let mut tick = tokio::time::interval(LOG_BATCH_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            received = live.recv() => match received {
                Ok(line) => {
                    if dropped > 0 {
                        batch.push(gap_marker(dropped, line.seq));
                        dropped = 0;
                    }
                    batch.push(Arc::unwrap_or_clone(line));
                    if batch.len() >= MAX_LOG_BATCH && !send(std::mem::take(&mut batch)) {
                        return;
                    }
                }
                Err(RecvError::Lagged(n)) => dropped += n,
                Err(RecvError::Closed) => {
                    if !batch.is_empty() {
                        send(batch);
                    }
                    return;
                }
            },
            _ = tick.tick() => {
                if !active() {
                    return;
                }
                if !batch.is_empty() && !send(std::mem::take(&mut batch)) {
                    return;
                }
            }
        }
    }
}

/// A launcher line standing in for `dropped` lines the UI fell behind on
/// ([`LogLine::gap_marker`]), placed before the live line with `next_seq`: it
/// takes the sequence number of the last dropped line, `next_seq - 1`.
pub fn gap_marker(dropped: u64, next_seq: u64) -> LogLine {
    LogLine::gap_marker(dropped, next_seq.saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use launcher_types::LogStream;
    use tokio::sync::broadcast;

    use super::*;

    fn line(seq: u64) -> Arc<LogLine> {
        Arc::new(LogLine {
            seq,
            stream: LogStream::Stdout,
            timestamp: None,
            level: None,
            spans: None,
            target: None,
            message: format!("line {seq}"),
            dropped: None,
        })
    }

    #[tokio::test]
    async fn history_then_live_with_a_gap_marker() {
        let (tx, live) = broadcast::channel(2);
        // Five lines into a two-slot channel: the receiver lags by three
        // (2, 3 and 4) and still gets 5 and 6.
        for seq in 2..7 {
            tx.send(line(seq)).expect("send");
        }
        drop(tx);
        let subscription = LogSubscription {
            history: vec![line(0), line(1)],
            live,
        };
        let mut batches = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            pump_logs(
                subscription,
                |batch| {
                    batches.push(batch);
                    true
                },
                || true,
            ),
        )
        .await
        .expect("the pump ends when the feed closes");

        let lines: Vec<LogLine> = batches.into_iter().flatten().collect();
        let seqs: Vec<u64> = lines.iter().map(|l| l.seq).collect();
        assert_eq!(seqs, vec![0, 1, 4, 5, 6]);
        assert_eq!(lines[2].stream, LogStream::Launcher);
        assert_eq!(lines[2].dropped, Some(3));
        assert_eq!(lines[2].message, "3 lines dropped");
        assert!(lines.iter().filter(|line| line.is_gap_marker()).count() == 1);
    }

    #[tokio::test]
    async fn throttled_events_end_on_the_latest() {
        let (tx, rx) = watch::channel(0u32);
        let (sent_tx, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(throttle(rx, Duration::from_millis(100), move |value| {
            let _ = sent_tx.send(value);
        }));
        assert_eq!(sent.recv().await, Some(0));
        for value in 1..=10 {
            tx.send_replace(value);
        }
        // The changes made while it waited arrive as one: the latest.
        let next = tokio::time::timeout(Duration::from_secs(5), sent.recv())
            .await
            .expect("in time");
        assert_eq!(next, Some(10));
        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the forwarder ends with the watch")
            .expect("no panic");
        assert!(sent.try_recv().is_err(), "nothing else was sent");
    }

    #[test]
    fn gap_marker_shape() {
        let marker = gap_marker(7, 10);
        assert_eq!(marker.seq, 9);
        assert_eq!(marker.dropped, Some(7));
        let json = serde_json::to_value(&marker).expect("serialize");
        assert_eq!(json["stream"], "launcher");
        assert_eq!(json["dropped"], 7);
        // Ordinary lines carry no `dropped` key, so the field is invisible to them.
        let json = serde_json::to_value(&*line(3)).expect("serialize");
        assert!(json.get("dropped").is_none(), "{json}");
    }
}

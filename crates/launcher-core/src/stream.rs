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
///
/// Nothing is sent while `visible` ([`Visibility::watch`]) says the UI is hidden: a change
/// waits, and once the UI is shown the latest value goes out at once. Once `visible`'s sender
/// is gone, its last value holds. Ends when `rx`'s sender is gone.
///
/// [`Visibility::watch`]: crate::tick::Visibility::watch
pub async fn throttle<T: Clone>(
    mut rx: watch::Receiver<T>,
    interval: Duration,
    mut visible: watch::Receiver<bool>,
    mut send: impl FnMut(T),
) {
    loop {
        // Hidden: the changes made meanwhile go out as one, the latest, once shown.
        loop {
            let shown = *visible.borrow_and_update();
            if shown {
                break;
            }
            tokio::select! {
                said = visible.changed() => if said.is_err() {
                    // Hidden for good: the value is never sent again.
                    sender_gone(&mut rx).await;
                    return;
                },
                changed = rx.changed() => if changed.is_err() {
                    return;
                },
            }
        }
        let value = rx.borrow_and_update().clone();
        send(value);
        tokio::time::sleep(interval).await;
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Waits until the watch's sender is gone.
pub(crate) async fn sender_gone<T>(rx: &mut watch::Receiver<T>) {
    while rx.changed().await.is_ok() {}
}

/// The batching loop behind the bridge's `forward_logs`, independent of Tauri.
///
/// `send` returns false when the receiver is gone; `active` returns false
/// when this forwarder has been replaced. When the live feed lags, a
/// [`gap_marker`] takes the place of the dropped lines. `idle` is called each
/// time the batch timer wakes the loop and finds no line to send: a wakeup
/// for nothing, which the footprint test (`tests/footprint.rs`) counts.
pub async fn pump_logs(
    subscription: LogSubscription,
    mut send: impl FnMut(Vec<LogLine>) -> bool,
    active: impl Fn() -> bool,
    mut idle: impl FnMut(),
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
                if batch.is_empty() {
                    idle();
                } else if !send(std::mem::take(&mut batch)) {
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use launcher_types::{LogLevel, LogStream};
    use tokio::sync::{broadcast, mpsc};

    use super::*;
    use crate::{
        process::ZebradCommand,
        supervisor::{self, SupervisorConfig},
        tick::Visibility,
    };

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

    fn seqs(batch: &[LogLine]) -> Vec<u64> {
        batch.iter().map(|line| line.seq).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_lagged_subscription_gets_its_lines_from_history_since() {
        // A supervisor whose zebrad is never started, with room for 4 live lines.
        let handle = supervisor::spawn(SupervisorConfig {
            broadcast_capacity: 4,
            ..SupervisorConfig::new(ZebradCommand::new("zebrad", "zebrad.toml"))
        })
        .expect("the supervisor starts");
        let subscription = handle.subscribe().await.expect("the actor runs");
        for n in 0..10 {
            assert!(
                handle.note(LogLevel::Info, "zeal::test", format!("note {n}")),
                "the command queue has room for 10"
            );
        }
        // The actor handles its commands in order: once this answers, the notes went out.
        let kept = handle.history_since(0).await.expect("the actor runs");
        let kept: Vec<u64> = kept.iter().map(|line| line.seq).collect();
        assert_eq!(kept, (0..10).collect::<Vec<_>>());

        let (sent_tx, mut sent) = mpsc::unbounded_channel();
        let pump = tokio::spawn(pump_logs(
            subscription,
            move |batch| sent_tx.send(batch).is_ok(),
            || true,
            || (),
        ));
        let mut lines: Vec<LogLine> = Vec::new();
        while lines.last().is_none_or(|line| line.seq < 9) {
            lines.extend(sent.recv().await.expect("the pump runs"));
        }
        // The feed kept the newest 4: a marker stands for the 6 lines before them.
        let marker = lines[0].clone();
        assert!(marker.is_gap_marker(), "{marker:?}");
        assert_eq!((marker.seq, marker.dropped), (5, Some(6)));
        assert_eq!(seqs(&lines[1..]), [6, 7, 8, 9]);

        // The marker names the lines to ask for: `dropped` lines, the last of them its own seq.
        let dropped = marker.dropped.expect("a marker counts its lines");
        let since = marker.seq + 1 - dropped;
        let filled = handle.history_since(since).await.expect("the actor runs");
        let gap: Vec<(u64, String)> = filled
            .iter()
            .take_while(|line| line.seq <= marker.seq)
            .map(|line| (line.seq, line.message.clone()))
            .collect();
        let expected: Vec<(u64, String)> = (0..6).map(|n| (n, format!("note {n}"))).collect();
        assert_eq!(gap, expected, "every dropped line, in order");

        // The feed closes with the actor, and the pump ends with it.
        handle.shutdown().await.expect("the actor shuts down");
        tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .expect("the pump ends with the feed")
            .expect("no panic");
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
                || (),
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

    #[tokio::test(start_paused = true)]
    async fn idle_counts_the_timer_wakeups_with_nothing_to_send() {
        let (tx, live) = broadcast::channel(16);
        let subscription = LogSubscription {
            history: Vec::new(),
            live,
        };
        let idle = Arc::new(AtomicU64::new(0));
        let (sent_tx, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let pump = tokio::spawn(pump_logs(
            subscription,
            move |batch| sent_tx.send(batch).is_ok(),
            || true,
            {
                let idle = idle.clone();
                move || {
                    idle.fetch_add(1, Ordering::Relaxed);
                }
            },
        ));

        // A silent feed: the timer fires at once and then every interval, each time for nothing.
        tokio::time::sleep(LOG_BATCH_INTERVAL * 3 + LOG_BATCH_INTERVAL / 2).await;
        assert_eq!(
            idle.load(Ordering::Relaxed),
            4,
            "wakeups at 0, 100, 200 and 300 ms"
        );

        // A wakeup that finds a line sends it and is not idle.
        tx.send(line(0)).expect("the pump still listens");
        let batch = tokio::time::timeout(LOG_BATCH_INTERVAL * 2, sent.recv())
            .await
            .expect("the next wakeup sends the line")
            .expect("the pump still runs");
        assert_eq!(batch.iter().map(|l| l.seq).collect::<Vec<_>>(), vec![0]);
        assert_eq!(
            idle.load(Ordering::Relaxed),
            4,
            "the wakeup at 400 ms had a line"
        );

        drop(tx);
        pump.await.expect("the pump ends when the feed closes");
    }

    #[tokio::test]
    async fn throttled_events_end_on_the_latest() {
        let (tx, rx) = watch::channel(0u32);
        let (sent_tx, mut sent) = tokio::sync::mpsc::unbounded_channel();
        // Its sender gone, the visibility stays as it was: shown.
        let visible = Visibility::default().watch();
        let task = tokio::spawn(throttle(
            rx,
            Duration::from_millis(100),
            visible,
            move |value| {
                let _ = sent_tx.send(value);
            },
        ));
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

    #[tokio::test(start_paused = true)]
    async fn a_throttled_watch_waits_while_hidden_and_sends_the_latest_on_show() {
        let interval = Duration::from_secs(1);
        let (tx, rx) = watch::channel(0u32);
        let visibility = Visibility::default();
        let (sent_tx, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(throttle(rx, interval, visibility.watch(), move |value| {
            let _ = sent_tx.send(value);
        }));
        assert_eq!(sent.recv().await, Some(0), "shown at start: sent at once");

        // Hidden: the changes wait, long past the interval.
        visibility.set(false);
        for value in 1..=3 {
            tx.send_replace(value);
        }
        tokio::time::sleep(interval * 10).await;
        tx.send_replace(4);
        tokio::time::sleep(interval * 10).await;
        assert!(sent.try_recv().is_err(), "nothing goes out while hidden");

        // Shown: the latest goes out at once.
        let shown_at = start.elapsed();
        visibility.set(true);
        assert_eq!(sent.recv().await, Some(4));
        assert_eq!(start.elapsed(), shown_at, "at once");

        // Shown, a change waits out the interval after the previous send, as before.
        tx.send_replace(5);
        assert_eq!(sent.recv().await, Some(5));
        assert_eq!(start.elapsed(), shown_at + interval);

        // Hidden and shown again with nothing changed: there is nothing to send.
        visibility.set(false);
        tokio::time::sleep(interval * 3).await;
        visibility.set(true);
        tokio::time::sleep(interval * 3).await;
        assert!(sent.try_recv().is_err(), "nothing changed while hidden");

        // The watch ends while a change waits for a show: the forwarder ends with it.
        visibility.set(false);
        tx.send_replace(6);
        tokio::time::sleep(interval * 2).await;
        drop(tx);
        tokio::time::timeout(interval, task)
            .await
            .expect("the forwarder ends with the watch, hidden or not")
            .expect("no panic");
        assert!(sent.recv().await.is_none(), "nothing went out while hidden");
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

//! The app's stream helpers that do not depend on Tauri: the log batching loop
//! behind its log channel, and the throttle behind its herd events.

use std::{sync::Arc, time::Duration};

use launcher_types::LogLine;
use tokio::{
    sync::{broadcast::error::RecvError, watch},
    time::Instant,
};

use crate::supervisor::LogSubscription;

/// How long a batch waits for more lines after its first: a one-shot deadline, armed only
/// while a batch is pending.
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
/// The history goes out first, in batches of at most [`MAX_LOG_BATCH`] lines. Then each live
/// line that finds no batch pending starts one and arms a one-shot deadline
/// [`LOG_BATCH_INTERVAL`] away; the lines that come before it join the batch, which goes out
/// at the deadline, or at once when it holds [`MAX_LOG_BATCH`] lines. With no batch pending no
/// deadline is armed, so an idle feed wakes nothing.
///
/// `send` returns false when the receiver is gone. `active` returns false once this forwarder
/// has been replaced, and `replaced` completes then ([`LogTurn::replaced`]): the pump ends at
/// once, with nothing to send too, so a quiet node's forwarder does not keep its feed and its
/// channel until the node's next line. `active` is still asked before every send, so nothing
/// goes out once it was replaced, whichever wakeup the pump takes first. When the live feed
/// lags, a [`gap_marker`] takes the place of the dropped lines. `idle` is called each time the
/// deadline wakes the loop and finds no line to send: a wakeup for nothing, which the
/// footprint test (`tests/footprint.rs`) counts, and which the deadline's arming leaves at
/// none.
///
/// [`LogTurn::replaced`]: crate::registry::LogTurn::replaced
pub async fn pump_logs(
    subscription: LogSubscription,
    mut send: impl FnMut(Vec<LogLine>) -> bool,
    active: impl Fn() -> bool,
    replaced: impl Future<Output = ()>,
    mut idle: impl FnMut(),
) {
    let LogSubscription { history, mut live } = subscription;
    for chunk in history.chunks(MAX_LOG_BATCH) {
        if !active() || !send(chunk.iter().map(|line| LogLine::clone(line)).collect()) {
            return;
        }
    }
    drop(history);

    let mut batch = Vec::new();
    // The lines the live feed dropped since the last line sent: a gap marker stands for them.
    let mut dropped = 0u64;
    // Armed while `batch` waits: one timer, reset for each batch, and polled only then.
    let deadline = tokio::time::sleep(LOG_BATCH_INTERVAL);
    tokio::pin!(deadline);
    let mut armed = false;
    tokio::pin!(replaced);
    loop {
        tokio::select! {
            // A newer subscription, or none, took over: whatever waits is not sent.
            () = &mut replaced => return,
            received = live.recv() => match received {
                Ok(line) => {
                    if batch.is_empty() {
                        deadline.as_mut().reset(Instant::now() + LOG_BATCH_INTERVAL);
                        armed = true;
                    }
                    if dropped > 0 {
                        batch.push(gap_marker(dropped, line.seq));
                        dropped = 0;
                    }
                    batch.push(Arc::unwrap_or_clone(line));
                    if batch.len() >= MAX_LOG_BATCH {
                        armed = false;
                        if !active() || !send(std::mem::take(&mut batch)) {
                            return;
                        }
                    }
                }
                Err(RecvError::Lagged(n)) => dropped = dropped.saturating_add(n),
                Err(RecvError::Closed) => {
                    if !batch.is_empty() && active() {
                        send(batch);
                    }
                    return;
                }
            },
            () = &mut deadline, if armed => {
                armed = false;
                if batch.is_empty() {
                    idle();
                } else if !active() || !send(std::mem::take(&mut batch)) {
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
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use launcher_types::{LogLevel, LogStream};
    use tokio::sync::{Notify, broadcast, mpsc};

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
            std::future::pending(),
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
                std::future::pending(),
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

    /// Counts the calls a pump makes to its `active` and `idle`, and says whether it was
    /// replaced.
    #[derive(Default)]
    struct Calls {
        active: Arc<AtomicU64>,
        idle: Arc<AtomicU64>,
        /// What `active` answers, the other way round.
        replaced: Arc<AtomicBool>,
        /// Completes the pump's `replaced` future.
        replace: Arc<Notify>,
    }

    impl Calls {
        /// Replaces the pump, as a newer turn does: `active` says so, and its `replaced`
        /// completes.
        fn replace(&self) {
            self.replaced.store(true, Ordering::Relaxed);
            self.replace.notify_one();
        }

        fn active(&self) -> u64 {
            self.active.load(Ordering::Relaxed)
        }

        fn idle(&self) -> u64 {
            self.idle.load(Ordering::Relaxed)
        }
    }

    /// A pump of `history` then `live`, that counts its calls in `calls` and sends its batches
    /// to the returned receiver.
    fn spawn_pump(
        history: Vec<Arc<LogLine>>,
        live: broadcast::Receiver<Arc<LogLine>>,
        calls: &Calls,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::UnboundedReceiver<Vec<LogLine>>,
    ) {
        let (sent_tx, sent) = mpsc::unbounded_channel();
        let active = calls.active.clone();
        let replaced = calls.replaced.clone();
        let replace = calls.replace.clone();
        let idle = calls.idle.clone();
        let pump = tokio::spawn(pump_logs(
            LogSubscription { history, live },
            move |batch| sent_tx.send(batch).is_ok(),
            move || {
                active.fetch_add(1, Ordering::Relaxed);
                !replaced.load(Ordering::Relaxed)
            },
            async move { replace.notified().await },
            move || {
                idle.fetch_add(1, Ordering::Relaxed);
            },
        ));
        (pump, sent)
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_pump_does_not_wake() {
        let (tx, live) = broadcast::channel(16);
        let calls = Calls::default();
        let (pump, mut sent) = spawn_pump(Vec::new(), live, &calls);

        // A silent feed: no batch is pending, so no deadline is armed and nothing wakes.
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(calls.active(), 0, "not checked once in 10 s");
        assert_eq!(calls.idle(), 0, "no wakeup for nothing");
        assert!(sent.try_recv().is_err());

        // A line arms the deadline once: one check before its batch, and nothing after.
        tx.send(line(0)).expect("the pump listens");
        let batch = sent.recv().await.expect("the pump runs");
        assert_eq!(seqs(&batch), [0]);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(calls.active(), 1, "checked once, for the batch");
        assert_eq!(calls.idle(), 0);

        drop(tx);
        pump.await.expect("the pump ends when the feed closes");
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_goes_out_within_its_deadline() {
        let (tx, live) = broadcast::channel(2 * MAX_LOG_BATCH);
        let calls = Calls::default();
        let (pump, mut sent) = spawn_pump(Vec::new(), live, &calls);
        let start = tokio::time::Instant::now();

        // The deadline runs from a batch's first line, not on a grid that started earlier.
        tokio::time::sleep(LOG_BATCH_INTERVAL * 5 / 2).await;
        tx.send(line(0)).expect("the pump listens");
        let first_at = start.elapsed();
        let batch = sent.recv().await.expect("the pump runs");
        assert_eq!(seqs(&batch), [0]);
        assert_eq!(start.elapsed(), first_at + LOG_BATCH_INTERVAL);

        // A line that comes while a batch waits rides along and does not move its deadline,
        // so a steady feed cannot hold a batch back.
        tx.send(line(1)).expect("the pump listens");
        let first_at = start.elapsed();
        tokio::time::sleep(LOG_BATCH_INTERVAL * 3 / 5).await;
        tx.send(line(2)).expect("the pump listens");
        let batch = sent.recv().await.expect("the pump runs");
        assert_eq!(seqs(&batch), [1, 2]);
        assert_eq!(start.elapsed(), first_at + LOG_BATCH_INTERVAL);

        // A full batch goes out at once, and takes its deadline with it.
        let full_at = start.elapsed();
        let full = u64::try_from(MAX_LOG_BATCH).expect("1,000 fits");
        for seq in 3..3 + full {
            tx.send(line(seq)).expect("the pump listens");
        }
        let batch = sent.recv().await.expect("the pump runs");
        assert_eq!(seqs(&batch), (3..3 + full).collect::<Vec<_>>());
        assert_eq!(start.elapsed(), full_at, "at once");
        tokio::time::sleep(LOG_BATCH_INTERVAL * 10).await;
        assert!(sent.try_recv().is_err(), "nothing was left to send");
        assert_eq!(calls.idle(), 0, "no deadline was left armed for nothing");
        assert_eq!(calls.active(), 3, "checked once before each batch");

        drop(tx);
        pump.await.expect("the pump ends when the feed closes");
    }

    /// A replaced pump of a quiet node ends at once, without waiting for the node's next line:
    /// it lets go of its feed, and in the bridge of its channel too.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_pump_ends_at_once_with_nothing_to_send() {
        let (tx, live) = broadcast::channel(16);
        let calls = Calls::default();
        let (pump, mut sent) = spawn_pump((0..3).map(line).collect(), live, &calls);
        let replay = sent.recv().await.expect("the pump runs");
        assert_eq!(seqs(&replay), [0, 1, 2]);
        tokio::time::sleep(Duration::from_secs(1)).await;

        calls.replace();
        tokio::time::timeout(Duration::from_secs(1), pump)
            .await
            .expect("the replaced pump ends, its feed still open and silent")
            .expect("no panic");
        assert!(sent.recv().await.is_none());
        assert_eq!(tx.receiver_count(), 0, "the feed is let go of");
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

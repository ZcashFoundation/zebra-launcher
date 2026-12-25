//! Panics in the launcher log, except the ones a caller expects.
//!
//! [`install_hook`] logs every panic as an error, so a crash leaves a trace
//! for support. Some library calls panic instead of returning an error: the
//! Linux tray library does when libayatana-appindicator3 is missing. The
//! caller runs those through [`catch_expected`], which hands back the
//! panic's message for the caller to report, and the hook leaves them out.
//! A hook runs before the panic unwinds to `catch_unwind`, so catching alone
//! would still log "the launcher panicked", in every node's log.
//!
//! On Network crawling's threads, named `zeal-p2p*`, a message may hold a
//! peer's IP or agent, which never reach a log: the hook logs only where the
//! panic happened, and prints nothing ([MAP.md](../../../docs/MAP.md#memory-only)).

use std::{
    any::Any,
    cell::Cell,
    future::Future,
    panic::{AssertUnwindSafe, UnwindSafe},
    pin::pin,
    sync::{
        Once,
        atomic::{AtomicU64, Ordering},
    },
    task::Poll,
    time::Duration,
};

thread_local! {
    /// Set on this thread while [`catch_expected`] runs its closure.
    static EXPECTED: Cell<bool> = const { Cell::new(false) };
}

/// Routes panics to the log, so a crash leaves a trace for support; a panic
/// inside [`catch_expected`] is left to its caller. Only the first call
/// installs it, so tests that each install it log a panic once.
pub fn install_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if EXPECTED.get() {
                return;
            }
            let name = std::thread::current().name().map(str::to_owned);
            if name.is_some_and(|name| name.starts_with("zeal-p2p")) {
                let at = info
                    .location()
                    .map(|at| format!("{}:{}", at.file(), at.line()));
                tracing::error!(at, "the P2P thread panicked");
                return;
            }
            tracing::error!(%info, "the launcher panicked");
            previous(info);
        }));
    });
}

/// Runs `f`, which may panic for a reason the caller expects and reports,
/// and returns the panic's message if it does. The hook neither logs nor
/// prints that panic.
pub fn catch_expected<T>(f: impl FnOnce() -> T + UnwindSafe) -> Result<T, String> {
    let outer = EXPECTED.replace(true);
    let result = std::panic::catch_unwind(f);
    EXPECTED.set(outer);
    result.map_err(|payload| message(&*payload))
}

/// Runs `fut` to its end, or `None` once a poll of it panics. With `expected`, each poll runs
/// under [`catch_expected`], for a panic whose message could quote a peer: the hook does not log
/// it. Otherwise the hook logs the panic.
pub(crate) async fn catch_future<T>(fut: impl Future<Output = T>, expected: bool) -> Option<T> {
    let mut fut = pin!(fut);
    std::future::poll_fn(move |cx| {
        let poll = AssertUnwindSafe(|| fut.as_mut().poll(cx));
        let polled = if expected {
            catch_expected(poll).ok()
        } else {
            std::panic::catch_unwind(poll).ok()
        };
        match polled {
            Some(Poll::Ready(value)) => Poll::Ready(Some(value)),
            Some(Poll::Pending) => Poll::Pending,
            None => Poll::Ready(None),
        }
    })
    .await
}

/// The tail of a task's loop after its actor panicked: counts the restart in `restarts`, logs
/// `message` as an error and waits `every`, so a panic at each poll does not spin. Returns false
/// when `closed` completes first: no one listens any more, and the task ends.
pub(crate) async fn after_panic(
    message: &str,
    restarts: &AtomicU64,
    every: Duration,
    closed: impl Future<Output = ()>,
) -> bool {
    restarts.fetch_add(1, Ordering::Relaxed);
    tracing::error!("{message}");
    tokio::select! {
        () = tokio::time::sleep(every) => true,
        () = closed => false,
    }
}

/// A panic payload's message: the `&str` or `String` that `panic!` gives.
fn message(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "a panic with no message".to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use tracing::{
        Event, Level, Subscriber,
        field::{Field, Visit},
    };
    use tracing_subscriber::{Layer, layer::Context, layer::SubscriberExt};

    use super::*;

    /// Sends every event's level and message.
    struct Events(mpsc::Sender<(Level, String)>);

    #[derive(Default)]
    struct Message(String);

    impl Visit for Message {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl<S: Subscriber> Layer<S> for Events {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut message = Message::default();
            event.record(&mut message);
            let _ = self.0.send((*event.metadata().level(), message.0));
        }
    }

    /// The tray library panics when it cannot load, and the caller logs a
    /// warning: the hook must not log that the launcher panicked, which
    /// reaches every node's log as an error.
    #[test]
    fn an_expected_panic_is_left_to_its_caller() {
        // Global, but it only logs through this thread's subscriber, and the
        // other tests' panics still reach the previous hook.
        install_hook();
        let (tx, rx) = mpsc::channel();
        let subscriber = tracing_subscriber::registry().with(Events(tx));
        tracing::subscriber::with_default(subscriber, || {
            let caught = catch_expected(|| -> () {
                panic!("Failed to load ayatana-appindicator3 or appindicator3 dynamic library")
            });
            assert_eq!(
                caught,
                Err(
                    "Failed to load ayatana-appindicator3 or appindicator3 dynamic library"
                        .to_string()
                )
            );
            let formatted = catch_expected(|| -> () { panic!("code {}", 7) });
            assert_eq!(formatted, Err("code 7".to_string()));
            assert_eq!(catch_expected(|| 5), Ok(5));
            // Any other panic is still logged.
            assert!(std::panic::catch_unwind(|| -> () { panic!("a bug") }).is_err());
        });
        let events: Vec<(Level, String)> = rx.try_iter().collect();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].0, Level::ERROR);
        assert_eq!(events[0].1, "the launcher panicked");
    }

    /// Sends every field of every event, as text.
    struct Fields(mpsc::Sender<String>);

    struct All(String);

    impl Visit for All {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0 += &format!(" {}={value:?}", field.name());
        }
    }

    impl<S: Subscriber> Layer<S> for Fields {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut all = All(String::new());
            event.record(&mut all);
            let _ = self.0.send(all.0);
        }
    }

    /// A panic's message on a Network crawling thread may hold a peer's IP or agent: the hook
    /// logs only where it happened.
    #[test]
    fn a_panic_on_a_p2p_thread_logs_only_its_location() {
        install_hook();
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new().name("zeal-p2p-dns".into());
        let joined = thread.spawn(|| {
            let subscriber = tracing_subscriber::registry().with(Fields(tx));
            tracing::subscriber::with_default(subscriber, || -> () {
                panic!("/Zebra:7.3.0/ at 192.0.2.1:8233")
            })
        });
        assert!(joined.expect("a thread").join().is_err());
        let events: Vec<String> = rx.try_iter().collect();
        assert_eq!(events.len(), 1, "{events:?}");
        let event = &events[0];
        assert!(event.contains("message=the P2P thread panicked"), "{event}");
        assert!(event.contains("panics.rs:"), "{event}");
        assert!(
            !event.contains("192.0.2.1") && !event.contains("Zebra"),
            "{event}"
        );
    }
}

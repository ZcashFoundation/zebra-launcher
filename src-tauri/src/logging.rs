//! The launcher's own log: `launcher.<date>.log` in the log directory, rotated
//! daily, plus stderr in debug builds, and a copy of its INFO and louder
//! events about a node for that node's Logs tab, through its log ring.
//!
//! The filter for the file comes from `RUST_LOG` and defaults to `info`.
//! Writes are synchronous, so nothing is lost when the process exits right
//! after logging.
//!
//! The copy for the UI is a third layer that turns each event into a
//! [`Note`] and queues it without waiting ([`NOTE_QUEUE`] deep); [`init`]
//! returns the queue and [`forward_notes`] drains it into the registry once
//! that exists, so the events logged during startup are kept. An event about
//! one node (a `node` field, on the event or on a span it is in) goes to
//! that node's log; any other is about Zeal and stays in the launcher log,
//! out of every node's ring and file. Targets that
//! log per batch forwarded to the UI ([`EXCLUDED_TARGETS`]) are left out, or
//! each line would log another one.

use std::{path::Path, time::SystemTime};

use launcher_core::{diagnostics::NewestWrite, registry::RegistryHandle, supervisor::Note};
use launcher_types::{LogLevel, NodeId};
use tokio::sync::mpsc;
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span,
};
use tracing_appender::rolling::{
    Builder as RollingBuilder, RollingFileAppender, RollingWriter, Rotation,
};
use tracing_subscriber::{
    EnvFilter, Layer, filter,
    fmt::{self, MakeWriter},
    layer::{Context, SubscriberExt},
    registry::LookupSpan,
    util::SubscriberInitExt,
};

/// How many daily files to keep.
const KEEP_FILES: usize = 14;

/// How many launcher events wait for the supervisor, or for a busy forwarder,
/// before the newest are dropped.
pub const NOTE_QUEUE: usize = 256;

/// Targets whose events never go to the log ring, with their submodules: they
/// log per line or batch forwarded to the UI, so a note from them would log
/// again, without end.
pub const EXCLUDED_TARGETS: &[&str] = &["zeal::bridge"];

/// When the launcher log last wrote a line, which dates the daily file it is
/// writing: see [`launcher_log_written`].
static NEWEST_WRITE: NewestWrite = NewestWrite::new();

/// When the launcher log last wrote a line, for the diagnostics bundle to
/// read the daily file being written, not one an earlier run left dated
/// later while the clock was ahead. `None` before [`init`].
pub fn launcher_log_written() -> Option<SystemTime> {
    NEWEST_WRITE.get()
}

/// The launcher log's daily appender, recording the time of each write in
/// [`NEWEST_WRITE`].
struct RecordWrites(RollingFileAppender);

impl RecordWrites {
    fn new(file: RollingFileAppender) -> Self {
        // The appender opened the file for the date it read while being built.
        NEWEST_WRITE.record(SystemTime::now());
        Self(file)
    }
}

impl<'a> MakeWriter<'a> for RecordWrites {
    type Writer = RollingWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        let writer = self.0.make_writer();
        // Read after the appender picked its file, so a line written at
        // midnight records the date it may have rolled to, not the one before.
        NEWEST_WRITE.record(SystemTime::now());
        writer
    }
}

/// `RUST_LOG`, or `info` when it is unset or invalid.
fn filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
}

/// The launcher log could not be set up.
#[derive(Debug, thiserror::Error)]
pub enum LoggingError {
    /// The log file could not be opened.
    #[error("could not open the launcher log: {0}")]
    File(#[from] tracing_appender::rolling::InitError),
    /// A global subscriber was already installed.
    #[error("could not install the log subscriber: {0}")]
    Init(#[from] tracing_subscriber::util::TryInitError),
}

/// A launcher event for a node's log ring: the node it is about, if any
/// (an event about none reaches no ring).
pub type RoutedNote = (Option<NodeId>, Note);

/// Installs the global subscriber writing to `log_file`, whose stem and
/// extension become the prefix and suffix of the dated files, and returns
/// the queue of launcher events for the log rings (see [`forward_notes`]).
///
/// Also routes panics to the log, so a crash leaves a trace for support.
pub fn init(log_file: &Path) -> Result<mpsc::Receiver<RoutedNote>, LoggingError> {
    let dir = log_file.parent().unwrap_or_else(|| Path::new("."));
    let prefix = log_file
        .file_stem()
        .map_or_else(|| "launcher".into(), |s| s.to_string_lossy().into_owned());
    let suffix = log_file
        .extension()
        .map_or_else(|| "log".into(), |s| s.to_string_lossy().into_owned());
    let file = RollingBuilder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix(suffix)
        .max_log_files(KEEP_FILES)
        .build(dir)?;

    let file_layer = fmt::layer()
        .with_ansi(false)
        .with_writer(RecordWrites::new(file))
        .with_filter(filter());
    let stderr_layer = cfg!(debug_assertions).then(|| {
        fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(filter())
    });
    let (notes_tx, notes_rx) = mpsc::channel(NOTE_QUEUE);
    let notes_layer = NoteLayer { tx: notes_tx }.with_filter(filter::filter_fn(forwarded));
    tracing_subscriber::registry()
        .with(file_layer)
        .with(stderr_layer)
        .with(notes_layer)
        .try_init()?;

    launcher_core::panics::install_hook();
    Ok(notes_rx)
}

/// Moves the queued launcher events into the nodes' log rings, for the rest
/// of the process: an event about one node into that node's. Each one is
/// handed over with [`RegistryHandle::note`], which leaves an event about no
/// node out (the launcher log has it) and never waits: when a supervisor is
/// behind or gone the event is dropped, as a log line is not worth stalling
/// for.
pub fn forward_notes(mut notes: mpsc::Receiver<RoutedNote>, registry: RegistryHandle) {
    tauri::async_runtime::spawn(async move {
        while let Some((node, note)) = notes.recv().await {
            registry.note(node.as_ref(), note);
        }
    });
}

/// Whether an event with `meta` goes to the log ring: INFO and louder, from
/// a target outside [`EXCLUDED_TARGETS`].
pub fn forwarded(meta: &Metadata<'_>) -> bool {
    *meta.level() <= Level::INFO
        && !EXCLUDED_TARGETS.iter().any(|excluded| {
            meta.target()
                .strip_prefix(excluded)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        })
}

/// The wire level for a `tracing` level.
fn log_level(level: Level) -> LogLevel {
    if level == Level::ERROR {
        LogLevel::Error
    } else if level == Level::WARN {
        LogLevel::Warn
    } else if level == Level::INFO {
        LogLevel::Info
    } else if level == Level::DEBUG {
        LogLevel::Debug
    } else {
        LogLevel::Trace
    }
}

/// Turns each event into a [`Note`] on the queue, without waiting, with the
/// node it is about.
struct NoteLayer {
    tx: mpsc::Sender<RoutedNote>,
}

/// The node a span is about: its `node` field, kept in the span's extensions.
struct NodeTag(NodeId);

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for NoteLayer {
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        if let (Some(node), Some(span)) = (fields.node, ctx.span(id)) {
            span.extensions_mut().insert(NodeTag(node));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut fields = Fields::default();
        event.record(&mut fields);
        let node = fields.node.take().or_else(|| {
            ctx.event_scope(event)?
                .find_map(|span| span.extensions().get::<NodeTag>().map(|tag| tag.0.clone()))
        });
        // A full queue drops the newest event: a logging call never blocks.
        let _ = self.tx.try_send((
            node,
            Note {
                at: SystemTime::now(),
                level: log_level(*meta.level()),
                target: meta.target().to_string(),
                message: fields.finish(),
            },
        ));
    }
}

/// Collects an event's fields the way the `Full` format prints them: the
/// message, then `name=value` pairs in declaration order.
#[derive(Default)]
struct Fields {
    message: Option<String>,
    rest: Vec<String>,
    /// A `node` field naming a node: where the event goes, not part of the
    /// message.
    node: Option<NodeId>,
}

impl Fields {
    fn finish(self) -> String {
        let mut out = self.message.unwrap_or_default();
        for field in self.rest {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&field);
        }
        out
    }
}

impl Fields {
    /// Takes a `node` field that names a node; anything else stays a field.
    fn take_node(&mut self, field: &Field, text: &str) -> bool {
        if field.name() != "node" {
            return false;
        }
        match NodeId::new(text) {
            Some(node) => {
                self.node = Some(node);
                true
            }
            None => false,
        }
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else if !self.take_node(field, &format!("{value:?}")) {
            self.rest.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else if !self.take_node(field, value) {
            self.rest.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.rest.push(format!("{}={value}", field.name()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The notes `f`'s events produce, with the node each is about.
    fn capture_routed(queue: usize, f: impl FnOnce()) -> Vec<RoutedNote> {
        let (tx, mut rx) = mpsc::channel(queue);
        let subscriber = tracing_subscriber::registry()
            .with(NoteLayer { tx }.with_filter(filter::filter_fn(forwarded)));
        tracing::subscriber::with_default(subscriber, f);
        let mut notes = Vec::new();
        while let Ok(note) = rx.try_recv() {
            notes.push(note);
        }
        notes
    }

    /// The notes `f`'s events produce.
    fn capture(queue: usize, f: impl FnOnce()) -> Vec<Note> {
        capture_routed(queue, f)
            .into_iter()
            .map(|(_, note)| note)
            .collect()
    }

    #[test]
    fn an_event_about_a_node_names_it_and_the_others_name_none() {
        let notes = capture_routed(NOTE_QUEUE, || {
            tracing::info!(target: "zeal::x", node = "zebrad-testnet", "about one node");
            let span = tracing::info_span!("node", node = "zebrad-mainnet");
            span.in_scope(|| {
                tracing::info!(target: "launcher_core::apply", "inside a node's span");
                // The event's own field wins over its span's.
                tracing::info!(target: "zeal::x", node = "zebrad-testnet", "named twice");
            });
            tracing::info!(target: "zeal::x", "about Zeal");
            // A `node` field that is no node's id stays a field.
            tracing::info!(target: "zeal::x", node = "Not an id", "odd");
        });
        let routed: Vec<(Option<&str>, &str)> = notes
            .iter()
            .map(|(node, note)| (node.as_ref().map(NodeId::as_str), note.message.as_str()))
            .collect();
        assert_eq!(
            routed,
            [
                (Some("zebrad-testnet"), "about one node"),
                (Some("zebrad-mainnet"), "inside a node's span"),
                (Some("zebrad-testnet"), "named twice"),
                (None, "about Zeal"),
                (None, "odd node=\"Not an id\""),
            ]
        );
    }

    #[test]
    fn info_and_louder_events_become_notes_with_their_fields() {
        let before = SystemTime::now();
        let notes = capture(NOTE_QUEUE, || {
            tracing::info!(
                target: "zeal::updater",
                version = "0.2.0",
                "update available"
            );
            tracing::debug!(target: "zeal::updater", "too quiet to forward");
            let err = std::io::Error::other("offline");
            tracing::warn!(target: "zeal::updater", %err, attempt = 3, "update check failed");
            tracing::error!(target: "launcher_core::apply", "zebrad refused the new configuration");
            tracing::info!(target: "zeal::exit", "quitting");
        });
        assert_eq!(notes.len(), 4, "{notes:?}");
        assert_eq!(notes[0].level, LogLevel::Info);
        assert_eq!(notes[0].target, "zeal::updater");
        assert_eq!(notes[0].message, "update available version=\"0.2.0\"");
        assert!(before <= notes[0].at && notes[0].at <= SystemTime::now());
        assert_eq!(notes[1].level, LogLevel::Warn);
        assert_eq!(
            notes[1].message,
            "update check failed err=offline attempt=3"
        );
        assert_eq!(notes[2].level, LogLevel::Error);
        assert_eq!(notes[2].target, "launcher_core::apply");
        assert_eq!(notes[2].message, "zebrad refused the new configuration");
        assert_eq!(notes[3].message, "quitting");
    }

    #[test]
    fn only_the_bridge_is_left_out() {
        let notes = capture(NOTE_QUEUE, || {
            tracing::warn!(target: "zeal::bridge", "could not emit an event");
            tracing::warn!(target: "zeal::bridge::logs", "log channel closed");
            tracing::warn!(target: "zeal::bridges", "a different module");
            // The panic hook's event.
            tracing::error!(target: "launcher_core::panics", "the launcher panicked");
        });
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(notes[0].target, "zeal::bridges");
        assert_eq!(notes[1].level, LogLevel::Error);
        assert_eq!(notes[1].target, "launcher_core::panics");
        assert_eq!(notes[1].message, "the launcher panicked");
    }

    #[test]
    fn a_full_queue_drops_the_newest_without_blocking() {
        let notes = capture(1, || {
            tracing::info!(target: "zeal::x", "first");
            tracing::info!(target: "zeal::x", "second");
        });
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].message, "first");
    }

    #[test]
    fn levels_map_one_to_one() {
        assert_eq!(log_level(Level::ERROR), LogLevel::Error);
        assert_eq!(log_level(Level::WARN), LogLevel::Warn);
        assert_eq!(log_level(Level::INFO), LogLevel::Info);
        assert_eq!(log_level(Level::DEBUG), LogLevel::Debug);
        assert_eq!(log_level(Level::TRACE), LogLevel::Trace);
    }
}

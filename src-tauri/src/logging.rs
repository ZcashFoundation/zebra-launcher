//! The launcher's own log: `launcher.<date>.log` in the log directory, rotated
//! daily, plus stderr in debug builds, and a copy of its INFO and louder
//! events about a node for that node's Logs tab, through its log ring.
//!
//! The filter for the file comes from `RUST_LOG` and defaults to `info`.
//! Writes are synchronous, so nothing is lost when the process exits right
//! after logging.
//!
//! The copy for the UI is [`launcher_core::logging`]'s layer; [`init`] returns its queue.

use std::{path::Path, time::SystemTime};

use launcher_core::diagnostics::NewestWrite;
use launcher_core::logging::{NOTE_QUEUE, NoteLayer, RoutedNote, forwarded};
use tokio::sync::mpsc;
use tracing_appender::rolling::{
    Builder as RollingBuilder, RollingFileAppender, RollingWriter, Rotation,
};
use tracing_subscriber::{
    EnvFilter, Layer, filter,
    fmt::{self, MakeWriter},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

/// How many daily files to keep.
const KEEP_FILES: usize = 14;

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

/// Installs the global subscriber writing to `log_file`, whose stem and
/// extension become the prefix and suffix of the dated files, and returns
/// the queue of launcher events for the log rings (see
/// [`forward_notes`](launcher_core::logging::forward_notes)).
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

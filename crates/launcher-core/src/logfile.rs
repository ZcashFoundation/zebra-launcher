//! A size-rotated copy of zebrad's output on disk, for support after a crash.
//!
//! Writes happen on a dedicated thread, through a [`BUFFER`]-byte buffer.
//! When the queue to the thread empties, the buffer goes to disk if
//! [`FLUSH_EVERY`] has passed since the last such flush, and otherwise once
//! it has. A buffer that fills goes to disk by itself, so the file gets at
//! most one write a second, plus one for each [`BUFFER`] bytes of output
//! beyond that. A rotation writes the buffer out first. The supervisor never
//! blocks on disk: the queue holds at most [`QUEUE_BYTES`] of lines, each
//! charged [`PER_LINE`] bytes on top of its own, and a line that would take
//! it past that is dropped and counted; the next line that fits carries a
//! `[launcher] N lines dropped` marker. A write that fails is reported to the
//! log once per streak of failures ([`FailureStreak`]), not once per line.
//! [`LogFileWriter::close`] waits until the queued lines are on disk.

use std::{
    borrow::Cow,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use launcher_types::LogStream;
use tokio::sync::oneshot;

use crate::log_span::LogSpan;

/// Where and how large the log file may grow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RotatingLogConfig {
    /// The current file; rotated files get a `.1`, `.2`, ... suffix.
    pub path: PathBuf,
    /// Rotate when the current file would exceed this size.
    pub max_bytes: u64,
    /// How many rotated files to keep.
    pub keep: usize,
}

impl RotatingLogConfig {
    /// 10 MB per file, three rotated files kept.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            max_bytes: 10 * 1024 * 1024,
            keep: 3,
        }
    }
}

/// The writer thread's buffer in front of the file.
const BUFFER: usize = 64 * 1024;

/// The longest a line waits in the buffer before it goes to disk.
const FLUSH_EVERY: Duration = Duration::from_secs(1);

/// The most bytes of lines queued for the writer thread, counted with
/// [`queue_cost`].
const QUEUE_BYTES: usize = 1024 * 1024;

/// What a queued line takes in memory beyond its bytes, so that
/// [`QUEUE_BYTES`] bounds the queue's memory however short the lines: its
/// slot in the channel (the `Vec` and the slot's state, 32 bytes on a 64-bit
/// target) and its heap block's header and rounding (under glibc at most 24
/// bytes, and a 32-byte block in all for a line of up to 24 bytes). An empty
/// zebrad line is one byte, its newline.
const PER_LINE: usize = 64;

/// What a line of `len` bytes costs the queue.
fn queue_cost(len: usize) -> usize {
    len.saturating_add(PER_LINE)
}

/// How long [`LogFileWriter::close`] waits for the writer thread.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Sends lines to the writer thread.
#[derive(Debug)]
pub struct LogFileWriter {
    tx: Sender<Vec<u8>>,
    /// The [`queue_cost`] of the lines sent that the writer thread has not
    /// taken yet, at most `limit`.
    queued: Arc<AtomicUsize>,
    limit: usize,
    dropped: AtomicU64,
    abort: Arc<AtomicBool>,
    /// Closed by the writer thread when it ends, after its last write and
    /// with the file closed.
    ended: oneshot::Receiver<()>,
}

impl LogFileWriter {
    /// Opens (or creates) the log file and starts the writer thread, which
    /// logs to the current subscriber in `span`, resolved here.
    pub fn spawn(config: RotatingLogConfig, span: LogSpan) -> io::Result<Self> {
        Self::spawn_with(config, span, QUEUE_BYTES, append, || {})
    }

    /// [`Self::spawn`] with a queue of at most `limit` bytes and the files
    /// `open` opens, running `before` on the writer thread before it takes
    /// the first line (tests hold the writer there).
    fn spawn_with<W: Write + Send + 'static>(
        config: RotatingLogConfig,
        span: LogSpan,
        limit: usize,
        open: impl Fn(&Path) -> io::Result<W> + Send + 'static,
        before: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        let mut file = RotatingFile::open_with(config, open)?;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let queued = Arc::new(AtomicUsize::new(0));
        let taken = Arc::clone(&queued);
        let abort = Arc::new(AtomicBool::new(false));
        let aborted = Arc::clone(&abort);
        let (end, ended) = oneshot::channel();
        let dispatch = tracing::dispatcher::get_default(tracing::Dispatch::clone);
        let mut span = span.here();
        thread::Builder::new()
            .name("zebrad-log-writer".into())
            .spawn(move || {
                let _dispatch = tracing::dispatcher::set_default(&dispatch);
                before();
                let mut failures = FailureStreak::new(ZEBRAD_LOG);
                // Never at first, so that a first line goes to disk at once.
                let mut flushed_at: Option<Instant> = None;
                let mut buffered = false;
                loop {
                    if aborted.load(Ordering::Acquire) {
                        break;
                    }
                    let next = if buffered {
                        // Lines join the buffer until FLUSH_EVERY after the
                        // last flush made here (not one of a full buffer);
                        // from then on it is flushed as soon as the queue is
                        // empty.
                        let wait = flushed_at.map_or(Duration::ZERO, |at| {
                            FLUSH_EVERY.saturating_sub(at.elapsed())
                        });
                        rx.recv_timeout(wait)
                    } else {
                        rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                    };
                    if aborted.load(Ordering::Acquire) {
                        break;
                    }
                    // The span as it is now: a renamed node's lines name its new id.
                    match next {
                        Ok(line) => {
                            let written = file.write_line(&line);
                            taken.fetch_sub(queue_cost(line.len()), Ordering::Relaxed);
                            buffered = true;
                            let _span = span.get().enter();
                            failures.observe(written);
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            let flushed = file.flush();
                            flushed_at = Some(Instant::now());
                            buffered = false;
                            let _span = span.get().enter();
                            failures.flushed(flushed);
                        }
                        // Every sender is gone and the queue is empty.
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                // The file is closed before `close` returns: Windows keeps a
                // folder with an open file in it. A panic drops `end` too.
                if !aborted.load(Ordering::Acquire) {
                    let flushed = file.flush();
                    let _span = span.get().enter();
                    failures.flushed(flushed);
                    drop(file);
                } else {
                    let _ = file.out.into_parts();
                }
                drop(end);
            })?;
        Ok(Self {
            tx,
            queued,
            limit,
            dropped: AtomicU64::new(0),
            abort,
            ended,
        })
    }

    /// Stops taking lines and waits until the writer thread has put every
    /// queued line on disk, closed the file and ended, at most
    /// [`CLOSE_WAIT`]: a disk that stalls keeps those lines, not the caller.
    pub async fn close(self) {
        let Self {
            tx, abort, ended, ..
        } = self;
        drop(tx);
        // The thread ending closes `ended`: there is no value to read.
        if tokio::time::timeout(CLOSE_WAIT, ended).await.is_err() {
            abort.store(true, Ordering::Release);
        }
    }

    /// Queues one line. stderr lines are marked, launcher notes bracketed.
    ///
    /// After a gap, the line carries a `[launcher] N lines dropped` marker in
    /// front of it, so the file shows where lines are missing.
    pub fn write_line(&self, stream: LogStream, line: &str) {
        let prefix = match stream {
            LogStream::Stdout => "",
            LogStream::Stderr => "[stderr] ",
            LogStream::Launcher => "[launcher] ",
        };
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        let marker = if dropped > 0 {
            format!("[launcher] {dropped} lines dropped\n")
        } else {
            String::new()
        };
        let mut bytes = Vec::with_capacity(marker.len() + prefix.len() + line.len() + 1);
        bytes.extend_from_slice(marker.as_bytes());
        bytes.extend_from_slice(prefix.as_bytes());
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        // Room in the queue, taken here and given back by the writer thread
        // when it takes the line.
        let cost = queue_cost(bytes.len());
        let room = self
            .queued
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |queued| {
                queued
                    .checked_add(cost)
                    .filter(|total| *total <= self.limit)
            });
        let sent = room.is_ok()
            && match self.tx.send(bytes) {
                Ok(()) => true,
                Err(_) => {
                    // The writer thread is gone (it panicked): it takes nothing back.
                    self.queued.fetch_sub(cost, Ordering::Relaxed);
                    false
                }
            };
        if !sent {
            // This line joins the gap; the marker waits for the next one.
            self.dropped
                .fetch_add(dropped.saturating_add(1), Ordering::Relaxed);
        }
    }

    /// How many lines were dropped since the last marker was queued.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Reports a writer's failures to the log once per streak, on the first
/// failure after a success. A disk that stays full would otherwise get one
/// warning per line, and the launcher's log events are copied into the zebrad
/// log file, so each warning would be one more line to fail, without end. The
/// history recorder reports its writes through one of these per series.
#[derive(Debug)]
pub(crate) struct FailureStreak {
    /// What is written, as the warnings name it: `the zebrad log file`.
    what: Cow<'static, str>,
    /// A write failed and was reported; quiet until one succeeds.
    writes: bool,
    /// A rotation failed and was reported; quiet until one succeeds.
    rotations: bool,
}

/// What the zebrad log file's warnings call it.
const ZEBRAD_LOG: &str = "the zebrad log file";

impl FailureStreak {
    /// A streak of none yet, for writes to `what`, as the warnings name it.
    pub(crate) fn new(what: impl Into<Cow<'static, str>>) -> Self {
        Self {
            what: what.into(),
            writes: false,
            rotations: false,
        }
    }

    /// Notes how writing a line went.
    fn observe(&mut self, written: io::Result<Written>) {
        match written {
            // Only in the buffer: its flush tells whether it reached the disk.
            Ok(Written::Plain) => {}
            Ok(Written::Rotated) => {
                self.writes = false;
                self.rotations = false;
            }
            Ok(Written::Truncated(err)) => {
                self.writes = false;
                if !self.rotations {
                    self.rotations = true;
                    tracing::warn!(
                        ?err,
                        "could not rotate the zebrad log file and truncated it instead; later failed rotations are not reported until one succeeds"
                    );
                }
            }
            Err(err) => self.write_failed(err),
        }
    }

    /// Notes how a write, or a flush of a buffer, went: a success ends the streak.
    pub(crate) fn flushed(&mut self, flushed: io::Result<()>) {
        match flushed {
            Ok(()) => self.writes = false,
            Err(err) => self.write_failed(err),
        }
    }

    /// Notes a failed write: the first of a streak is reported.
    pub(crate) fn write_failed(&mut self, err: io::Error) {
        if !self.writes {
            self.writes = true;
            tracing::warn!(
                ?err,
                "could not write to {}; later failures are not reported until a write succeeds",
                self.what
            );
        }
    }
}

/// How a line got to disk.
#[derive(Debug)]
enum Written {
    /// Appended to the current file, in its buffer.
    Plain,
    /// Appended after the file was rotated, which flushed the buffer first.
    Rotated,
    /// Appended to the current file, emptied in place because rotating it
    /// failed with this error; rotation is tried again at the next limit.
    Truncated(io::Error),
}

/// Opens `path` on disk to append to, creating it.
fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Opens the current file to append to: [`append`] in Zeal; the tests wrap
/// the file in a sink that counts its writes.
type Open<W> = Box<dyn Fn(&Path) -> io::Result<W> + Send>;

struct RotatingFile<W: Write = File> {
    config: RotatingLogConfig,
    open: Open<W>,
    /// The current file, behind the buffer.
    out: BufWriter<W>,
    /// The current file's size, with the bytes still in the buffer.
    size: u64,
}

impl<W: Write> RotatingFile<W> {
    fn open_with(
        config: RotatingLogConfig,
        open: impl Fn(&Path) -> io::Result<W> + Send + 'static,
    ) -> io::Result<Self> {
        if let Some(parent) = config.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let out = BufWriter::with_capacity(BUFFER, open(&config.path)?);
        let size = fs::metadata(&config.path)?.len();
        Ok(Self {
            config,
            open: Box::new(open),
            out,
            size,
        })
    }

    fn open_sink(&self) -> io::Result<W> {
        (self.open)(&self.config.path)
    }

    /// Opens the current file again, behind a new buffer. Only after a
    /// flush: the old buffer is dropped.
    fn reopen(&mut self) -> io::Result<()> {
        let next = BufWriter::with_capacity(BUFFER, self.open_sink()?);
        let _ = std::mem::replace(&mut self.out, next).into_parts();
        Ok(())
    }

    /// Appends `line`, rotating first when it would not fit. Nothing is
    /// logged here: the caller reports failures, so that a failing disk does
    /// not get one warning per line.
    fn write_line(&mut self, line: &[u8]) -> io::Result<Written> {
        let len = line.len() as u64;
        let mut written = Written::Plain;
        if self.size > 0 && self.size + len > self.config.max_bytes {
            written = match self.rotate() {
                Ok(()) => Written::Rotated,
                // Keep the on-disk log alive rather than freezing it: lose the
                // current file's content and try rotating again next time.
                Err(rotate_err) => match self.truncate() {
                    Ok(()) => Written::Truncated(rotate_err),
                    Err(truncate_err) => {
                        return Err(io::Error::new(
                            rotate_err.kind(),
                            format!(
                                "could not rotate the file ({rotate_err}) nor truncate it ({truncate_err})"
                            ),
                        ));
                    }
                },
            };
        }
        if let Err(write_err) = self.out.write_all(line) {
            if self.size > 0
                && write_err.kind() == io::ErrorKind::StorageFull
                && self.truncate().is_ok()
            {
                self.out.write_all(line)?;
                self.size = len;
                return Ok(Written::Truncated(write_err));
            }
            return Err(write_err);
        }
        self.size += len;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.rotate_with(|from, to| fs::rename(from, to))
    }

    /// [`Self::rotate`], moving files with `rename` (tests make one fail).
    ///
    /// Every step is a rename, and nothing is deleted before all of them have
    /// succeeded: the current file moves to `zebrad.log.rotating`, the oldest
    /// rotated file to `zebrad.log.<keep>.rotating`, every other rotated file
    /// up one number, and the current file on to `.1`. A step fails when, on
    /// Windows, another program holds that file open without delete sharing
    /// (a virus scanner, or `Get-Content -Wait` on `zebrad.log.1`). The steps
    /// already taken are then undone, newest first, so a failed rotation
    /// loses no history and the caller empties the current file in place.
    fn rotate_with(&mut self, rename: impl Fn(&Path, &Path) -> io::Result<()>) -> io::Result<()> {
        // The buffered lines belong to the file being rotated.
        self.out.flush()?;
        let keep = self.config.keep;
        if keep == 0 {
            // Removing and reopening the open file fails on Windows without
            // POSIX delete semantics, so empty it in place instead.
            return self.truncate();
        }
        let path = &self.config.path;
        let suffixed = |suffix: &str| -> PathBuf {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        let rotated = |n: usize| suffixed(&format!(".{n}"));
        let current = suffixed(".rotating");
        let oldest = suffixed(&format!(".{keep}.rotating"));

        let mut steps = vec![(path.clone(), current.clone())];
        // The oldest is deleted at the end, so only a file is: anything else
        // in its place stays, and the rotation fails on it.
        if rotated(keep).is_file() {
            steps.push((rotated(keep), oldest.clone()));
        }
        for n in (1..keep).rev() {
            if rotated(n).exists() {
                steps.push((rotated(n), rotated(n + 1)));
            }
        }
        steps.push((current, rotated(1)));
        for (taken, (from, to)) in steps.iter().enumerate() {
            if let Err(err) = rename(from, to) {
                // Each undo frees the name the undo after it moves a file
                // back to. Stop at the first undo that fails: the next one
                // would replace the file still waiting there.
                for (from, to) in steps[..taken].iter().rev() {
                    if rename(to, from).is_err() {
                        break;
                    }
                }
                return Err(err);
            }
        }
        // Only now is the oldest file no longer needed. One left behind by a
        // Zeal killed halfway through a rotation goes too.
        let _ = fs::remove_file(&oldest);
        self.reopen()?;
        self.size = 0;
        Ok(())
    }

    /// Empties the current file and reopens it, discarding any unflushed bytes
    /// left in the buffer when a rotation flush failed (for instance on a full
    /// disk).
    ///
    /// Not `set_len(0)` on the open handle: that handle is append-only, and on
    /// Windows an append-only handle may not change the file's length (access
    /// denied). A second, write handle truncates the file; the append handle
    /// is then reopened so the next line starts at the new end.
    fn truncate(&mut self) -> io::Result<()> {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.config.path)?;
        self.reopen()?;
        self.size = 0;
        Ok(())
    }
}

/// Lists the current and rotated files that exist, newest first.
pub fn existing_files(config: &RotatingLogConfig) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if config.path.exists() {
        files.push(config.path.clone());
    }
    for n in 1..=config.keep {
        let mut name = config.path.as_os_str().to_owned();
        name.push(format!(".{n}"));
        let path = Path::new(&name).to_path_buf();
        if path.exists() {
            files.push(path);
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fmt};

    use super::*;

    impl RotatingFile {
        fn open(config: RotatingLogConfig) -> io::Result<Self> {
            Self::open_with(config, append)
        }
    }

    /// A file that counts the writes made to it in `writes`.
    struct CountedFile {
        file: File,
        writes: Arc<AtomicUsize>,
    }

    impl Write for CountedFile {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            self.file.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    /// Opens files that count the writes made to them in `writes`, through
    /// every reopen.
    fn counted(
        writes: &Arc<AtomicUsize>,
    ) -> impl Fn(&Path) -> io::Result<CountedFile> + Send + 'static {
        let writes = Arc::clone(writes);
        move |path: &Path| {
            Ok(CountedFile {
                file: append(path)?,
                writes: Arc::clone(&writes),
            })
        }
    }

    /// Waits, at most 5 s, until the file at `path` holds `expected`.
    fn read_until(path: &Path, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let content = fs::read_to_string(path).unwrap_or_default();
            if content == expected {
                return;
            }
            assert!(Instant::now() < deadline, "log file content: {content:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn rotates_when_the_size_limit_is_reached() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig {
            path: dir.path().join("zebrad.log"),
            max_bytes: 100,
            keep: 2,
        };
        let mut file = RotatingFile::open(config.clone()).expect("open");
        // Ten 30-byte lines: 300 bytes, so at least two rotations.
        for i in 0..10 {
            file.write_line(format!("line {i:02} {}\n", "x".repeat(21)).as_bytes())
                .expect("write");
        }
        file.flush().expect("flush");
        let files = existing_files(&config);
        assert_eq!(files.len(), 3, "{files:?}");
        for path in &files {
            let len = fs::metadata(path).expect("metadata").len();
            assert!(len <= 100, "{path:?} is {len} bytes");
        }
        // The newest lines are in the current file.
        let current = fs::read_to_string(&config.path).expect("read");
        assert!(current.contains("line 09"), "{current}");
    }

    #[test]
    fn a_failed_rotation_truncates_and_rotation_is_retried_later() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig {
            path: dir.path().join("zebrad.log"),
            max_bytes: 100,
            keep: 1,
        };
        // Renaming the current file over a non-empty directory fails everywhere.
        let blocker = dir.path().join("zebrad.log.1");
        fs::create_dir(&blocker).expect("mkdir");
        fs::write(blocker.join("inner"), b"x").expect("write inner");

        let mut file = RotatingFile::open(config.clone()).expect("open");
        let line = |i: usize| format!("line {i:02} {}\n", "x".repeat(21));
        let mut truncated = 0;
        for i in 0..10 {
            if let Written::Truncated(_) = file.write_line(line(i).as_bytes()).expect("write") {
                truncated += 1;
            }
        }
        assert_eq!(truncated, 3, "every third line hits the limit");
        file.flush().expect("flush");
        let current = fs::read_to_string(&config.path).expect("read");
        assert!(current.len() <= 100, "{current}");
        assert!(current.contains("line 09"), "{current}");

        // Once the obstacle is gone, rotation works again.
        fs::remove_dir_all(&blocker).expect("rmdir");
        let mut rotated = 0;
        for i in 10..20 {
            if let Written::Rotated = file.write_line(line(i).as_bytes()).expect("write") {
                rotated += 1;
            }
        }
        assert_eq!(rotated, 3);
        file.flush().expect("flush");
        assert!(blocker.is_file(), "rotation resumed");
        let current = fs::read_to_string(&config.path).expect("read");
        assert!(current.contains("line 19"), "{current}");
    }

    /// A rotation that cannot move the current file (on Windows another
    /// program holds it open without delete sharing; here it was deleted)
    /// loses only the current file's content, not the rotated history.
    #[cfg(unix)]
    #[test]
    fn a_failed_rotation_keeps_the_rotated_history() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig {
            path: dir.path().join("zebrad.log"),
            max_bytes: 100,
            keep: 3,
        };
        let rotated = |n: usize| dir.path().join(format!("zebrad.log.{n}"));
        for (n, text) in [(1, "one"), (2, "two"), (3, "three")] {
            fs::write(rotated(n), text).expect("seed a rotated file");
        }
        let mut file = RotatingFile::open(config.clone()).expect("open");
        let line = |i: usize| format!("line {i:02} {}\n", "x".repeat(21));
        for round in 0..3 {
            // 90 of the 100 bytes, so the next 30-byte line crosses the
            // limit; after a round the file already holds that line.
            let fits = if round == 0 { 3 } else { 2 };
            for i in 0..fits {
                assert!(matches!(
                    file.write_line(line(i).as_bytes()).expect("write"),
                    Written::Plain
                ));
            }
            fs::remove_file(&config.path).expect("delete the current file");
            let written = file.write_line(line(9).as_bytes()).expect("write");
            assert!(matches!(written, Written::Truncated(_)), "{written:?}");
            for (n, text) in [(1, "one"), (2, "two"), (3, "three")] {
                assert_eq!(
                    fs::read_to_string(rotated(n)).ok().as_deref(),
                    Some(text),
                    "round {round}: zebrad.log.{n}"
                );
            }
            file.flush().expect("flush");
            assert_eq!(
                fs::read_to_string(&config.path).expect("read"),
                line(9),
                "round {round}"
            );
        }
        assert_eq!(existing_files(&config).len(), 4);
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(leftovers.len(), 4, "{leftovers:?}");
    }

    /// The names of the files in `dir`, sorted.
    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// A rotation that fails at any step (on Windows another program holds
    /// one of the files open without delete sharing) undoes the steps
    /// already taken: the rotated history is untouched, the current file is
    /// back for the caller to truncate, and no staging file is left behind.
    #[test]
    fn a_rotation_that_fails_at_any_step_keeps_every_file() {
        let line = format!("line 00 {}\n", "x".repeat(21));
        let history = [(1, "one"), (2, "two"), (3, "three")];
        let all = ["zebrad.log", "zebrad.log.1", "zebrad.log.2", "zebrad.log.3"];
        for failing in [
            "zebrad.log",
            "zebrad.log.3",
            "zebrad.log.2",
            "zebrad.log.1",
            "zebrad.log.rotating",
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let config = RotatingLogConfig {
                path: dir.path().join("zebrad.log"),
                max_bytes: 100,
                keep: 3,
            };
            let rotated = |n: usize| dir.path().join(format!("zebrad.log.{n}"));
            for (n, text) in history {
                fs::write(rotated(n), text).expect("seed a rotated file");
            }
            let mut file = RotatingFile::open(config.clone()).expect("open");
            file.write_line(line.as_bytes()).expect("write");
            let failing_path = dir.path().join(failing);

            // The first move of `failing` fails. Moving it back, as the undo
            // does for `zebrad.log.rotating`, works.
            let failed = Cell::new(false);
            let rotation = file.rotate_with(|from, to| {
                if from == failing_path.as_path() && !failed.replace(true) {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "held open by another program",
                    ))
                } else {
                    fs::rename(from, to)
                }
            });
            assert!(rotation.is_err(), "moving {failing} fails the rotation");
            assert_eq!(
                fs::read_to_string(&config.path).expect("read"),
                line,
                "{failing} failed: zebrad.log"
            );
            for (n, text) in history {
                assert_eq!(
                    fs::read_to_string(rotated(n)).ok().as_deref(),
                    Some(text),
                    "{failing} failed: zebrad.log.{n}"
                );
            }
            assert_eq!(file_names(dir.path()), all, "{failing} failed");

            // Once nothing holds the file, rotating drops only the oldest one.
            file.rotate().expect("rotate");
            assert_eq!(fs::read_to_string(&config.path).expect("read"), "");
            for (n, text) in [(1, line.as_str()), (2, "one"), (3, "two")] {
                assert_eq!(
                    fs::read_to_string(rotated(n)).ok().as_deref(),
                    Some(text),
                    "{failing} failed, then rotated: zebrad.log.{n}"
                );
            }
            assert_eq!(
                file_names(dir.path()),
                all,
                "{failing} failed, then rotated"
            );
        }
    }

    /// The scenario of the test above on Windows, with the file really held:
    /// another program opens `zebrad.log.1` without delete sharing, so every
    /// rotation fails to move it, and the rotated history stays as it was.
    #[cfg(windows)]
    #[test]
    fn a_rotated_file_held_open_keeps_the_rotated_history() {
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig {
            path: dir.path().join("zebrad.log"),
            max_bytes: 100,
            keep: 3,
        };
        let rotated = |n: usize| dir.path().join(format!("zebrad.log.{n}"));
        let history = [(1, "one"), (2, "two"), (3, "three")];
        for (n, text) in history {
            fs::write(rotated(n), text).expect("seed a rotated file");
        }
        let _held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(rotated(1))
            .expect("hold zebrad.log.1 open");
        let mut file = RotatingFile::open(config.clone()).expect("open");
        let line = |i: usize| format!("line {i:02} {}\n", "x".repeat(21));
        for round in 0..3 {
            // 90 of the 100 bytes, so the next 30-byte line crosses the
            // limit; after a round the file already holds that line.
            let fits = if round == 0 { 3 } else { 2 };
            for i in 0..fits {
                assert!(matches!(
                    file.write_line(line(i).as_bytes()).expect("write"),
                    Written::Plain
                ));
            }
            let written = file.write_line(line(9).as_bytes()).expect("write");
            assert!(matches!(written, Written::Truncated(_)), "{written:?}");
            for (n, text) in history {
                assert_eq!(
                    fs::read_to_string(rotated(n)).ok().as_deref(),
                    Some(text),
                    "round {round}: zebrad.log.{n}"
                );
            }
            file.flush().expect("flush");
            assert_eq!(
                fs::read_to_string(&config.path).expect("read"),
                line(9),
                "round {round}"
            );
        }
        assert_eq!(
            file_names(dir.path()),
            ["zebrad.log", "zebrad.log.1", "zebrad.log.2", "zebrad.log.3"]
        );
    }

    #[test]
    fn keep_zero_truncates_the_current_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig {
            path: dir.path().join("zebrad.log"),
            max_bytes: 100,
            keep: 0,
        };
        let mut file = RotatingFile::open(config.clone()).expect("open");
        for i in 0..10 {
            file.write_line(format!("line {i:02} {}\n", "x".repeat(21)).as_bytes())
                .expect("write");
        }
        file.flush().expect("flush");
        assert_eq!(existing_files(&config), std::slice::from_ref(&config.path));
        let current = fs::read_to_string(&config.path).expect("read");
        assert!(current.len() <= 100, "{current}");
        assert!(current.starts_with("line 09"), "{current}");
    }

    /// The messages of the WARN events `f` emits on this thread.
    fn warnings(f: impl FnOnce()) -> Vec<String> {
        struct Warnings(mpsc::Sender<String>);

        struct Message(Option<String>);

        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                if field.name() == "message" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }

        impl tracing::Subscriber for Warnings {
            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                *metadata.level() == tracing::Level::WARN
            }

            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }

            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

            fn event(&self, event: &tracing::Event<'_>) {
                let mut message = Message(None);
                event.record(&mut message);
                let _ = self.0.send(message.0.unwrap_or_default());
            }

            fn enter(&self, _: &tracing::span::Id) {}

            fn exit(&self, _: &tracing::span::Id) {}
        }

        let (tx, rx) = mpsc::channel();
        tracing::subscriber::with_default(Warnings(tx), f);
        rx.try_iter().collect()
    }

    #[test]
    fn a_persistently_failing_sink_warns_once_per_streak() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig::new(dir.path().join("zebrad.log"));
        let mut file = RotatingFile::open(config.clone()).expect("open");
        // A read-only handle refuses every write, on every platform.
        let read_only = || File::open(&config.path).expect("open read-only");
        let append = || {
            OpenOptions::new()
                .append(true)
                .open(&config.path)
                .expect("open append")
        };
        let mut failures = FailureStreak::new(ZEBRAD_LOG);
        // A line reaches the file when the buffer is flushed.
        let mut write = |file: &mut RotatingFile| {
            failures.observe(file.write_line(b"line\n"));
            failures.flushed(file.flush());
        };

        file.out = BufWriter::new(read_only());
        let warned = warnings(|| {
            for _ in 0..5 {
                write(&mut file);
            }
        });
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].contains("later failures are not reported until a write succeeds"),
            "{warned:?}"
        );

        // A successful write ends the streak; the next failure is reported again.
        file.out = BufWriter::new(append());
        let warned = warnings(|| write(&mut file));
        assert!(warned.is_empty(), "{warned:?}");
        file.out = BufWriter::new(read_only());
        let warned = warnings(|| {
            for _ in 0..3 {
                write(&mut file);
            }
        });
        assert_eq!(warned.len(), 1, "{warned:?}");
    }

    #[test]
    fn a_failing_rotation_warns_once_per_streak() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig {
            path: dir.path().join("zebrad.log"),
            max_bytes: 100,
            keep: 1,
        };
        let blocker = dir.path().join("zebrad.log.1");
        let block = || {
            fs::create_dir(&blocker).expect("mkdir");
            fs::write(blocker.join("inner"), b"x").expect("write inner");
        };
        block();
        let mut file = RotatingFile::open(config.clone()).expect("open");
        let line = |i: usize| format!("line {i:02} {}\n", "x".repeat(21));
        let mut failures = FailureStreak::new(ZEBRAD_LOG);

        // Three rotations fail and truncate instead: one warning.
        let warned = warnings(|| {
            for i in 0..10 {
                failures.observe(file.write_line(line(i).as_bytes()));
            }
        });
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("truncated it instead"), "{warned:?}");

        // A rotation that works ends the streak; the next failure is reported.
        fs::remove_dir_all(&blocker).expect("rmdir");
        let warned = warnings(|| {
            for i in 10..16 {
                failures.observe(file.write_line(line(i).as_bytes()));
            }
        });
        assert!(warned.is_empty(), "{warned:?}");
        fs::remove_file(&blocker).expect("remove the rotated file");
        block();
        let warned = warnings(|| {
            for i in 16..26 {
                failures.observe(file.write_line(line(i).as_bytes()));
            }
        });
        assert_eq!(warned.len(), 1, "{warned:?}");
    }

    /// Lines that would take the queue past its limit in bytes, because the
    /// writer could not keep up, are dropped and leave a marker in the file,
    /// where the gap is, so the file does not look continuous.
    #[test]
    fn queued_bytes_over_the_limit_are_dropped_and_marked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig::new(dir.path().join("zebrad.log"));
        let (open_gate, gate) = mpsc::channel::<()>();
        // Room for two 30-byte lines, and the writer waits for the gate: two
        // are queued and the other eight are dropped.
        let limit = 2 * queue_cost(30);
        let writer =
            LogFileWriter::spawn_with(config.clone(), LogSpan::Current, limit, append, move || {
                let _ = gate.recv();
            })
            .expect("spawn");
        let line = |i: usize| format!("line {i:02} {}", "x".repeat(21));
        for i in 0..10 {
            writer.write_line(LogStream::Stdout, &line(i));
        }
        assert_eq!(writer.dropped(), 8);
        open_gate.send(()).expect("open the gate");
        // Once the queued lines are on disk, the queue is empty again.
        let queued = format!("{}\n{}\n", line(0), line(1));
        read_until(&config.path, &queued);
        writer.write_line(LogStream::Stdout, "after");
        assert_eq!(writer.dropped(), 0, "the marker went out with the line");
        drop(writer);
        read_until(
            &config.path,
            &format!("{queued}[launcher] 8 lines dropped\nafter\n"),
        );
    }

    /// Each queued line costs the queue [`PER_LINE`] bytes on top of its
    /// own, as it takes that much memory: a stalled disk and a node that
    /// prints empty lines (one byte each, the newline) do not fill memory
    /// with a million of them.
    #[test]
    fn short_lines_are_charged_their_overhead_in_the_queue() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig::new(dir.path().join("zebrad.log"));
        let (open_gate, gate) = mpsc::channel::<()>();
        let writer = LogFileWriter::spawn_with(
            config.clone(),
            LogSpan::Current,
            QUEUE_BYTES,
            append,
            move || {
                let _ = gate.recv();
            },
        )
        .expect("spawn");
        // Twice as many empty lines as the queue may hold, while the writer
        // waits.
        let written = 2 * (QUEUE_BYTES / PER_LINE);
        for _ in 0..written {
            writer.write_line(LogStream::Stdout, "");
        }
        let dropped = usize::try_from(writer.dropped())
            .expect("at most the `written` lines were dropped, and that count is a usize");
        let queued = written - dropped;
        assert!(
            queued > 0 && queued <= QUEUE_BYTES / PER_LINE,
            "{queued} of {written} empty lines were queued"
        );
        // The writer gives back what it charged: once the queued lines are
        // on disk, the next line is queued, behind the marker.
        open_gate.send(()).expect("open the gate");
        read_until(&config.path, &"\n".repeat(queued));
        writer.write_line(LogStream::Stdout, "after");
        assert_eq!(writer.dropped(), 0, "the marker went out with the line");
        drop(writer);
        read_until(
            &config.path,
            &format!(
                "{}[launcher] {dropped} lines dropped\nafter\n",
                "\n".repeat(queued)
            ),
        );
    }

    /// A line waits in the buffer for about a second at most: lines that
    /// keep coming reach the file while they do, the last within a second of
    /// being written, and the file gets about one write a second.
    #[test]
    fn lines_reach_the_file_within_a_second_of_the_last_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig::new(dir.path().join("zebrad.log"));
        let writes = Arc::new(AtomicUsize::new(0));
        let writer = LogFileWriter::spawn_with(
            config.clone(),
            LogSpan::Current,
            QUEUE_BYTES,
            counted(&writes),
            || {},
        )
        .expect("spawn");
        let lines = |n: usize| -> String { (0..n).map(|i| format!("line {i}\n")).collect() };
        // Ten lines a second for 2.4 s, or longer where sleeps overshoot (as
        // on macOS runners): the queue is never empty for long.
        let first = Instant::now();
        let mut last = first;
        for i in 0..25 {
            if i > 0 {
                thread::sleep(Duration::from_millis(100));
            }
            writer.write_line(LogStream::Stdout, &format!("line {i}"));
            last = Instant::now();
        }
        let content = fs::read_to_string(&config.path).expect("read");
        assert!(
            content.starts_with(&lines(10)),
            "the first second's lines are on disk: {content:?}"
        );
        read_until(&config.path, &lines(25));
        let done = Instant::now();
        let waited = done.duration_since(last);
        assert!(
            waited <= FLUSH_EVERY + Duration::from_millis(500),
            "the last line waited {waited:?}"
        );
        // One write a flush, as 25 short lines neither fill the buffer nor
        // rotate the file: at once for the first line, then at least a second
        // apart, and all before the file held every line. At 0, 1, 2 and 3 s
        // when the sleeps keep time, so 4 writes; more only if the lines took
        // longer.
        let took = done.duration_since(first);
        let most = 1 + usize::try_from(took.as_secs())
            .expect("the test runs for seconds, which fit in a usize");
        let writes = writes.load(Ordering::Relaxed);
        assert!(
            writes <= most,
            "25 lines took {took:?} to reach the file, in {writes} writes (at most {most})"
        );
        drop(writer);
    }

    /// A burst is written in buffer-sized writes, not one write per line.
    #[test]
    fn a_burst_of_lines_is_written_in_few_writes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig::new(dir.path().join("zebrad.log"));
        let writes = Arc::new(AtomicUsize::new(0));
        let (open_gate, gate) = mpsc::channel::<()>();
        let writer = LogFileWriter::spawn_with(
            config.clone(),
            LogSpan::Current,
            QUEUE_BYTES,
            counted(&writes),
            move || {
                let _ = gate.recv();
            },
        )
        .expect("spawn");
        // 1,000 lines of 100 bytes queued while the writer waits: 100 KB.
        let line = |i: usize| format!("line {i:04} {}", "x".repeat(89));
        for i in 0..1000 {
            writer.write_line(LogStream::Stdout, &line(i));
        }
        assert_eq!(writer.dropped(), 0);
        open_gate.send(()).expect("open the gate");
        let expected: String = (0..1000).map(|i| format!("{}\n", line(i))).collect();
        read_until(&config.path, &expected);
        // One write when the 64 KiB buffer fills, one when the queue empties.
        let writes = writes.load(Ordering::Relaxed);
        assert!(writes <= 3, "1,000 lines took {writes} writes");
        drop(writer);
    }

    /// Closing waits for the writer thread: once it returns, every line
    /// queued before it is on disk, so a Zeal that exits right after loses
    /// none of zebrad's last lines.
    #[tokio::test]
    async fn closing_waits_until_the_queued_lines_are_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig::new(dir.path().join("zebrad.log"));
        let (open_gate, gate) = mpsc::channel::<()>();
        let writer = LogFileWriter::spawn_with(
            config.clone(),
            LogSpan::Current,
            QUEUE_BYTES,
            append,
            move || {
                let _ = gate.recv();
            },
        )
        .expect("spawn");
        for i in 0..100 {
            writer.write_line(LogStream::Stdout, &format!("line {i}"));
        }
        // The writer takes its first line only after the close has begun.
        let opener = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            let _ = open_gate.send(());
        });
        writer.close().await;
        let expected: String = (0..100).map(|i| format!("line {i}\n")).collect();
        assert_eq!(fs::read_to_string(&config.path).expect("read"), expected);
        opener.join().expect("the opener ends");
    }

    /// A writer stuck on a stalled disk does not hold up the shutdown.
    #[tokio::test(start_paused = true)]
    async fn closing_gives_up_on_a_stuck_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig::new(dir.path().join("zebrad.log"));
        let (_gate_open, gate) = mpsc::channel::<()>();
        let writer =
            LogFileWriter::spawn_with(config, LogSpan::Current, QUEUE_BYTES, append, move || {
                let _ = gate.recv();
            })
            .expect("spawn");
        writer.write_line(LogStream::Stdout, "never written while the test runs");
        let started = tokio::time::Instant::now();
        writer.close().await;
        assert_eq!(started.elapsed(), CLOSE_WAIT);
    }

    #[test]
    fn writer_thread_persists_lines_and_marks_streams() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig::new(dir.path().join("logs").join("zebrad.log"));
        let writer = LogFileWriter::spawn(config.clone(), LogSpan::Current).expect("spawn");
        writer.write_line(LogStream::Stdout, "hello");
        writer.write_line(LogStream::Stderr, "oops");
        writer.write_line(LogStream::Launcher, "note");
        assert_eq!(writer.dropped(), 0);
        drop(writer);
        // Dropping the last sender ends the thread; poll until it has flushed.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let content = fs::read_to_string(&config.path).unwrap_or_default();
            if content == "hello\n[stderr] oops\n[launcher] note\n" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "log file content: {content:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn truncate_fallback_succeeds_when_flush_fails_with_storage_full() {
        struct QuotaWriter {
            file: File,
            fail_writes: Arc<AtomicBool>,
        }
        impl Write for QuotaWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.fail_writes.load(Ordering::Acquire) {
                    return Err(io::Error::from(io::ErrorKind::StorageFull));
                }
                self.file.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                if self.fail_writes.load(Ordering::Acquire) {
                    return Err(io::Error::from(io::ErrorKind::StorageFull));
                }
                self.file.flush()
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let config = RotatingLogConfig {
            path: dir.path().join("zebrad.log"),
            max_bytes: 40,
            keep: 1,
        };
        let fail_first_handle = Arc::new(AtomicBool::new(false));
        let opened = Arc::new(AtomicUsize::new(0));
        let fail_clone = Arc::clone(&fail_first_handle);
        let opened_clone = Arc::clone(&opened);
        let mut file = RotatingFile::open_with(config.clone(), move |path| {
            let n = opened_clone.fetch_add(1, Ordering::Relaxed);
            // The initial handle fails to flush at rotation (`StorageFull`), while the
            // reopened handle after truncation succeeds because space was reclaimed.
            let fail = if n == 0 {
                Arc::clone(&fail_clone)
            } else {
                Arc::new(AtomicBool::new(false))
            };
            Ok(QuotaWriter {
                file: append(path)?,
                fail_writes: fail,
            })
        })
        .expect("open");

        file.write_line(b"012345678901234567890123456789\n")
            .expect("buffered write");
        fail_first_handle.store(true, Ordering::Release);

        let res = file
            .write_line(b"after-truncate\n")
            .expect("truncate fallback reclaims space without flushing full buffer");
        assert!(matches!(res, Written::Truncated(_)), "{res:?}");
        file.flush().expect("flush fresh handle");
        assert_eq!(
            fs::read_to_string(&config.path).expect("read"),
            "after-truncate\n"
        );
    }
}

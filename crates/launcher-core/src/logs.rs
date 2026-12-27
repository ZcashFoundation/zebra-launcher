//! Parsing and classification of zebrad output.
//!
//! zebrad logs with `tracing-subscriber`'s default `Full` format, without colour
//! when stdout is not a terminal:
//!
//! ```text
//! 2026-10-23T18:35:20.128340Z  INFO sig{kind=SignalKind(15) name="SIGTERM"}: zebrad::signal: received SIGTERM, starting shutdown
//! ```
//!
//! That is an RFC 3339 timestamp, the level right-aligned to five characters,
//! zero or more spans each followed by `: `, the target followed by `: `, and
//! the message with its fields. A multi-line message continues on lines with no
//! timestamp. Panics and fatal errors go to stderr in Rust's and abscissa's
//! formats, where a panic's message is on the line after `thread '...' panicked at`.
//!
//! The exact wording matched here is pinned by the fixtures in `tests/fixtures`;
//! re-capture them when the bundled zebrad changes.

use launcher_types::{
    ExitClass, LogDialect, LogEvent, LogLevel, LogLine, LogStream, canonical_target,
};

/// Parses one line of zebrad output.
///
/// Never fails: a line that does not start with a timestamp and level keeps its
/// whole text as the message, with no level or target.
pub fn parse_line(seq: u64, stream: LogStream, raw: &str) -> LogLine {
    let raw = raw.trim_end_matches(['\r', '\n']);
    let unparsed = || LogLine {
        seq,
        stream,
        timestamp: None,
        level: None,
        spans: None,
        target: None,
        message: raw.to_string(),
        dropped: None,
        event: None,
    };

    let Some((timestamp, rest)) = raw.split_once(' ') else {
        return unparsed();
    };
    if !is_timestamp(timestamp) {
        return unparsed();
    }
    let rest = rest.trim_start_matches(' ');
    let Some((level, rest)) = rest.split_once(' ') else {
        return unparsed();
    };
    let Some(level) = LogLevel::parse(level) else {
        return unparsed();
    };

    let (spans, target, message) = split_prefix(rest);
    LogLine {
        seq,
        stream,
        timestamp: Some(timestamp.to_string()),
        level: Some(level),
        spans,
        target,
        message: message.to_string(),
        dropped: None,
        event: None,
    }
}

/// Returns true for `YYYY-MM-DDTHH:MM:SS[.fraction]Z`.
fn is_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 20 || b[b.len() - 1] != b'Z' {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| b[range].iter().all(u8::is_ascii_digit);
    let fixed = digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && b[10] == b'T'
        && digits(11..13)
        && b[13] == b':'
        && digits(14..16)
        && b[16] == b':'
        && digits(17..19);
    if !fixed {
        return false;
    }
    match &b[19..b.len() - 1] {
        [] => true,
        [b'.', fraction @ ..] => !fraction.is_empty() && fraction.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

/// Splits `[span: ]*target: message` into its parts.
///
/// Separators are `: ` outside braces and quotes, so span fields such as
/// `init{config=Config { checkpoint_sync: true }}` stay intact. A segment ending
/// in `}` is a span. A chain of spans whose last one has no fields
/// (`sync:try_to_sync` or `crawl_and_dial{new_peer_interval=61s}:crawl`) is a
/// span when another segment that looks like a target follows it. The first
/// remaining path-like segment is the target; everything after it is the
/// message. If no target is found the whole input is the message.
fn split_prefix(rest: &str) -> (Option<String>, Option<String>, &str) {
    let mut spans: Vec<&str> = Vec::new();
    let mut segment_start = 0;
    let mut cursor = 0;

    while let Some((end, next)) = next_separator(rest, cursor) {
        let segment = &rest[segment_start..end];
        // Spans without fields print as bare names, and nested spans are joined by
        // single colons (`sync:try_to_sync`, `crawl_and_dial{..}:crawl`). Treat a
        // chain that ends in a bare name as spans when a target with a module path
        // follows it.
        let followed_by_target = next_separator(rest, next)
            .is_some_and(|(e, _)| rest[next..e].contains("::") && is_path_like(&rest[next..e]));
        if segment.ends_with('}') || (is_span_chain(segment) && followed_by_target) {
            spans.push(segment);
        } else if is_path_like(segment) {
            let spans = (!spans.is_empty()).then(|| spans.join(": "));
            return (spans, Some(segment.to_string()), &rest[next..]);
        } else {
            break;
        }
        segment_start = next;
        cursor = next;
    }

    (None, None, rest)
}

/// Finds the next `: ` at brace depth zero and outside quotes, starting at `from`.
/// Returns the separator's index and the index just after it.
fn next_separator(s: &str, from: usize) -> Option<(usize, usize)> {
    let b = s.as_bytes();
    let mut nesting = Nesting::default();
    (from..b.len())
        .find(|&i| nesting.is_top_level(b[i]) && b[i] == b':' && b.get(i + 1) == Some(&b' '))
        .map(|i| (i, i + 2))
}

/// Tracks brace depth and double-quoted strings while scanning span fields.
#[derive(Default)]
struct Nesting {
    depth: usize,
    in_string: bool,
    escaped: bool,
}

impl Nesting {
    /// Feeds the next byte and returns true if it is outside braces and quotes.
    fn is_top_level(&mut self, c: u8) -> bool {
        if self.in_string {
            if self.escaped {
                self.escaped = false;
            } else if c == b'\\' {
                self.escaped = true;
            } else if c == b'"' {
                self.in_string = false;
            }
            return false;
        }
        match c {
            b'"' => self.in_string = true,
            b'{' => self.depth += 1,
            b'}' => self.depth = self.depth.saturating_sub(1),
            _ => return self.depth == 0,
        }
        false
    }
}

/// Returns true for spans joined by single colons outside braces and quotes,
/// each a bare name, a name with fields or the anonymous `{fields}`:
/// `checkpoint`, `sync:try_to_sync` or `crawl_and_dial{new_peer_interval=61s}:crawl`.
fn is_span_chain(s: &str) -> bool {
    let b = s.as_bytes();
    let mut nesting = Nesting::default();
    let mut start = 0;
    for (i, &c) in b.iter().enumerate() {
        if nesting.is_top_level(c) && c == b':' {
            if !is_span(&s[start..i]) {
                return false;
            }
            start = i + 1;
        }
    }
    is_span(&s[start..])
}

/// Returns true for one span: `name`, `name{fields}` or `{fields}`.
fn is_span(s: &str) -> bool {
    match s.split_once('{') {
        None => is_identifier(s),
        Some((name, _)) => (name.is_empty() || is_identifier(name)) && s.ends_with('}'),
    }
}

fn is_identifier(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Returns true for a Rust module path such as `zebra_rpc::server`.
fn is_path_like(s: &str) -> bool {
    !s.is_empty()
        && s.split("::").all(|part| {
            !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// Detects notable events in a stream of parsed lines, in one implementation's
/// [`LogDialect`]: its own words in the configuration and fatal errors, and its
/// targets read as zebrad's ([`canonical_target`]).
///
/// Panics span two stderr lines, so detection keeps a little state. Use one
/// detector per zebrad run.
#[derive(Debug)]
pub struct Detector {
    dialect: LogDialect,
    /// The previous stderr line was `thread '...' panicked at ...`, so the next
    /// non-empty line is the panic message.
    pending_panic: bool,
    /// The event [`Self::detect`] last returned is a panic's.
    panicked: bool,
    /// The listener zebrad last said it was opening, for a bind error that
    /// does not name it.
    opening: Option<String>,
}

impl Detector {
    /// Creates a detector for a new run of an implementation that logs in `dialect`.
    pub fn new(dialect: LogDialect) -> Self {
        Self {
            dialect,
            pending_panic: false,
            panicked: false,
            opening: None,
        }
    }

    /// Feeds one line and returns the event it carries, if any.
    pub fn detect(&mut self, line: &LogLine) -> Option<LogEvent> {
        self.panicked = false;
        match line.stream {
            LogStream::Stdout => self.detect_stdout(line),
            LogStream::Stderr => self.detect_stderr(line),
            LogStream::Launcher => None,
        }
    }

    /// Whether the event [`Self::detect`] last returned is a panic's message. A panic need not
    /// end the process: Zakura's unwind, and it catches those of the tasks it can drop, such as
    /// a peer's.
    pub fn was_panic(&self) -> bool {
        self.panicked
    }

    fn detect_stderr(&mut self, line: &LogLine) -> Option<LogEvent> {
        let message = line.message.trim();
        if self.pending_panic {
            if message.is_empty() {
                return None;
            }
            self.pending_panic = false;
            self.panicked = true;
            return Some(classify_panic(message));
        }
        if message.starts_with("thread '") && message.contains("panicked at") {
            self.pending_panic = true;
            return None;
        }
        let product = self.dialect.product;
        if message.starts_with(&format!(
            "error: {product} could not load the provided configuration"
        )) {
            return Some(LogEvent::ConfigError);
        }
        let fatal = format!("error: {} fatal error: ", self.dialect.fatal);
        if let Some(detail) = message.strip_prefix(&fatal) {
            let message = detail.to_string();
            // Zakura prints this line only when it cannot start: it could not load its
            // configuration, refused the loaded file (`mining.miner_mesh` without the v2 stack,
            // say), or could not open its log file. zebrad prints it also when a component
            // fails to shut down, after it ran.
            if self.dialect == LogDialect::ZAKURA {
                return Some(LogEvent::ConfigRefused { message });
            }
            return Some(LogEvent::FatalError { message });
        }
        None
    }
}

impl Detector {
    fn detect_stdout(&mut self, line: &LogLine) -> Option<LogEvent> {
        let (Some(target), Some(level)) = (line.target.as_deref(), line.level) else {
            return None;
        };
        let target = &*canonical_target(target);
        let message = line.message.as_str();
        if target == LIGHTWALLETD_TARGET
            && let Some(addr) = message
                .strip_prefix("Trying to open ")
                .and_then(|rest| rest.strip_suffix("..."))
        {
            self.opening = Some(addr.to_string());
            return None;
        }
        // A listener that cannot bind ends zebrad's start with an error, not a
        // panic: `shutting down Zebra due to an error error=Address already in use
        // (os error 98) report=`, at ERROR. Zakura logs it at WARN, says Zakura,
        // and ends this way when it cannot open its database, or refuses its storage
        // mode or verification limits, too.
        let shutting_down = |product| {
            message
                .strip_prefix("shutting down ")
                .and_then(|rest| rest.strip_prefix(product))
                .is_some_and(|rest| rest.starts_with(" due to an error"))
        };
        if target == "zebrad::components::tokio"
            && matches!(level, LogLevel::Error | LogLevel::Warn)
            && (shutting_down(LogDialect::ZEBRAD.product)
                || shutting_down(LogDialect::ZAKURA.product))
        {
            let error = message
                .split_once(" error=")
                .map_or(message, |(_, rest)| rest)
                .split(" report=")
                .next()
                .unwrap_or(message);
            if is_db_locked(error) {
                let message = error.to_string();
                return Some(LogEvent::DbLocked { message });
            }
            if error.contains(ZAKURA_DB_OPEN) {
                let message = error.to_string();
                return Some(LogEvent::DbOpenFailed { message });
            }
            if is_address_in_use(error) {
                let message = match self.opening.take() {
                    Some(listener) => format!("{listener}: {error}"),
                    None => error.to_string(),
                };
                return Some(LogEvent::PortInUse { message });
            }
            if ZAKURA_CONFIG_REFUSALS
                .iter()
                .any(|refusal| error.starts_with(refusal))
            {
                let message = error.to_string();
                return Some(LogEvent::ConfigRefused { message });
            }
        }
        detect_stdout(target, level, message)
    }
}

/// The target of zebrad's light wallet server lines.
const LIGHTWALLETD_TARGET: &str = "zebra_rpc::lightwalletd::server";

/// Whether an error message says another process holds the state database:
/// zebrad 7.0's panic and zebrad 7.1's.
fn is_db_locked(message: &str) -> bool {
    ["Database likely already open", "locked by another process"]
        .iter()
        .any(|text| message.contains(text))
}

/// Zakura's error for any database RocksDB refuses to open. Its hint names a held lock and a
/// folder it cannot write, but the error leaves out RocksDB's own, which says which: the
/// message cannot tell a lock from a folder it cannot write or a broken database.
const ZAKURA_DB_OPEN: &str = "cannot open state database at ";

/// How Zakura's errors start for a loaded configuration it refuses once it runs, before it
/// opens its database: its storage mode check (a pruned `tx_retention` under the floor) and its
/// block verification limits. Its other checks of the loaded file print its fatal error line.
const ZAKURA_CONFIG_REFUSALS: [&str; 2] = [
    "invalid state storage configuration: ",
    "block verification concurrency limits ",
];

/// Whether an error message is the OS's "address in use": `os error 98` on
/// Linux, 48 on macOS and 10048 on Windows. An io::Error's `Debug` text names
/// the kind, `kind: AddrInUse`, which is the only part that is not localized on
/// Windows.
fn is_address_in_use(message: &str) -> bool {
    message.contains("already in use")
        || message.contains("(os error 10048)")
        || message.contains("kind: AddrInUse")
}

fn detect_stdout(target: &str, level: LogLevel, message: &str) -> Option<LogEvent> {
    let event = match target {
        "zebrad::signal" => LogEvent::ShutdownRequested {
            reason: message
                .strip_prefix("received ")?
                .strip_suffix(", starting shutdown")?
                .to_string(),
        },
        "zebrad::components::sync::end_of_support"
            if level == LogLevel::Warn
                && message.starts_with("Your ")
                && message.contains(" release is too old") =>
        {
            LogEvent::EosWarn {
                message: message.to_string(),
            }
        }
        _ => return None,
    };
    Some(event)
}

fn classify_panic(message: &str) -> LogEvent {
    let message = message.to_string();
    if is_db_locked(&message) {
        LogEvent::DbLocked { message }
    } else if is_address_in_use(&message) {
        LogEvent::PortInUse { message }
    } else if message.contains("refuses to run") {
        LogEvent::EosHalt { message }
    } else {
        LogEvent::Panic { message }
    }
}

/// The deterministic exit class `event` implies, if any: a cause that a
/// restart without a change cannot fix. The supervisor keeps the first one
/// seen in a run for [`classify_exit`].
pub fn classify_event(event: &LogEvent) -> Option<ExitClass> {
    Some(match event {
        LogEvent::ConfigError | LogEvent::ConfigRefused { .. } => ExitClass::ConfigError,
        LogEvent::EosHalt { .. } => ExitClass::EosHalt,
        LogEvent::DbLocked { .. } => ExitClass::DbLocked,
        LogEvent::DbOpenFailed { .. } => ExitClass::DbOpenFailed,
        LogEvent::PortInUse { .. } => ExitClass::PortInUse,
        _ => return None,
    })
}

/// Classifies how a run ended from its exit code (`None` when killed by a
/// signal) and the first deterministic cause detected during the run
/// ([`classify_event`]).
///
/// The deterministic cause wins over the exit code, because zebrad exits 1 for
/// a config error and aborts (134 on Unix) for the panics, which alone say
/// little.
pub fn classify_exit(exit_code: Option<i32>, cause: Option<ExitClass>) -> ExitClass {
    cause.unwrap_or(match exit_code {
        Some(0) => ExitClass::Clean,
        _ => ExitClass::Crash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdout(raw: &str) -> LogLine {
        parse_line(1, LogStream::Stdout, raw)
    }

    #[test]
    fn parses_a_plain_line() {
        let line =
            stdout("2026-10-23T18:35:01.943882Z  INFO zebrad::commands::start: Starting zebrad");
        assert_eq!(
            line.timestamp.as_deref(),
            Some("2026-10-23T18:35:01.943882Z")
        );
        assert_eq!(line.level, Some(LogLevel::Info));
        assert_eq!(line.spans, None);
        assert_eq!(line.target.as_deref(), Some("zebrad::commands::start"));
        assert_eq!(line.message, "Starting zebrad");
    }

    #[test]
    fn parses_an_anonymous_global_span() {
        let line = stdout(
            "2026-10-23T18:35:01.943840Z  INFO {zebrad=\"ad6528b\" net=\"Regtest\"}: zebrad::components::metrics: Opened metrics endpoint at 127.0.0.1:19999",
        );
        assert_eq!(
            line.spans.as_deref(),
            Some("{zebrad=\"ad6528b\" net=\"Regtest\"}")
        );
        assert_eq!(line.target.as_deref(), Some("zebrad::components::metrics"));
        assert_eq!(line.message, "Opened metrics endpoint at 127.0.0.1:19999");
    }

    #[test]
    fn parses_nested_braces_and_colons_inside_span_fields() {
        let line = stdout(
            "2026-10-23T18:35:02.022628Z  INFO init{config=Config { checkpoint_sync: true } network=Regtest { activation_heights: {Height(0): Genesis} }}: zebra_consensus::router: starting state checkpoint validation",
        );
        assert_eq!(
            line.spans.as_deref(),
            Some(
                "init{config=Config { checkpoint_sync: true } network=Regtest { activation_heights: {Height(0): Genesis} }}"
            )
        );
        assert_eq!(line.target.as_deref(), Some("zebra_consensus::router"));
        assert_eq!(line.message, "starting state checkpoint validation");
    }

    #[test]
    fn parses_a_signal_span_and_keeps_colons_in_the_message() {
        let line = stdout(
            "2026-10-23T18:35:20.128340Z  INFO sig{kind=SignalKind(15) name=\"SIGTERM\"}: zebrad::signal: received SIGTERM, starting shutdown: now",
        );
        assert_eq!(
            line.spans.as_deref(),
            Some("sig{kind=SignalKind(15) name=\"SIGTERM\"}")
        );
        assert_eq!(line.target.as_deref(), Some("zebrad::signal"));
        assert_eq!(line.message, "received SIGTERM, starting shutdown: now");
    }

    #[test]
    fn a_bare_span_name_before_a_target_is_a_span() {
        let line =
            stdout("2026-01-01T00:00:00Z  WARN open_listener: zebra_network::init: oops: twice");
        assert_eq!(line.spans.as_deref(), Some("open_listener"));
        assert_eq!(line.target.as_deref(), Some("zebra_network::init"));
        assert_eq!(line.message, "oops: twice");
    }

    #[test]
    fn nested_spans_without_fields_are_joined_by_single_colons() {
        let line = stdout(
            "2026-10-23T18:35:02.047573Z  INFO sync:try_to_sync: zebrad::components::sync: starting sync, obtaining new tips state_tip=Some(Height(0))",
        );
        assert_eq!(line.spans.as_deref(), Some("sync:try_to_sync"));
        assert_eq!(line.target.as_deref(), Some("zebrad::components::sync"));
        assert_eq!(
            line.message,
            "starting sync, obtaining new tips state_tip=Some(Height(0))"
        );
    }

    #[test]
    fn a_span_with_fields_then_one_without_is_a_span_chain() {
        // Real zebrad 7.2 Mainnet output: `crawl` skips all its arguments, so it
        // prints without fields under `crawl_and_dial{...}`.
        let line = stdout(
            "2026-12-07T16:49:29.200662Z  INFO crawl_and_dial{new_peer_interval=61s}:crawl: zebra_network::peer_set::candidate_set::crawl: timeout waiting for peer service readiness or peer responses",
        );
        assert_eq!(
            line.spans.as_deref(),
            Some("crawl_and_dial{new_peer_interval=61s}:crawl")
        );
        assert_eq!(
            line.target.as_deref(),
            Some("zebra_network::peer_set::candidate_set::crawl")
        );
        assert_eq!(
            line.message,
            "timeout waiting for peer service readiness or peer responses"
        );
    }

    #[test]
    fn any_mix_of_spans_with_and_without_fields_is_a_span_chain() {
        for (raw, spans) in [
            (
                "2026-01-01T00:00:00Z  INFO {zebrad=\"ad6528b\" net=\"Regtest\"}:sync:try_to_sync: zebrad::components::sync: x: y",
                "{zebrad=\"ad6528b\" net=\"Regtest\"}:sync:try_to_sync",
            ),
            (
                "2026-01-01T00:00:00Z  INFO {peer=Out(\"v4redacted:8233\")}:msg_as_req{msg=\"inv\"}:inbound: zebrad::components::inbound: x: y",
                "{peer=Out(\"v4redacted:8233\")}:msg_as_req{msg=\"inv\"}:inbound",
            ),
            (
                "2026-01-01T00:00:00Z  WARN a{x=1}:b:c{y=\"p: q\"}:d: some::target: x: y",
                "a{x=1}:b:c{y=\"p: q\"}:d",
            ),
        ] {
            let line = stdout(raw);
            assert_eq!(line.spans.as_deref(), Some(spans), "{raw:?}");
            assert!(line.target.is_some_and(|t| t.contains("::")), "{raw:?}");
            assert_eq!(line.message, "x: y", "{raw:?}");
        }
    }

    #[test]
    fn a_span_chain_needs_a_module_path_after_it() {
        let raw = "2026-01-01T00:00:00Z  INFO crawl_and_dial{x=1}:crawl: just words";
        let line = stdout(raw);
        assert_eq!(line.spans, None);
        assert_eq!(line.target, None);
        assert_eq!(line.message, "crawl_and_dial{x=1}:crawl: just words");
    }

    #[test]
    fn a_bare_target_without_a_module_path_is_the_target() {
        let line = stdout("2026-01-01T00:00:00Z ERROR zebrad: error: something: failed");
        assert_eq!(line.spans, None);
        assert_eq!(line.target.as_deref(), Some("zebrad"));
        assert_eq!(line.message, "error: something: failed");
    }

    #[test]
    fn a_message_without_a_target_keeps_everything() {
        let line = stdout("2026-01-01T00:00:00Z  INFO just words, no target");
        assert_eq!(line.level, Some(LogLevel::Info));
        assert_eq!(line.target, None);
        assert_eq!(line.message, "just words, no target");
    }

    #[test]
    fn continuation_lines_are_unparsed() {
        for raw in [
            "version: 7.0.0-rc.0+192.gad6528b.modified",
            "",
            "   indented",
            "2026-10-23 not a timestamp",
        ] {
            let line = stdout(raw);
            assert_eq!(line.timestamp, None, "{raw:?}");
            assert_eq!(line.level, None, "{raw:?}");
            assert_eq!(line.message, raw, "{raw:?}");
        }
    }

    #[test]
    fn strips_windows_line_endings() {
        let line =
            stdout("2026-01-01T00:00:00Z  INFO zebrad::commands::start: stopping zebrad\r\n");
        assert_eq!(line.message, "stopping zebrad");
    }

    #[test]
    fn timestamps_need_a_valid_shape() {
        assert!(is_timestamp("2026-10-23T18:35:01.943882Z"));
        assert!(is_timestamp("2026-10-23T18:35:01Z"));
        assert!(!is_timestamp("2026-10-23T18:35:01"));
        assert!(!is_timestamp("2026-10-23T18:35:01.Z"));
        assert!(!is_timestamp("2026-10-23 18:35:01Z"));
        assert!(!is_timestamp("INFO"));
    }

    #[test]
    fn detects_stdout_events() {
        let mut detector = Detector::new(LogDialect::ZEBRAD);
        let cases = [
            (
                "2026-01-01T00:00:00Z  INFO sig{kind=SignalKind(2) name=\"SIGINT\"}: zebrad::signal: received SIGINT, starting shutdown",
                LogEvent::ShutdownRequested {
                    reason: "SIGINT".into(),
                },
            ),
            (
                "2026-01-01T00:00:00Z  WARN zebrad::components::sync::end_of_support: Your Zebra release is too old and it will stop running at block 123",
                LogEvent::EosWarn {
                    message: "Your Zebra release is too old and it will stop running at block 123"
                        .into(),
                },
            ),
        ];
        for (raw, expected) in cases {
            assert_eq!(detector.detect(&stdout(raw)), Some(expected), "{raw}");
        }
        // No line gates readiness.
        for raw in [
            "2026-01-01T00:00:00Z  INFO zebrad::commands::start: Starting zebrad",
            "2026-01-01T00:00:00Z  INFO zebra_rpc::server: Opened RPC endpoint at 127.0.0.1:45221",
        ] {
            assert_eq!(detector.detect(&stdout(raw)), None, "{raw}");
        }
    }

    #[test]
    fn a_panic_message_is_on_the_line_after_the_header() {
        let mut detector = Detector::new(LogDialect::ZEBRAD);
        let header = parse_line(
            1,
            LogStream::Stderr,
            "thread 'main' (210466) panicked at zebrad/src/components/metrics.rs:38:27:",
        );
        assert_eq!(detector.detect(&header), None);
        let message = parse_line(
            2,
            LogStream::Stderr,
            "Opening metrics endpoint listener 127.0.0.1:19999 failed: FailedToCreateHTTPListener(\"Address already in use (os error 98)\").",
        );
        assert!(matches!(
            detector.detect(&message),
            Some(LogEvent::PortInUse { .. })
        ));
        // The detector is back to normal afterwards.
        let other = parse_line(3, LogStream::Stderr, "stack backtrace:");
        assert_eq!(detector.detect(&other), None);
    }

    /// zebrad panics with the io::Error's `Debug` (P2P, health) or `Display`
    /// (metrics) text. On Windows neither says "already in use", and the
    /// `Debug` message is in the system's language.
    #[test]
    fn a_windows_address_in_use_panic_is_port_in_use() {
        let messages = [
            "Opening Zcash network protocol listener [::]:8233 failed: Os { code: 10048, kind: AddrInUse, message: \"Only one usage of each socket address (protocol/network address/port) is normally permitted.\" }. Hint: Check if another zebrad or zcashd process is running. Try changing the network listen_addr in the Zebra config.",
            "Opening health endpoint listener 127.0.0.1:8080 failed: Os { code: 10048, kind: AddrInUse, message: \"Only one usage of each socket address (protocol/network address/port) is normally permitted.\" }. Hint: Check if another zebrad is running, or change the health listen_addr in the config.",
            "Opening metrics endpoint listener 127.0.0.1:19999 failed: FailedToCreateHTTPListener(\"Only one usage of each socket address (protocol/network address/port) is normally permitted. (os error 10048)\"). Hint: Check if another zebrad is running, or change the metrics endpoint_addr in the config.",
            "Opening health endpoint listener 127.0.0.1:8080 failed: Os { code: 10048, kind: AddrInUse, message: \"Normalerweise darf jede Socketadresse (Protokoll, Netzwerkadresse oder Anschluss) nur jeweils einmal verwendet werden.\" }. Hint: Check if another zebrad is running, or change the health listen_addr in the config.",
        ];
        for text in messages {
            let mut detector = Detector::new(LogDialect::ZEBRAD);
            let header = parse_line(
                1,
                LogStream::Stderr,
                "thread 'tokio-rt-worker' (4242) panicked at zebrad\\src\\components\\health.rs:132:14:",
            );
            assert_eq!(detector.detect(&header), None);
            let event = detector.detect(&parse_line(2, LogStream::Stderr, text));
            assert!(
                matches!(event, Some(LogEvent::PortInUse { .. })),
                "{text}: {event:?}"
            );
            let cause = event.as_ref().and_then(classify_event);
            // 0xC0000409, the abort exit code of a Windows process.
            assert_eq!(
                classify_exit(Some(-1_073_740_791), cause),
                ExitClass::PortInUse
            );
        }
    }

    /// zebrad 7.1 says "is locked by another process" where 7.0 said "Database likely already
    /// open": that panic read as a crash, so the node was restarted into the same lock.
    #[test]
    fn zebrad_7_1_db_lock_text_is_db_locked() {
        let mut detector = Detector::new(LogDialect::ZEBRAD);
        let header = "thread 'main' (4242) panicked at zebra-state/src/service/finalized_state/disk_db.rs:1118:65:";
        assert_eq!(
            detector.detect(&parse_line(1, LogStream::Stderr, header)),
            None
        );
        let message = "Database \"/data/state/v27/mainnet\" is locked by another process. Hint: Check if another zebrad process is running. Error: IO error: While lock file: /data/state/v27/mainnet/LOCK: Resource temporarily unavailable";
        let event = detector.detect(&parse_line(2, LogStream::Stderr, message));
        assert!(
            matches!(event, Some(LogEvent::DbLocked { .. })),
            "{event:?}"
        );
    }

    /// Zakura 1.9.1 refuses some configurations after loading them: its checks of the loaded
    /// file print its fatal error line and exit 1, and its storage mode and verification
    /// limit checks end its start with the `shutting down` line. Both read as crashes, so a
    /// config save kept the refused file and the node was restarted into it.
    #[test]
    fn zakura_refusing_a_loaded_config_is_a_config_error() {
        let cases = [
            (
                parse_line(
                    1,
                    LogStream::Stderr,
                    "error: zakura fatal error: I/O operation failed: mining.miner_mesh requires the Zakura P2P v2 stack; set network.p2p_stack to \"zakura\" or \"dual\"",
                ),
                "mining.miner_mesh requires the Zakura P2P v2 stack",
            ),
            (
                stdout(
                    "2026-12-14T09:00:00.000000Z  WARN {zakurad=\"a42e3cc\" net=\"Main\"}: zakurad::components::tokio: shutting down Zakura due to an error error=invalid state storage configuration: invalid pruning configuration: tx_retention (5000) must be at least 10000 on Mainnet so pruning cannot delete data within the reorg/rollback window",
                ),
                "tx_retention (5000) must be at least 10000",
            ),
            (
                stdout(
                    "2026-12-14T09:00:00.000000Z  WARN {zakurad=\"a42e3cc\" net=\"Main\"}: zakurad::components::tokio: shutting down Zakura due to an error error=block verification concurrency limits total 120000, above the 100000 node allowance",
                ),
                "above the 100000 node allowance",
            ),
        ];
        for (line, reason) in cases {
            let event = Detector::new(LogDialect::ZAKURA)
                .detect(&line)
                .unwrap_or_else(|| panic!("no event for {line:?}"));
            assert_eq!(
                classify_event(&event),
                Some(ExitClass::ConfigError),
                "{event:?}"
            );
            assert!(format!("{event:?}").contains(reason), "{event:?}");
        }
        // zebrad also prints its fatal error line when a component fails to shut down, after it
        // ran: no class.
        let zebrad = parse_line(
            1,
            LogStream::Stderr,
            "error: zebrad fatal error: I/O operation failed: boom",
        );
        let event = Detector::new(LogDialect::ZEBRAD).detect(&zebrad);
        assert_eq!(event.as_ref().and_then(classify_event), None, "{event:?}");
    }

    #[test]
    fn only_deterministic_causes_classify_an_event() {
        let deterministic = [
            (LogEvent::ConfigError, ExitClass::ConfigError),
            (
                LogEvent::ConfigRefused {
                    message: "x".into(),
                },
                ExitClass::ConfigError,
            ),
            (
                LogEvent::EosHalt {
                    message: "x".into(),
                },
                ExitClass::EosHalt,
            ),
            (
                LogEvent::DbLocked {
                    message: "x".into(),
                },
                ExitClass::DbLocked,
            ),
            (
                LogEvent::DbOpenFailed {
                    message: "x".into(),
                },
                ExitClass::DbOpenFailed,
            ),
            (
                LogEvent::PortInUse {
                    message: "x".into(),
                },
                ExitClass::PortInUse,
            ),
        ];
        for (event, class) in deterministic {
            assert_eq!(classify_event(&event), Some(class), "{event:?}");
            assert!(class.is_deterministic());
        }
        for event in [
            LogEvent::FatalError {
                message: "x".into(),
            },
            LogEvent::Panic {
                message: "x".into(),
            },
            LogEvent::EosWarn {
                message: "x".into(),
            },
            LogEvent::ShutdownRequested {
                reason: "SIGTERM".into(),
            },
        ] {
            assert_eq!(classify_event(&event), None, "{event:?}");
        }
    }

    #[test]
    fn exit_classification_prefers_deterministic_causes() {
        assert_eq!(
            classify_exit(Some(1), Some(ExitClass::ConfigError)),
            ExitClass::ConfigError
        );
        assert_eq!(
            classify_exit(None, Some(ExitClass::DbLocked)),
            ExitClass::DbLocked
        );
        assert_eq!(
            classify_exit(Some(134), Some(ExitClass::DbLocked)),
            ExitClass::DbLocked
        );
        assert_eq!(classify_exit(Some(0), None), ExitClass::Clean);
        assert_eq!(classify_exit(Some(1), None), ExitClass::Crash);
        assert_eq!(classify_exit(None, None), ExitClass::Crash);
        assert!(!ExitClass::Crash.is_deterministic());
    }
}

//! The log page's data model: a capped, de-duplicated buffer of lines in `seq` order, markers
//! for dropped lines, and the level and text filters. Pure Rust, tested natively.

use std::{collections::VecDeque, time::SystemTime};

use launcher_types::{LogLevel, LogLine, LogStream};

/// What another page asks the Logs page to show. The Logs page takes the request and clears it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogRequest {
    /// A text filter: a problem picked from the verdict.
    Text(String),
    /// Problems only: the Dashboard's problems line.
    ProblemsOnly,
}

/// How many lines the UI keeps. The backend keeps more; this bounds the DOM.
pub const MAX_LINES: usize = 1000;

/// The most recent [`MAX_LINES`] lines, ordered by `seq` with no duplicates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogBuffer {
    lines: VecDeque<LogLine>,
}

impl LogBuffer {
    /// Adds a batch from the live stream or from `log_history`. Lines already present are
    /// ignored, so overlapping history and stream batches merge cleanly.
    pub fn merge(&mut self, batch: Vec<LogLine>) {
        let Some(first) = batch.first() else {
            return;
        };
        let after_newest = self
            .lines
            .back()
            .is_none_or(|newest| first.seq > newest.seq);
        let in_order = batch.windows(2).all(|pair| pair[0].seq < pair[1].seq);
        if after_newest && in_order {
            // The common case: a live batch that starts after everything kept.
            self.lines.extend(batch);
        } else {
            // History overlapping the live stream, or an unordered batch. The sort is stable
            // and the kept lines come first, so a kept line wins over a later copy.
            let mut all: Vec<LogLine> = self.lines.drain(..).chain(batch).collect();
            all.sort_by_key(|line| line.seq);
            all.dedup_by(|later, kept| {
                if later.seq != kept.seq {
                    return false;
                }
                // A real line from `log_history` replaces the gap marker that took its seq.
                if kept.is_gap_marker() && !later.is_gap_marker() {
                    std::mem::swap(later, kept);
                }
                true
            });
            self.lines.extend(all);
        }
        let excess = self.lines.len().saturating_sub(MAX_LINES);
        self.lines.drain(..excess);
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// The `tracing` targets in the buffer with their line counts, most frequent first (ties
    /// by name), at most `limit`.
    pub fn targets_by_count(&self, limit: usize) -> Vec<(String, usize)> {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for target in self.lines.iter().filter_map(|line| line.target.as_deref()) {
            match counts.iter_mut().find(|(name, _)| name == target) {
                Some((_, count)) => *count += 1,
                None => counts.push((target.to_owned(), 1)),
            }
        }
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counts.truncate(limit);
        counts
    }

    /// How many lines [`LogBuffer::entries`] shows for `filter`, gaps not counted.
    pub fn count(&self, filter: &LogFilter) -> usize {
        let mut shown = Shown::new(filter);
        self.lines
            .iter()
            .filter(|line| !line.is_gap_marker())
            .filter(|line| shown.line(line))
            .count()
    }

    /// The lines that pass `filter`, with a [`LogEntry::Gap`] wherever `seq` jumps between two
    /// buffered lines or the backend sent a gap marker ([`LogLine::is_gap_marker`]).
    pub fn entries(&self, filter: &LogFilter) -> Vec<LogEntry> {
        let mut shown = Shown::new(filter);
        let mut entries = Vec::new();
        let mut previous_seq: Option<u64> = None;
        for line in &self.lines {
            if line.is_gap_marker() {
                // The marker takes the seq of the last dropped line, so it and any jump in
                // `seq` before it are one gap, counted from the seqs rather than from
                // `dropped`: `log_history` may have filled some of the lines in since. A
                // marker with nothing before it says nothing.
                if let Some(previous) = previous_seq {
                    entries.push(LogEntry::Gap {
                        before_seq: line.seq,
                        dropped: line.seq - previous,
                    });
                }
                previous_seq = Some(line.seq);
                continue;
            }
            if let Some(previous) = previous_seq
                && line.seq > previous + 1
            {
                entries.push(LogEntry::Gap {
                    before_seq: line.seq,
                    dropped: line.seq - previous - 1,
                });
            }
            previous_seq = Some(line.seq);

            if shown.line(line) {
                entries.push(LogEntry::Line(line.clone()));
            }
        }
        entries
    }
}

/// Where `log_history` starts to fill the gaps the markers in a streamed `batch` stand for: the
/// seq of the first line the earliest one stands for (a marker takes the seq of the last of its
/// `dropped` lines). `None` without a marker. One call from there brings every line the backend
/// still keeps, for all of the batch's markers.
pub fn gap_start(batch: &[LogLine]) -> Option<u64> {
    batch
        .iter()
        .filter_map(|line| {
            let dropped = line.dropped?;
            Some(line.seq.saturating_add(1).saturating_sub(dropped))
        })
        .min()
}

/// Which lines pass a filter, asked line by line in `seq` order.
struct Shown<'a> {
    filter: &'a LogFilter,
    needle: String,
    // Continuation lines (no level) follow the visibility of the line they continue.
    parent_visible: bool,
}

impl<'a> Shown<'a> {
    fn new(filter: &'a LogFilter) -> Self {
        Self {
            filter,
            needle: filter.text.trim().to_lowercase(),
            parent_visible: true,
        }
    }

    fn line(&mut self, line: &LogLine) -> bool {
        let filter = self.filter;
        let shown = match (line.stream, line.level) {
            // stderr and launcher lines are always worth seeing, whatever their level or
            // target.
            (LogStream::Stderr | LogStream::Launcher, _) => true,
            (LogStream::Stdout, Some(level)) => {
                let level_ok = filter.min_level.is_none_or(|min| level >= min);
                let target_ok = filter
                    .target
                    .as_deref()
                    .is_none_or(|wanted| line.target.as_deref() == Some(wanted));
                self.parent_visible = level_ok && target_ok;
                self.parent_visible
            }
            (LogStream::Stdout, None) => self.parent_visible,
        };
        shown && (self.needle.is_empty() || matches_text(line, &self.needle))
    }
}

/// What the log page shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogFilter {
    /// Hide zebrad's leveled lines below this level. `None` shows everything. stderr and
    /// launcher lines stay visible whatever their level.
    pub min_level: Option<LogLevel>,
    /// Show only lines containing this text, ignoring case. Empty shows everything.
    pub text: String,
    /// Show only lines from this `tracing` target (and their continuation lines). `None` shows
    /// every target. stderr and launcher lines stay visible whatever their target.
    pub target: Option<String>,
}

/// `text` cut into pieces that alternate between non-matches and case-insensitive matches of
/// `needle` (trimmed, as the filter uses it); the flag is true for a match. Pieces never split
/// a character, so a needle whose lower-case form straddles an expanding character (such as
/// `İ`) simply does not match there. An empty needle gives the whole text as one non-match.
pub fn split_matches(text: &str, needle: &str) -> Vec<(String, bool)> {
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() || text.is_empty() {
        return vec![(text.to_owned(), false)];
    }
    // The lower-cased text, with the offset of every original character in it.
    let mut lower = String::with_capacity(text.len());
    let mut boundaries: Vec<(usize, usize)> = Vec::with_capacity(text.len() + 1);
    for (offset, ch) in text.char_indices() {
        boundaries.push((lower.len(), offset));
        lower.extend(ch.to_lowercase());
    }
    boundaries.push((lower.len(), text.len()));
    let original_offset = |lower_offset: usize| {
        boundaries
            .binary_search_by_key(&lower_offset, |(l, _)| *l)
            .ok()
            .map(|index| boundaries[index].1)
    };

    let mut pieces = Vec::new();
    let mut emitted = 0;
    let mut search_from = 0;
    while let Some(found) = lower[search_from..].find(&needle) {
        let start = search_from + found;
        let end = start + needle.len();
        match (original_offset(start), original_offset(end)) {
            (Some(from), Some(to)) => {
                if from > emitted {
                    pieces.push((text[emitted..from].to_owned(), false));
                }
                pieces.push((text[from..to].to_owned(), true));
                emitted = to;
                search_from = end;
            }
            _ => {
                // The match straddles an expanded character: skip past this position.
                search_from = start + lower[start..].chars().next().map_or(1, char::len_utf8);
            }
        }
        if search_from >= lower.len() {
            break;
        }
    }
    if emitted < text.len() {
        pieces.push((text[emitted..].to_owned(), false));
    }
    pieces
}

/// One row of the log view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogEntry {
    Line(LogLine),
    /// `dropped` lines are missing before the line with `before_seq`.
    Gap {
        before_seq: u64,
        dropped: u64,
    },
}

impl LogEntry {
    /// A key that is unique within one [`LogBuffer::entries`] result and stable across updates.
    pub fn key(&self) -> u64 {
        match self {
            LogEntry::Line(line) => line.seq.saturating_mul(2),
            LogEntry::Gap { before_seq, .. } => before_seq.saturating_mul(2).saturating_sub(1),
        }
    }
}

fn matches_text(line: &LogLine, needle_lowercase: &str) -> bool {
    [
        Some(line.message.as_str()),
        line.target.as_deref(),
        line.spans.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|field| field.to_lowercase().contains(needle_lowercase))
}

/// The line roughly as zebrad printed it, for copying.
pub fn line_text(line: &LogLine) -> String {
    let mut text = String::new();
    if let Some(timestamp) = &line.timestamp {
        text.push_str(timestamp);
        text.push(' ');
    }
    if let Some(level) = line.level {
        text.push_str(&format!("{:>5} ", level.as_str()));
    }
    if let Some(spans) = &line.spans {
        text.push_str(spans);
        text.push_str(": ");
    }
    if let Some(target) = &line.target {
        text.push_str(target);
        text.push_str(": ");
    }
    text.push_str(&line.message);
    text
}

/// The text of the visible entries, one per line, for the "Copy visible" button.
pub fn entries_text(entries: &[LogEntry]) -> String {
    entries
        .iter()
        .map(|entry| match entry {
            LogEntry::Line(line) => line_text(line),
            LogEntry::Gap { dropped, .. } => format!("… {dropped} lines dropped"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The time of day of an RFC 3339 timestamp, to millisecond precision:
/// `2026-10-23T18:35:01.937583Z` becomes `18:35:01.937`. Other text is returned unchanged.
pub fn time_of_day(timestamp: &str) -> &str {
    let Some((_, time)) = timestamp.split_once('T') else {
        return timestamp;
    };
    let time = time.trim_end_matches('Z');
    let Some(dot) = time.find('.') else {
        return time;
    };
    // The dot and three characters after it, counted in characters so that a non-ASCII
    // timestamp cannot split a code point.
    let end = time[dot..]
        .char_indices()
        .nth(4)
        .map_or(time.len(), |(offset, _)| dot + offset);
    &time[..end]
}

/// The Logs list's time cell: the time of day of a line's RFC 3339 UTC timestamp in the zone
/// `tz_offset_min_at` gives for its instant (minutes behind UTC, the
/// `Date.getTimezoneOffset()` convention), with the fraction cut as [`time_of_day`] cuts it.
/// At UTC-5, `2026-10-23T18:35:01.937583Z` is `13:35:01.937`, the clock time the analysis
/// panel beside the list gives the same instant. Text that is not such a timestamp is shown
/// as [`time_of_day`] cuts it.
pub fn log_time(timestamp: &str, tz_offset_min_at: impl Fn(SystemTime) -> i32) -> String {
    let clock = time_of_day(timestamp);
    let Some(at) = crate::insights::fields::parse_timestamp(timestamp) else {
        return clock.to_owned();
    };
    // Zones are whole minutes, so the fraction is the same in every zone.
    let fraction = clock.find('.').map_or("", |dot| &clock[dot..]);
    format!(
        "{}{fraction}",
        crate::charts::hhmmss(at, tz_offset_min_at(at))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(seq: u64, level: Option<LogLevel>, message: &str) -> LogLine {
        LogLine {
            seq,
            stream: LogStream::Stdout,
            timestamp: level.map(|_| "2026-10-23T18:35:01.937583Z".into()),
            level,
            spans: None,
            target: level.map(|_| "zebrad::commands::start".into()),
            message: message.into(),
            dropped: None,
            event: None,
        }
    }

    /// A launcher note as the supervisor writes it: stamped, at INFO, from its own target.
    fn note(seq: u64, message: &str) -> LogLine {
        LogLine {
            stream: LogStream::Launcher,
            target: Some("launcher_core::supervisor".into()),
            ..line(seq, Some(LogLevel::Info), message)
        }
    }

    fn seqs(buffer: &LogBuffer) -> Vec<u64> {
        buffer.lines.iter().map(|line| line.seq).collect()
    }

    #[test]
    fn merge_appends_dedups_and_sorts() {
        let mut buffer = LogBuffer::default();
        buffer.merge(vec![line(5, None, "e"), line(6, None, "f")]);
        // History overlapping and preceding the live stream.
        buffer.merge((2..=6).map(|seq| line(seq, None, "h")).collect());
        assert_eq!(seqs(&buffer), [2, 3, 4, 5, 6]);
        // The live line wins over the history copy of the same seq.
        assert_eq!(buffer.lines[3].message, "e");
        buffer.merge(vec![line(9, None, "i")]);
        assert_eq!(seqs(&buffer), [2, 3, 4, 5, 6, 9]);
    }

    #[test]
    fn merge_ignores_an_empty_batch() {
        let mut buffer = LogBuffer::default();
        buffer.merge(Vec::new());
        assert!(buffer.is_empty());
        buffer.merge(vec![line(3, None, "c")]);
        let before = buffer.clone();
        buffer.merge(Vec::new());
        assert_eq!(buffer, before);
    }

    #[test]
    fn merge_appends_a_batch_after_the_newest_line() {
        let mut buffer = LogBuffer::default();
        buffer.merge(vec![line(1, None, "a"), line(2, None, "b")]);
        // A jump in seq is kept as is: it is a gap, not an overlap.
        buffer.merge(vec![line(7, None, "g"), line(8, None, "h")]);
        assert_eq!(seqs(&buffer), [1, 2, 7, 8]);
        assert_eq!(buffer.lines[2].message, "g");
    }

    #[test]
    fn merge_sorts_an_unordered_batch() {
        let mut buffer = LogBuffer::default();
        buffer.merge(vec![line(1, None, "a")]);
        buffer.merge(vec![
            line(4, None, "d"),
            line(3, None, "c"),
            line(4, None, "x"),
        ]);
        assert_eq!(seqs(&buffer), [1, 3, 4]);
        assert_eq!(buffer.lines[2].message, "d");
        // A batch entirely older than the kept lines is sorted in front of them.
        buffer.merge(vec![line(0, None, "z")]);
        assert_eq!(seqs(&buffer), [0, 1, 3, 4]);
    }

    #[test]
    fn merge_caps_the_buffer() {
        let mut buffer = LogBuffer::default();
        for start in (0..1500).step_by(100) {
            buffer.merge(
                (start..start + 100)
                    .map(|seq| line(seq, None, "x"))
                    .collect(),
            );
        }
        assert_eq!(buffer.len(), MAX_LINES);
        assert_eq!(buffer.lines.front().map(|line| line.seq), Some(500));
    }

    #[test]
    fn entries_mark_gaps_with_unique_keys() {
        let mut buffer = LogBuffer::default();
        buffer.merge(vec![line(10, None, "a"), line(11, None, "b")]);
        buffer.merge(vec![line(15, None, "c")]);
        let entries = buffer.entries(&LogFilter::default());
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries[2],
            LogEntry::Gap {
                before_seq: 15,
                dropped: 3
            }
        );
        let mut keys: Vec<u64> = entries.iter().map(LogEntry::key).collect();
        keys.dedup();
        assert_eq!(keys.len(), 4);
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
    }

    fn gap_marker(seq: u64, dropped: u64) -> LogLine {
        LogLine::gap_marker(dropped, seq)
    }

    #[test]
    fn a_gap_marker_and_the_jump_before_it_are_one_gap() {
        // What the bridge sends after lagging by 3: lines 2, 3 and 4 are lost and the marker
        // takes seq 4.
        let mut buffer = LogBuffer::default();
        buffer.merge(vec![line(0, None, "a"), line(1, None, "b")]);
        buffer.merge(vec![gap_marker(4, 3), line(5, None, "f")]);
        let entries = buffer.entries(&LogFilter::default());
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries[2],
            LogEntry::Gap {
                before_seq: 4,
                dropped: 3
            }
        );
        assert!(matches!(&entries[3], LogEntry::Line(line) if line.seq == 5));

        // log_history fills in 3 and 4: the real line 4 replaces the marker and one line is
        // still missing.
        buffer.merge(vec![line(3, None, "d"), line(4, None, "e")]);
        assert_eq!(seqs(&buffer), [0, 1, 3, 4, 5]);
        assert_eq!(buffer.lines[3].message, "e");
        let entries = buffer.entries(&LogFilter::default());
        assert_eq!(
            entries[2],
            LogEntry::Gap {
                before_seq: 3,
                dropped: 1
            }
        );
        assert_eq!(entries.len(), 6);
    }

    #[test]
    fn a_launcher_note_with_the_marker_text_is_not_a_gap() {
        // Only the typed field marks a gap: the note below reads like a marker but is a real
        // line, so it shows as one and the jump before it is a separate gap.
        let mut buffer = LogBuffer::default();
        buffer.merge(vec![
            line(0, None, "a"),
            line(1, None, "b"),
            note(4, "7 lines dropped"),
        ]);
        let entries = buffer.entries(&LogFilter::default());
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries[2],
            LogEntry::Gap {
                before_seq: 4,
                dropped: 2
            }
        );
        assert!(matches!(&entries[3], LogEntry::Line(line) if line.seq == 4));
    }

    #[test]
    fn level_filter_hides_continuations_of_hidden_lines() {
        let mut buffer = LogBuffer::default();
        let mut stderr = line(4, None, "panicked");
        stderr.stream = LogStream::Stderr;
        buffer.merge(vec![
            line(0, Some(LogLevel::Info), "Diagnostic metadata:"),
            line(1, None, "version: 7.0.0"),
            line(2, Some(LogLevel::Warn), "careful"),
            line(3, None, "more detail"),
            stderr,
        ]);
        let filter = LogFilter {
            min_level: Some(LogLevel::Warn),
            ..LogFilter::default()
        };
        let shown: Vec<u64> = buffer
            .entries(&filter)
            .iter()
            .map(|entry| match entry {
                LogEntry::Line(line) => line.seq,
                LogEntry::Gap { .. } => u64::MAX,
            })
            .collect();
        assert_eq!(shown, [2, 3, 4]);
    }

    #[test]
    fn text_filter_ignores_case_and_searches_target() {
        let mut buffer = LogBuffer::default();
        buffer.merge(vec![
            line(0, Some(LogLevel::Info), "Starting zebrad"),
            line(1, Some(LogLevel::Info), "opening database"),
        ]);
        let filter = |text: &str| LogFilter {
            text: text.into(),
            ..LogFilter::default()
        };
        assert_eq!(buffer.entries(&filter("STARTING")).len(), 1);
        assert_eq!(buffer.entries(&filter("commands::start")).len(), 2);
        assert_eq!(buffer.entries(&filter("nothing")).len(), 0);
    }

    fn shown_seqs(buffer: &LogBuffer, filter: &LogFilter) -> Vec<u64> {
        buffer
            .entries(filter)
            .iter()
            .filter_map(|entry| match entry {
                LogEntry::Line(line) => Some(line.seq),
                LogEntry::Gap { .. } => None,
            })
            .collect()
    }

    #[test]
    fn target_filter_keeps_continuations_stderr_and_launcher_lines() {
        let mut buffer = LogBuffer::default();
        let mut network = line(2, Some(LogLevel::Info), "connecting to peers");
        network.target = Some("zebra_network::peer_set::initialize".into());
        let mut stderr = line(4, None, "panicked");
        stderr.stream = LogStream::Stderr;
        buffer.merge(vec![
            line(0, Some(LogLevel::Info), "Diagnostic metadata:"),
            line(1, None, "version: 7.0.0"),
            network,
            line(3, Some(LogLevel::Warn), "careful"),
            stderr,
            note(5, "zebrad exited with code 0"),
        ]);
        let filter = LogFilter {
            target: Some("zebrad::commands::start".into()),
            ..LogFilter::default()
        };
        assert_eq!(shown_seqs(&buffer, &filter), [0, 1, 3, 4, 5]);
        // The launcher's INFO note stays under a WARN filter for another target.
        let filter = LogFilter {
            target: Some("zebra_network::peer_set::initialize".into()),
            min_level: Some(LogLevel::Warn),
            ..LogFilter::default()
        };
        assert_eq!(
            shown_seqs(&buffer, &filter),
            [4, 5],
            "level and target both apply"
        );
        assert_eq!(
            buffer.targets_by_count(10),
            [
                ("zebrad::commands::start".to_owned(), 2),
                ("launcher_core::supervisor".to_owned(), 1),
                ("zebra_network::peer_set::initialize".to_owned(), 1),
            ]
        );
        assert_eq!(buffer.targets_by_count(1).len(), 1);
    }

    #[test]
    fn split_matches_is_case_insensitive_and_char_safe() {
        let joined =
            |pieces: &[(String, bool)]| pieces.iter().map(|(p, _)| p.as_str()).collect::<String>();
        let pieces = split_matches("Starting zebrad: start", "START");
        assert_eq!(
            pieces,
            [
                ("Start".to_owned(), true),
                ("ing zebrad: ".to_owned(), false),
                ("start".to_owned(), true),
            ]
        );
        assert_eq!(split_matches("abc", ""), [("abc".to_owned(), false)]);
        assert_eq!(split_matches("abc", "   "), [("abc".to_owned(), false)]);
        assert_eq!(split_matches("", "x"), [(String::new(), false)]);
        assert_eq!(split_matches("abc", "zzz"), [("abc".to_owned(), false)]);
        assert_eq!(split_matches("aaa", "a").len(), 3);
        assert_eq!(
            split_matches("aaaa", "aa"),
            [("aa".to_owned(), true), ("aa".to_owned(), true)]
        );
        // The filter trims the needle, as `entries` does.
        assert_eq!(
            split_matches("a b", " b "),
            [("a ".to_owned(), false), ("b".to_owned(), true)]
        );
        // Non-ASCII text and needles, matched by lower-case form.
        let pieces = split_matches("Höhe HÖHE höhe", "höhe");
        assert_eq!(pieces.iter().filter(|(_, hit)| *hit).count(), 3);
        assert_eq!(joined(&pieces), "Höhe HÖHE höhe");
        // `İ` lower-cases to two code points: no match splits a character, and the text
        // round-trips whatever happens.
        let text = "İstanbul ii İ";
        for needle in ["i", "i̇", "İ", "stan", "l i"] {
            let pieces = split_matches(text, needle);
            assert_eq!(joined(&pieces), text, "{needle}");
            for (piece, _) in &pieces {
                assert!(text.contains(piece.as_str()), "{needle}: {piece}");
            }
        }
        assert_eq!(
            split_matches("日本語のログ", "のロ"),
            [
                ("日本語".to_owned(), false),
                ("のロ".to_owned(), true),
                ("グ".to_owned(), false)
            ]
        );
    }

    #[test]
    fn line_text_and_time_of_day() {
        let line = line(0, Some(LogLevel::Info), "Starting zebrad");
        assert_eq!(
            line_text(&line),
            "2026-10-23T18:35:01.937583Z  INFO zebrad::commands::start: Starting zebrad"
        );
        assert_eq!(time_of_day("2026-10-23T18:35:01.937583Z"), "18:35:01.937");
        assert_eq!(time_of_day("2026-10-23T18:35:01Z"), "18:35:01");
        assert_eq!(time_of_day("garbage"), "garbage");
        assert_eq!(time_of_day("2026-10-23T18:35:01.9Z"), "18:35:01.9");
        // Multi-byte characters right after the dot must not panic.
        assert_eq!(time_of_day("xT01.éèêëZ"), "01.éèê");
        assert_eq!(time_of_day("T.€"), ".€");
        assert_eq!(time_of_day("日本T時.間"), "時.間");
    }

    /// The list's time is in the zone the analysis panel beside it uses: one event, one clock
    /// time on the page.
    #[test]
    fn log_time_is_in_the_zone_the_analysis_panel_uses() {
        let ts = "2026-10-23T18:35:01.937583Z";
        // UTC-5 (`Date.getTimezoneOffset()` is 300): Recent problems reads 13:35:01.
        assert_eq!(log_time(ts, |_| 300), "13:35:01.937");
        let at = crate::insights::fields::parse_timestamp(ts).expect("test timestamp");
        assert_eq!(
            log_time(ts, |_| 300)[..8],
            crate::charts::hhmmss(at, 300),
            "the same clock time as Recent problems' local_hhmmss"
        );
        // The offset is the one in force at the line's own instant.
        assert_eq!(
            log_time(ts, |time| if time == at { 300 } else { 0 }),
            "13:35:01.937"
        );
        assert_eq!(log_time(ts, |_| 0), "18:35:01.937");
        // East of UTC, past midnight, and a half-hour zone.
        assert_eq!(log_time(ts, |_| -540), "03:35:01.937");
        assert_eq!(log_time(ts, |_| -330), "00:05:01.937");
        // The fraction as printed, cut to milliseconds.
        assert_eq!(log_time("2026-10-23T18:35:01Z", |_| 300), "13:35:01");
        assert_eq!(log_time("2026-10-23T18:35:01.9Z", |_| 300), "13:35:01.9");
        // Not a timestamp: shown as time_of_day cuts it.
        assert_eq!(log_time("garbage", |_| 300), "garbage");
    }
}

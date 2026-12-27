//! The log viewer: zebrad's output with level colours, filters, follow-at-bottom and copy,
//! and the analysis panel built from [`crate::insights::Insights`], closed until it is opened
//! and remembered per browser ([`ANALYSIS_OPEN`]).

use launcher_types::{LogLevel, LogLine, LogStream, NodeKind};
use leptos::{html, prelude::*, task::spawn_local};

use crate::{
    app::{AppState, Tab},
    charts::tz_offset_min_at,
    clipboard::copy_to_clipboard,
    components::{
        log_insights::{LogInsightsPanel, problems_text},
        outcome_note::OutcomeNote,
        transient::Transient,
    },
    format::named,
    log_view::{LogBuffer, LogEntry, LogFilter, LogRequest, entries_text, log_time, split_matches},
};

/// The `localStorage` key that keeps the analysis panel open in this browser.
const ANALYSIS_OPEN: &str = "zeal.logs.analysis";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// Whether this browser left the analysis panel open; closed by default.
fn analysis_remembered() -> bool {
    storage()
        .and_then(|storage| storage.get_item(ANALYSIS_OPEN).ok().flatten())
        .is_some_and(|value| value == "1")
}

/// Keeps the panel's state for this browser. A failure (storage disabled or full) is ignored:
/// the panel still opens or closes on this page.
fn remember_analysis(open: bool) {
    if let Some(storage) = storage() {
        let _ = storage.set_item(ANALYSIS_OPEN, if open { "1" } else { "0" });
    }
}

/// The analysis button's label: `Analysis · 3 problems`, or `Analysis` while the log has none.
fn analysis_label(problems: usize) -> String {
    match problems_text(problems) {
        Some(problems) => format!("Analysis · {problems}"),
        None => "Analysis".to_owned(),
    }
}

/// The list's empty state, before the node's first line.
fn waiting_text(kind: NodeKind) -> String {
    named("Waiting for zebrad output…", kind)
}

/// How close to the bottom, in pixels, still counts as "at the bottom".
const BOTTOM_SLACK: i32 = 8;

/// How many targets the target filter offers.
const TARGET_CHOICES: usize = 25;

const LEVEL_CHOICES: [(&str, &str, Option<LogLevel>); 6] = [
    ("all", "All levels", None),
    ("trace", "TRACE and above", Some(LogLevel::Trace)),
    ("debug", "DEBUG and above", Some(LogLevel::Debug)),
    ("info", "INFO and above", Some(LogLevel::Info)),
    ("warn", "WARN and above", Some(LogLevel::Warn)),
    ("error", "ERROR only", Some(LogLevel::Error)),
];

fn level_key(level: Option<LogLevel>) -> &'static str {
    LEVEL_CHOICES
        .iter()
        .find(|(_, _, choice)| *choice == level)
        .map_or("all", |(key, _, _)| key)
}

/// The level filter once a problem is picked. Problems are WARN, ERROR or stderr lines, and
/// stderr lines pass every level, so only "ERROR only" can hide a picked problem and is
/// dropped; "Problems only" and wider filters stay.
fn level_after_pick(min_level: Option<LogLevel>) -> Option<LogLevel> {
    min_level.filter(|level| *level <= LogLevel::Warn)
}

/// The count in a level option: the lines the list shows once that level is picked, the
/// other filters as they are. Counted in the buffer, not over the session, which has logged
/// more lines than the buffer keeps.
fn level_count(logs: &LogBuffer, filter: &LogFilter, level: Option<LogLevel>) -> usize {
    logs.count(&LogFilter {
        min_level: level,
        ..filter.clone()
    })
}

fn level_class(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Trace => "lvl lvl-trace",
        LogLevel::Debug => "lvl lvl-debug",
        LogLevel::Info => "lvl lvl-info",
        LogLevel::Warn => "lvl lvl-warn",
        LogLevel::Error => "lvl lvl-error",
    }
}

fn row_class(line: &LogLine) -> &'static str {
    match line.stream {
        LogStream::Stdout => "log-row",
        LogStream::Stderr => "log-row log-stderr",
        LogStream::Launcher => "log-row log-launcher",
    }
}

/// How many lines the list shows, and how many its gaps stand for: lines the window was not
/// sent, or a gap fill no longer found (`log_history` places the lines it finds in the buffer,
/// and the gaps shrink).
fn shown_and_dropped(entries: &[LogEntry]) -> (usize, u64) {
    entries
        .iter()
        .fold((0, 0), |(shown, dropped), entry| match entry {
            LogEntry::Line(_) => (shown + 1, dropped),
            LogEntry::Gap { dropped: gap, .. } => (shown, dropped.saturating_add(*gap)),
        })
}

/// The message with the current text filter's matches wrapped in `<mark>`.
fn message_view(message: String, text: RwSignal<String>) -> impl IntoView {
    move || {
        let needle = text.get();
        split_matches(&message, &needle)
            .into_iter()
            .map(|(piece, hit)| {
                if hit {
                    view! { <mark>{piece}</mark> }.into_any()
                } else {
                    piece.into_any()
                }
            })
            .collect_view()
    }
}

fn entry_view(entry: LogEntry, text: RwSignal<String>) -> AnyView {
    match entry {
        LogEntry::Gap { dropped, .. } => view! {
            <div class="log-row log-gap">{format!("… {dropped} lines dropped")}</div>
        }
        .into_any(),
        LogEntry::Line(line) => {
            let class = row_class(&line);
            let time = line
                .timestamp
                .as_deref()
                .map(|ts| log_time(ts, tz_offset_min_at));
            let level = line.level.map(|level| {
                view! { <span class=level_class(level)>{level.as_str()}</span> }
            });
            let origin = match (&line.spans, &line.target) {
                (Some(spans), Some(target)) => Some(format!("{spans}: {target}:")),
                (None, Some(target)) => Some(format!("{target}:")),
                (Some(spans), None) => Some(format!("{spans}:")),
                (None, None) => None,
            };
            view! {
                <div class=class>
                    <span class="ts" title=line.timestamp>{time}</span>
                    {level}
                    {origin.map(|origin| view! { <span class="target">{origin}</span> })}
                    <span class="msg">{message_view(line.message, text)}</span>
                </div>
            }
            .into_any()
        }
    }
}

#[component]
pub fn Logs() -> impl IntoView {
    let state = AppState::get();
    let min_level = RwSignal::new(None::<LogLevel>);
    let target = RwSignal::new(None::<String>);
    let text = RwSignal::new(String::new());
    let following = RwSignal::new(true);
    let analysis_open = RwSignal::new(analysis_remembered());
    let problem_count = Memo::new(move |_| {
        state
            .node()
            .insights
            .with(|insights| insights.problem_count())
    });
    let nowrap = RwSignal::new(false);
    let copy_note = Transient::<Result<String, String>>::new();
    let scroller = NodeRef::<html::Div>::new();

    let entries = Memo::new(move |_| {
        let filter = LogFilter {
            min_level: min_level.get(),
            text: text.get(),
            target: target.get(),
        };
        state.node().logs.with(|logs| logs.entries(&filter))
    });
    // The targets on offer: the most frequent in the buffer, plus the chosen one so the
    // select never shows a target that is not in its list.
    let targets = Memo::new(move |_| {
        let mut targets: Vec<String> = state.node().logs.with(|logs| {
            logs.targets_by_count(TARGET_CHOICES)
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        });
        if let Some(chosen) = target.get()
            && !targets.contains(&chosen)
        {
            targets.push(chosen);
        }
        targets
    });
    let problems_only = Memo::new(move |_| min_level.get() == Some(LogLevel::Warn));
    let option_count = move |level: Option<LogLevel>| {
        let filter = LogFilter {
            min_level: None,
            text: text.get(),
            target: target.get(),
        };
        state
            .node()
            .logs
            .with(|logs| level_count(logs, &filter, level))
    };

    // A frame asked for may come after the page went (it is mounted only while shown, M3 §2.7,
    // and a hidden window holds its frames back), and `scroller` with it.
    let scroll_to_bottom = move || {
        if let Some(element) = scroller.try_get_untracked().flatten() {
            element.set_scroll_top(element.scroll_height());
        }
    };

    // After new lines render, or when the page is shown again, keep the newest line in view
    // unless the user has scrolled up.
    Effect::new(move |_| {
        entries.track();
        let visible = state.tab.get() == Tab::Logs;
        if visible && following.get_untracked() {
            request_animation_frame(scroll_to_bottom);
        }
    });

    let on_scroll = move |_| {
        if let Some(element) = scroller.get_untracked() {
            let at_bottom = element.scroll_top() + element.client_height()
                >= element.scroll_height() - BOTTOM_SLACK;
            if following.get_untracked() != at_bottom {
                following.set(at_bottom);
            }
        }
    };

    let jump_to_latest = move |_| {
        following.set(true);
        scroll_to_bottom();
    };

    let copy_visible = move |_| {
        let entries = entries.get_untracked();
        let count = entries.len();
        let text = entries_text(&entries);
        spawn_local(async move {
            copy_note.report(match copy_to_clipboard(&text).await {
                Ok(()) => Ok(format!("Copied {count} lines")),
                Err(error) => Err(format!("Copy failed: {error}")),
            });
        });
    };

    // The picked lines must be visible: a level or target filter that would hide them goes.
    let apply_pick = move |filter: String| {
        let level = min_level.get_untracked();
        let kept = level_after_pick(level);
        if kept != level {
            min_level.set(kept);
        }
        if target.get_untracked().is_some() {
            target.set(None);
        }
        text.set(filter);
    };
    let on_pick = Callback::new(apply_pick);
    // A request from another page: a problem's filter, or Problems only. Taken once applied.
    Effect::new(move |_| {
        let Some(request) = state.log_request.get() else {
            return;
        };
        match request {
            LogRequest::Text(filter) => apply_pick(filter),
            LogRequest::ProblemsOnly => {
                text.set(String::new());
                target.set(None);
                min_level.set(Some(LogLevel::Warn));
            }
        }
        state
            .log_request
            .update_untracked(|request| *request = None);
    });

    view! {
        <div class="toolbar logs-toolbar">
            <button
                class="logs-analysis-toggle"
                aria-expanded=move || analysis_open.get().to_string()
                aria-controls="logs-analysis"
                on:click=move |_| {
                    let open = !analysis_open.get_untracked();
                    analysis_open.set(open);
                    remember_analysis(open);
                }
            >
                {move || analysis_label(problem_count.get())}
            </button>
            <select
                aria-label="Minimum level"
                prop:value=move || level_key(min_level.get())
                on:change=move |event| {
                    let value = event_target_value(&event);
                    let level = LEVEL_CHOICES
                        .iter()
                        .find(|(key, _, _)| *key == value)
                        .and_then(|(_, _, level)| *level);
                    min_level.set(level);
                }
            >
                {LEVEL_CHOICES
                    .iter()
                    .map(|(key, label, level)| {
                        let level = *level;
                        view! {
                            <option value=*key>
                                {move || format!("{label} ({})", option_count(level))}
                            </option>
                        }
                    })
                    .collect_view()}
            </select>
            <select
                aria-label="Target"
                class="logs-target"
                prop:value=move || target.get().unwrap_or_default()
                on:change=move |event| {
                    let value = event_target_value(&event);
                    target.set((!value.is_empty()).then_some(value));
                }
            >
                <option value="">"All targets"</option>
                <For
                    each=move || targets.get()
                    key=|name| name.clone()
                    children=|name| {
                        let value = name.clone();
                        view! { <option value=value>{name}</option> }
                    }
                />
            </select>
            <input
                type="search"
                placeholder="Filter text"
                aria-label="Filter text"
                prop:value=move || text.get()
                on:input=move |event| text.set(event_target_value(&event))
            />
            <button
                aria-pressed=move || problems_only.get().to_string()
                on:click=move |_| {
                    min_level.set(if problems_only.get_untracked() {
                        None
                    } else {
                        Some(LogLevel::Warn)
                    });
                }
            >
                "Problems only"
            </button>
            <button
                aria-pressed=move || (!nowrap.get()).to_string()
                on:click=move |_| nowrap.update(|nowrap| *nowrap = !*nowrap)
            >
                "Wrap"
            </button>
            <button on:click=copy_visible>"Copy visible"</button>
            <OutcomeNote outcome=copy_note.signal() />
            <span class="spacer"></span>
            <span class="muted">
                {move || {
                    let (shown, dropped) = entries.with(|entries| shown_and_dropped(entries));
                    let mut text =
                        format!("{shown} of {} lines", state.node().logs.with(|logs| logs.len()));
                    if dropped > 0 {
                        text.push_str(&format!(" · {dropped} dropped"));
                    }
                    text
                }}
            </span>
            {move || {
                (!following.get())
                    .then(|| {
                        view! {
                            <button class="primary" on:click=jump_to_latest>
                                "Paused — jump to latest"
                            </button>
                        }
                    })
            }}
        </div>
        <div id="logs-analysis" class="logs-analysis" hidden=move || !analysis_open.get()>
            <LogInsightsPanel on_pick=on_pick />
        </div>
        <div
            class="log-scroll"
            class:logs-nowrap=move || nowrap.get()
            node_ref=scroller
            on:scroll=on_scroll
        >
            <Show
                when=move || !state.node().logs.with(|logs| logs.is_empty())
                fallback=move || {
                    view! {
                        <div class="log-row muted">
                            {move || waiting_text(state.node().info.with(|info| info.kind))}
                        </div>
                    }
                }
            >
                // Keys are per-node sequence numbers: picking another node rebuilds the list, or
                // rows whose number both nodes have would keep the previous node's line.
                {move || {
                    let _node = state.node();
                    view! {
                        <For
                            each=move || entries.get()
                            key=LogEntry::key
                            children=move |entry| entry_view(entry, text)
                        />
                    }
                }}
            </Show>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_empty_list_names_the_nodes_program() {
        assert_eq!(waiting_text(NodeKind::Zebrad), "Waiting for zebrad output…");
        assert_eq!(
            waiting_text(NodeKind::Zakura),
            "Waiting for zakurad output…"
        );
    }

    #[test]
    fn the_analysis_button_counts_the_problems() {
        assert_eq!(analysis_label(0), "Analysis");
        assert_eq!(analysis_label(1), "Analysis · 1 problem");
        assert_eq!(analysis_label(4), "Analysis · 4 problems");
    }

    #[test]
    fn a_pick_drops_only_a_level_filter_that_hides_warnings() {
        // "ERROR only" would hide a picked WARN problem; "Problems only" and wider filters
        // show every problem and stay as they are.
        assert_eq!(level_after_pick(Some(LogLevel::Error)), None);
        assert_eq!(level_after_pick(Some(LogLevel::Warn)), Some(LogLevel::Warn));
        assert_eq!(level_after_pick(Some(LogLevel::Info)), Some(LogLevel::Info));
        assert_eq!(level_after_pick(None), None);
    }

    /// The count beside the list is what its gaps stand for, not what the stream dropped: a
    /// gap fill shrinks it.
    #[test]
    fn the_dropped_count_is_what_the_lists_gaps_stand_for() {
        let line = |seq| LogLine {
            seq,
            stream: LogStream::Stdout,
            timestamp: None,
            level: Some(LogLevel::Info),
            spans: None,
            target: None,
            message: "m".into(),
            dropped: None,
            event: None,
        };
        let mut logs = LogBuffer::default();
        logs.merge(vec![line(0), LogLine::gap_marker(3, 3), line(4)]);
        let counts = |logs: &LogBuffer| shown_and_dropped(&logs.entries(&LogFilter::default()));
        assert_eq!(counts(&logs), (2, 3));
        // `log_history` found lines 2 and 3 of the three.
        logs.merge(vec![line(2), line(3), line(4)]);
        assert_eq!(counts(&logs), (4, 1));
    }

    #[test]
    fn a_level_options_count_is_what_picking_it_shows() {
        // 50 ERROR lines, then 1000 INFO lines and a stderr line: the buffer keeps the newest
        // 1000 lines, so none of the errors.
        let mut batch: Vec<LogLine> = (0..1050u64)
            .map(|seq| LogLine {
                seq,
                stream: LogStream::Stdout,
                timestamp: Some("2026-10-23T18:35:01Z".into()),
                level: Some(if seq < 50 {
                    LogLevel::Error
                } else {
                    LogLevel::Info
                }),
                spans: None,
                target: Some(
                    if seq % 2 == 0 {
                        "zebrad::a"
                    } else {
                        "zebrad::b"
                    }
                    .into(),
                ),
                message: "m".into(),
                dropped: None,
                event: None,
            })
            .collect();
        batch.push(LogLine {
            seq: 1050,
            stream: LogStream::Stderr,
            timestamp: None,
            level: None,
            spans: None,
            target: None,
            message: "thread 'main' panicked".into(),
            dropped: None,
            event: None,
        });
        let mut logs = LogBuffer::default();
        logs.merge(batch);
        let shown = |filter: &LogFilter| {
            logs.entries(filter)
                .iter()
                .filter(|entry| matches!(entry, LogEntry::Line(_)))
                .count()
        };
        for filter in [
            LogFilter::default(),
            LogFilter {
                target: Some("zebrad::a".into()),
                ..LogFilter::default()
            },
            LogFilter {
                text: "panicked".into(),
                ..LogFilter::default()
            },
        ] {
            for (_, label, level) in LEVEL_CHOICES {
                let picked = LogFilter {
                    min_level: level,
                    ..filter.clone()
                };
                assert_eq!(
                    level_count(&logs, &filter, level),
                    shown(&picked),
                    "{label} with {filter:?}"
                );
            }
        }
        assert_eq!(
            level_count(&logs, &LogFilter::default(), Some(LogLevel::Error)),
            1
        );
        assert_eq!(level_count(&logs, &LogFilter::default(), None), 1000);
    }
}

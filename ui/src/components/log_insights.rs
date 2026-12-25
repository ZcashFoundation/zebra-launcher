//! Cards that show what the log stream says: sync stage, recent problems, activity, the
//! startup timeline and the dashboard's This run list. Backed by [`crate::insights::Insights`].
//!
//! The chart geometry ([`crate::charts::activity`], whose tests cover [`log_columns`] too)
//! and the sentences ([`crate::insights::text`] and the helpers here) are pure functions,
//! tested natively; the components only wire them to signals.

use std::time::SystemTime;

use leptos::prelude::*;

use crate::{
    app::AppState,
    charts::{
        activity::{ColumnChart, Columns, Layer},
        hhmm, hhmmss, tz_offset_min_at,
    },
    components::{
        icons::{check_icon, clock_icon, cross_icon, warning_icon},
        rows::{Rows, text_rows},
    },
    format::{local_when_short, named, percent, relative},
    insights::{
        MinuteBucket, Problem, ProblemLevel, Run, RunEvent, SyncSnapshot, Tone, elapsed_text,
        order_problems, pick_filter,
        text::{
            checkpoints_line, earlier_runs_line, mempool_line, peers_line, run_head, shutdown_line,
        },
    },
};
use launcher_types::thousands;

/// `time` as `HH:MM` in the browser's zone at that instant, as the line charts label theirs.
pub(crate) fn local_hhmm(time: SystemTime) -> String {
    hhmm(time, tz_offset_min_at(time))
}

/// `time` as `HH:MM:SS` in the browser's zone at that instant: the absolute time beside a
/// relative one, so a screenshot still reads later.
fn local_hhmmss(time: SystemTime) -> String {
    hhmmss(time, tz_offset_min_at(time))
}

/// What identifies a Recent problems row: its pattern, and everything the row reads once when
/// it is built (the level, the target, the first time), so another node's problem with the
/// same pattern, or a WARN pattern that came back as an ERROR, gets a row of its own. The
/// rest (sample, count, last time) the row reads through its own copy as later lines arrive.
pub fn problem_row_key(problem: &Problem) -> (String, ProblemLevel, Option<String>, SystemTime) {
    (
        problem.pattern.clone(),
        problem.level,
        problem.target.clone(),
        problem.first,
    )
}

/// The Recent problems head: `last hour: 3 WARN, 1 ERROR` (ERROR counts stderr lines too, as
/// the minute buckets do), or `None` for a quiet hour.
pub fn problem_counts_text(warn: u32, error: u32) -> Option<String> {
    let mut parts = Vec::with_capacity(2);
    if warn > 0 {
        parts.push(format!("{warn} WARN"));
    }
    if error > 0 {
        parts.push(format!("{error} ERROR"));
    }
    (!parts.is_empty()).then(|| format!("last hour: {}", parts.join(", ")))
}

/// The class of a This run row: problem rows carry their tone's colour on the icon.
pub fn event_class(tone: Tone) -> &'static str {
    match tone {
        Tone::Good => "insight-event insight-tone-good",
        Tone::Neutral => "insight-event insight-tone-neutral",
        Tone::Warning => "insight-event insight-tone-warning",
        Tone::Critical => "insight-event insight-tone-critical",
    }
}

/// The icon of a This run row: only problem rows carry one; the rest are neutral.
fn event_icon(tone: Tone) -> Option<AnyView> {
    match tone {
        Tone::Warning => Some(warning_icon().into_any()),
        Tone::Critical => Some(cross_icon().into_any()),
        Tone::Good | Tone::Neutral => None,
    }
}

fn tone_class(tone: Tone) -> &'static str {
    match tone {
        Tone::Good => "insight-stage insight-tone-good",
        Tone::Neutral => "insight-stage insight-tone-neutral",
        Tone::Warning => "insight-stage insight-tone-warning",
        Tone::Critical => "insight-stage insight-tone-critical",
    }
}

/// The icon that goes with a tone, so the state never rests on colour alone.
fn tone_icon(tone: Tone) -> AnyView {
    match tone {
        Tone::Good => check_icon().into_any(),
        Tone::Neutral => clock_icon().into_any(),
        Tone::Warning => warning_icon().into_any(),
        Tone::Critical => cross_icon().into_any(),
    }
}

/// `buckets` (oldest first) as the chart's columns: four solid layers above zero, INFO at the
/// bottom, each minute named by `name`, and a minute whose lines were not received unknown.
pub fn log_columns(buckets: &[MinuteBucket], name: impl Fn(SystemTime) -> String) -> Columns {
    let layer = |label, fill, count: fn(&MinuteBucket) -> u32| Layer {
        label,
        fill,
        pattern: "chart-pattern-solid",
        below: false,
        values: buckets.iter().map(count).collect(),
    };
    Columns {
        names: buckets.iter().map(|b| name(b.minute_start)).collect(),
        unknown: buckets.iter().map(|b| b.unknown).collect(),
        layers: vec![
            layer("INFO", "insight-seg-info", |b| b.info),
            layer("Other", "insight-seg-other", |b| b.other),
            layer("WARN", "insight-seg-warn", |b| b.warn),
            layer("ERROR and stderr", "insight-seg-error", |b| b.error),
        ],
        reach: [0.0; 2],
    }
}

/// The lines per minute over the last hour: INFO, WARN, ERROR (with stderr) and other lines
/// stacked.
#[component]
pub fn LogActivityChart() -> impl IntoView {
    let state = AppState::get();
    let buckets = Memo::new(move |_| {
        let now = state.now.get();
        state
            .node()
            .insights
            .with(|insights| insights.activity(now))
    });
    // Named again only when the counts change, not on a clock tick that leaves them equal.
    let data = Memo::new(move |_| buckets.with(|buckets| log_columns(buckets, local_hhmm)));
    view! {
        <ColumnChart
            data
            title="Log lines per minute over the last 60 minutes"
            axis="Minute"
            unknown="Not received: the log was not shown then"
            empty="No lines yet"
            total="lines"
        />
    }
}

/// Where the initial sync is, from zebrad's progress log.
#[component]
pub fn SyncStageCard() -> impl IntoView {
    let state = AppState::get();
    let kind = move || state.node().info.with(|info| info.kind);
    let sync = Memo::new(move |_| {
        state
            .node()
            .insights
            .with(|insights| insights.sync().cloned())
    });
    let rate = Memo::new(move |_| {
        state
            .node()
            .insights
            .with(|insights| insights.sync_rate_from_logs())
    });

    let body = move |snapshot: SyncSnapshot| {
        let stage = snapshot.stage;
        let tone = stage.stage_tone();
        let mut rows: Vec<(&'static str, String)> = Vec::new();
        if let Some(upgrade) = &snapshot.network_upgrade {
            rows.push(("Network upgrade", upgrade.clone()));
        }
        if let Some(height) = snapshot.height {
            rows.push(("Height", thousands(height)));
        }
        if let Some(remaining) = snapshot.remaining {
            rows.push(("Remaining blocks", thousands(remaining)));
        }
        if let Some(progress) = snapshot.percent {
            rows.push(("Progress", percent(progress / 100.0)));
        }
        if let Some(since) = &snapshot.since_last_block {
            rows.push(("Last block", format!("{since} ago")));
        }
        if let Some(rate) = rate.get() {
            rows.push(("Blocks per minute", format!("{rate:.0} (from logs)")));
        }
        let at = snapshot.at;
        view! {
            <div class=tone_class(tone)>
                {tone_icon(tone)}
                <strong>{stage.stage_text()}</strong>
            </div>
            <Rows rows=text_rows(rows) class="insight-rows" />
            <p class="muted insight-foot">
                {named("From zebrad's progress log, updated every minute · last ", kind())}
                {move || relative(at, state.now.get())}
            </p>
        }
    };

    view! {
        <div class="card insight-card insight-sync">
            <h3>"Sync stage"</h3>
            <Show
                when=move || sync.with(Option::is_some)
                fallback=move || view! {
                    <p class="muted insight-empty">
                        {move || named("No progress report yet. zebrad logs its first one within a minute of starting.", kind())}
                    </p>
                }
            >
                {move || sync.get().map(body)}
            </Show>
        </div>
    }
}

/// The distinct warnings, errors and stderr lines, newest first (errors ahead of warnings
/// within a minute), with the hour's counts in the head and both the clock time and the age on
/// each row. Clicking one calls `on_pick` with a text filter for the Logs page; `on_show_all`,
/// when given, adds the footer link to the Logs page.
#[component]
pub fn RecentProblems(
    #[prop(default = 8)] limit: usize,
    on_pick: Callback<String>,
    #[prop(optional)] on_show_all: Option<Callback<()>>,
) -> impl IntoView {
    let state = AppState::get();
    let problems = Memo::new(move |_| {
        let mut problems = state
            .node()
            .insights
            .with(|insights| insights.problems(limit));
        order_problems(&mut problems);
        problems
    });
    let counts = Memo::new(move |_| {
        let now = state.now.get();
        let (warn, error) = state.node().insights.with(|insights| {
            insights
                .activity(now)
                .iter()
                .fold((0, 0), |(warn, error), bucket| {
                    (warn + bucket.warn, error + bucket.error)
                })
        });
        problem_counts_text(warn, error)
    });

    let row = move |problem: Problem| {
        let pattern = problem.pattern.clone();
        // The row's own copy follows later lines with the same pattern (count, last seen).
        let current = Memo::new(move |_| {
            problems.with(|problems| problems.iter().find(|p| p.pattern == pattern).cloned())
        });
        let level_class = match problem.level {
            ProblemLevel::Warn => "lvl lvl-warn",
            ProblemLevel::Error => "lvl lvl-error",
            ProblemLevel::Stderr => "lvl lvl-stderr",
        };
        let target = problem.target.clone();
        let first = problem.first;
        let pick = move |_| {
            if let Some(problem) = current.get_untracked() {
                on_pick.run(pick_filter(&problem));
            }
        };
        view! {
            <li>
                <button
                    class="insight-problem"
                    title=move || {
                        format!(
                            "First seen {} · shows lines like this one on the Logs page",
                            relative(first, state.now.get())
                        )
                    }
                    on:click=pick
                >
                    <span class=level_class>{problem.level.label()}</span>
                    <span class="insight-problem-target">{target}</span>
                    <span class="insight-problem-msg">
                        {move || current.get().map(|p| p.sample).unwrap_or_default()}
                    </span>
                    <span class="insight-problem-count">
                        {move || current.get().map_or(String::new(), |p| format!("×{}", p.count))}
                    </span>
                    <span class="insight-problem-when">
                        {move || {
                            let now = state.now.get();
                            current.get().map_or(String::new(), |p| {
                                format!("{} · {}", local_hhmmss(p.last), relative(p.last, now))
                            })
                        }}
                    </span>
                </button>
            </li>
        }
    };

    view! {
        <div class="card insight-card insight-problems">
            <div class="insight-head">
                <h3>"Recent problems"</h3>
                <span class="insight-head-note" title="ERROR counts stderr lines too">
                    {move || match counts.get() {
                        Some(text) => text.into_any(),
                        None => view! {
                            {check_icon()}
                            "none in the last hour"
                        }
                            .into_any(),
                    }}
                </span>
            </div>
            <Show
                when=move || problems.with(|problems| !problems.is_empty())
                fallback=|| view! {
                    <p class="muted insight-empty">"No warnings or errors in this session"</p>
                }
            >
                <ul class="insight-problem-list insight-scroll">
                    <For each=move || problems.get() key=problem_row_key children=row />
                </ul>
            </Show>
            {on_show_all.map(|on_show_all| view! {
                <p class="insight-footer">
                    <button class="link" type="button" on:click=move |_| on_show_all.run(())>
                        "All problems on the Logs page"
                    </button>
                </p>
            })}
        </div>
    }
}

/// The dashboard's This run card: the run's head and the newest events of the session, each
/// with its clock time and age, problem rows with their icon. `events` is merged and ordered
/// by the caller (newest first).
#[component]
pub fn ThisRun(
    #[prop(into)] events: Signal<Vec<RunEvent>>,
    #[prop(optional)] on_show_all: Option<Callback<()>>,
) -> impl IntoView {
    let state = AppState::get();
    let run = Memo::new(move |_| {
        state
            .node()
            .insights
            .with(|insights| insights.current_run().cloned())
    });
    let kind = move || state.node().info.with(|info| info.kind);
    let head =
        Memo::new(move |_| run.with(|run| run.as_ref().map(|run| named(&run_head(run), kind()))));
    let started = Memo::new(move |_| run.with(|run| run.as_ref().map(|run| run.started_at)));

    let row = move |event: RunEvent| {
        let at = event.at;
        view! {
            <li class=event_class(event.tone)>
                <span class="insight-event-time">
                    {local_hhmmss(at)}
                    <span class="insight-event-ago">{move || relative(at, state.now.get())}</span>
                </span>
                <span class="insight-event-text">
                    {event_icon(event.tone)}
                    <span>{event.text}</span>
                </span>
            </li>
        }
    };

    view! {
        <div class="card insight-card insight-timeline">
            <div class="insight-head">
                <h3>"This run"</h3>
                <span class="insight-head-note">
                    {move || head.get()}
                    {move || {
                        started.get().map(|started| {
                            view! { " · started " {move || relative(started, state.now.get())} }
                        })
                    }}
                </span>
            </div>
            <Show
                when=move || events.with(|events| !events.is_empty())
                fallback=move || {
                    view! {
                        <p class="muted insight-empty">
                            {move || {
                                if run.with(Option::is_some) {
                                    "No events in this run yet.".to_owned()
                                } else {
                                    named("No start of a run in the log yet. The timeline fills from zebrad's first line.", kind())
                                }
                            }}
                        </p>
                    }
                }
            >
                <ol class="insight-events insight-scroll">
                    <For
                        each=move || events.get()
                        key=|event| (event.at, event.text.clone())
                        children=row
                    />
                </ol>
            </Show>
            {on_show_all.map(|on_show_all| view! {
                <p class="insight-footer">
                    <button class="link" type="button" on:click=move |_| on_show_all.run(())>
                        "All milestones on the Logs page"
                    </button>
                </p>
            })}
        </div>
    }
}

/// The current run: version and network, the startup milestones with their times since the
/// run began, and the peer, checkpoint, mempool and shutdown facts.
#[component]
pub fn StartupTimeline() -> impl IntoView {
    let state = AppState::get();
    let kind = move || state.node().info.with(|info| info.kind);
    let run = Memo::new(move |_| {
        state
            .node()
            .insights
            .with(|insights| insights.current_run().cloned())
    });
    let facts = Memo::new(move |_| {
        state
            .node()
            .insights
            .with(|insights| (insights.peers(), insights.checkpoints(), insights.mempool()))
    });
    let earlier_runs = Memo::new(move |_| {
        state
            .node()
            .insights
            .with(|insights| insights.earlier_runs())
    });
    // When full validation and the mempool began, dated once that day is over. The clock is
    // read only here, so the card is not built again every second.
    let since = Memo::new(move |_| {
        let now = state.now.get();
        let (_, checkpoints, mempool) = facts.get();
        let when = |at| local_when_short(at, now);
        (
            checkpoints.final_reached.map(when),
            mempool.active_since.map(when),
        )
    });

    let body = move |run: Run| {
        let started = run.started_at;
        let milestones = run
            .milestones
            .iter()
            .map(|(milestone, at)| {
                let elapsed = at.duration_since(started).unwrap_or_default();
                view! {
                    <li>
                        <span class="insight-ms-label">{milestone.label()}</span>
                        <span class="insight-ms-at">{elapsed_text(elapsed)}</span>
                    </li>
                }
            })
            .collect_view();
        let connected = run
            .milestones
            .iter()
            .any(|(m, _)| *m == crate::insights::Milestone::PeersConnected);
        let (peers, checkpoints, mempool) = facts.get();
        let (full_since, mempool_since) = since.get();
        let mut lines = vec![peers_line(&peers, connected)];
        lines.extend(checkpoints_line(&checkpoints, full_since));
        lines.extend(mempool_line(&mempool, mempool_since));
        lines.extend(earlier_runs_line(earlier_runs.get()));
        let shutdown = run.clone();
        view! {
            <p class="insight-run-head">
                <strong>{named(&run_head(&run), state.node().info.with(|info| info.kind))}</strong>
                ", started "
                {move || relative(started, state.now.get())}
            </p>
            <ol class="insight-milestones">{milestones}</ol>
            <ul class="insight-facts">
                {lines.into_iter().map(|line| view! { <li>{line}</li> }).collect_view()}
                {move || {
                    shutdown_line(&shutdown, state.now.get())
                        .map(|line| view! { <li class="insight-shutdown">{line}</li> })
                }}
            </ul>
        }
    };

    view! {
        <div class="card insight-card insight-timeline">
            <h3>"This run"</h3>
            <Show
                when=move || run.with(Option::is_some)
                fallback=move || view! {
                    <p class="muted insight-empty">
                        {move || named("No start of a run in the log yet. The timeline fills from zebrad's first line.", kind())}
                    </p>
                }
            >
                {move || run.get().map(body)}
            </Show>
        </div>
    }
}

/// The four cards in a responsive grid: the Logs page's analysis panel.
#[component]
pub fn LogInsightsPanel(on_pick: Callback<String>) -> impl IntoView {
    view! {
        <div class="insight-grid">
            <SyncStageCard />
            <RecentProblems limit=8 on_pick=on_pick />
            <StartupTimeline />
            <div class="card insight-card insight-activity">
                <h3>"Lines per minute"</h3>
                <LogActivityChart />
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_counts() {
        assert_eq!(problem_counts_text(0, 0), None);
        assert_eq!(problem_counts_text(3, 0), Some("last hour: 3 WARN".into()));
        assert_eq!(problem_counts_text(0, 2), Some("last hour: 2 ERROR".into()));
        assert_eq!(
            problem_counts_text(3, 1),
            Some("last hour: 3 WARN, 1 ERROR".into())
        );
    }

    #[test]
    fn a_problem_row_is_built_afresh_for_another_nodes_problem_or_a_new_level() {
        let at = |secs| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let on_a = Problem {
            level: ProblemLevel::Warn,
            target: Some("zebra_network::peer_set".into()),
            pattern: "peer connection failed: N".into(),
            sample: "peer connection failed: 3".into(),
            count: 40,
            run_count: 40,
            first: at(0),
            run_first: at(0),
            last: at(10_800),
            last_seq: 900,
        };
        // Node B logged the same pattern for the first time 2 min ago: its row must not keep
        // A's "First seen 3 h ago".
        let on_b = Problem {
            first: at(10_680),
            run_first: at(10_680),
            count: 2,
            ..on_a.clone()
        };
        assert_ne!(problem_row_key(&on_a), problem_row_key(&on_b));
        // The same pattern came back as an ERROR: the row must not keep its WARN label.
        let as_error = Problem {
            level: ProblemLevel::Error,
            ..on_a.clone()
        };
        assert_ne!(problem_row_key(&on_a), problem_row_key(&as_error));
        // A later line of the same problem keeps the row: it reads the count and the sample
        // through its own copy.
        let later = Problem {
            count: 41,
            sample: "peer connection failed: 4".into(),
            last: at(10_805),
            last_seq: 901,
            ..on_a.clone()
        };
        assert_eq!(problem_row_key(&on_a), problem_row_key(&later));
    }

    #[test]
    fn event_classes() {
        assert_eq!(event_class(Tone::Good), "insight-event insight-tone-good");
        assert_eq!(
            event_class(Tone::Critical),
            "insight-event insight-tone-critical"
        );
    }
}

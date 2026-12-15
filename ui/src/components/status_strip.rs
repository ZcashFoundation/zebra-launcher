//! The strip under the tabs: zebrad's phase, chain progress and the Start/Stop/Restart buttons.

use std::time::SystemTime;

use launcher_types::{NodeStats, Phase, RpcProblem, Status};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    app::AppState,
    components::node_commands::NodeCommands,
    format::{
        self, Controls, controls, exit_class_text, is_synced, named, percent, phase_class,
        phase_label, sync_percent, thousands,
    },
    health::rpc_problem_text,
    pages::docs::DocsSection,
};

/// Extra words for the badge: the release a start downloads, the restart countdown or the
/// failure reason, with the time of the revive that will start the node again.
pub fn phase_detail(status: &Status, now: SystemTime) -> Option<String> {
    if let Some(tag) = &status.downloading {
        return Some(format!("downloading {tag}…"));
    }
    match &status.phase {
        Phase::Backoff { until, crashes } => Some(format!(
            "{} (crash {crashes})",
            match until.duration_since(now) {
                Ok(left) => format!("in {}", format::rough_duration(left)),
                Err(_) => "now".to_owned(),
            }
        )),
        Phase::Failed { class } => {
            let why = named(exit_class_text(*class), status.kind);
            Some(match status.revive_at {
                Some(at) => format!("{why}; revive at {}", format::local_datetime_short(at)),
                None => why,
            })
        }
        _ => None,
    }
}

/// The strip's error line, its label and its text: why zebrad failed while it waits to
/// restart or gave up, else why Zeal's calls to its RPC fail. zebrad's own warning is not an
/// error: the Node card shows it.
pub fn strip_error(
    status: &Status,
    rpc_error: Option<&RpcProblem>,
) -> Option<(&'static str, String)> {
    let exit = match status.phase {
        Phase::Failed { .. } | Phase::Backoff { .. } => status
            .last_exit
            .as_ref()
            .and_then(|exit| exit.detail.clone()),
        _ => None,
    };
    exit.map(|detail| ("Last error", detail))
        .or_else(|| rpc_error.map(|problem| ("RPC error", rpc_problem_text(problem))))
}

/// Which of Start, Stop and Restart the strip offers: what the status allows (`can`), less what
/// a command under way rules out. A start or a restart under way (`starting`) may download a
/// release, then waits for zebrad's RPC, up to 30 s, so it offers Stop whatever the phase; a
/// stop under way (`stopping`) blocks all three.
fn usable(can: Controls, starting: bool, stopping: bool) -> Controls {
    let free = !starting && !stopping;
    Controls {
        start: can.start && free,
        stop: (can.stop || starting) && !stopping,
        restart: can.restart && free,
    }
}

#[derive(Clone, Copy)]
enum Command {
    Start,
    Stop,
    Restart,
}

impl Command {
    fn verb(self) -> &'static str {
        match self {
            Command::Start => "start",
            Command::Stop => "stop",
            Command::Restart => "restart",
        }
    }
}

#[component]
pub fn StatusStrip() -> impl IntoView {
    let state = AppState::get();
    // Per node: the strip stays mounted while the user picks another node. The starts and
    // restarts are kept apart from the stops, so one under way leaves Stop free ([`usable`]).
    let starts = RwSignal::new(NodeCommands::<String>::default());
    let stops = RwSignal::new(NodeCommands::<String>::default());
    let under_way = move |kept: RwSignal<NodeCommands<String>>| {
        kept.with(|kept| kept.is_busy(&state.node().id()))
    };

    let run = move |command: Command| {
        let node = state.node_untracked();
        let id = node.id();
        let (kept, other) = match command {
            Command::Start | Command::Restart => (starts, stops),
            Command::Stop => (stops, starts),
        };
        other.update(|other| other.clear(&id));
        kept.update(|kept| kept.begin(&id));
        spawn_local(async move {
            let result = match command {
                Command::Start => node.start().await,
                Command::Stop => node.stop().await,
                Command::Restart => node.restart().await,
            };
            let failure = result.err().map(|error| {
                let (verb, program) = (
                    command.verb(),
                    node.info.with_untracked(|i| i.kind.program()),
                );
                format!("Could not {verb} {program}: {error}")
            });
            kept.update(|kept| kept.end(&id, failure));
        });
    };
    let can = move || {
        let can = state.node().status.with(controls);
        usable(can, under_way(starts), under_way(stops))
    };
    let stat = move |pick: fn(&NodeStats) -> String| {
        move || {
            state
                .node()
                .stats
                .with(|stats| stats.as_ref().map(pick))
                .unwrap_or_else(|| "—".to_owned())
        }
    };

    view! {
        <div class="status-strip">
            <span class=move || state.node().status.with(|s| phase_class(&s.phase))>
                {move || state.node().status.with(|s| phase_label(&s.phase))}
            </span>
            {move || {
                state
                    .node()
                    .status
                    .with(|status| phase_detail(status, state.now.get()))
                    .map(|detail| view! { <span class="phase-detail">{detail}</span> })
            }}
            <dl class="stats">
                <div>
                    <dt>"PID"</dt>
                    <dd>
                        {move || {
                            state
                                .node()
                                .status
                                .with(|s| s.pid.map(|pid| pid.to_string()))
                                .unwrap_or_else(|| "—".into())
                        }}
                    </dd>
                </div>
                <div>
                    <dt>"Height"</dt>
                    <dd>
                        {stat(|s| {
                            format!("{} / {}", thousands(s.height), thousands(s.estimated_height))
                        })}
                    </dd>
                </div>
                <div>
                    <dt>"Synced"</dt>
                    <dd>{stat(|s| percent(s.verification_progress))}</dd>
                </div>
                <div>
                    <dt>"Peers"</dt>
                    <dd>{stat(|s| s.peers.to_string())}</dd>
                </div>
                <div>
                    <dt>"Mempool"</dt>
                    <dd>{stat(|s| thousands(s.mempool_transactions))}</dd>
                </div>
                <div>
                    <dt>
                        {move || {
                            state
                                .node()
                                .info
                                .with(|info| info.kind.program())
                        }}
                    </dt>
                    <dd>
                        {move || {
                            let node = state.node();
                            // Zeal has release notes offline for its bundled zebrad only.
                            let bundled = node.info.with(|info| info.program.channel().is_some());
                            let version = node.stats.with(|stats| {
                                stats.as_ref().map(|stats| stats.zebrad_version.clone())
                            });
                            match version {
                                Some(version) if bundled => {
                                    let label = format!("Read zebrad {version} release notes");
                                    view! {
                                        <button
                                            type="button"
                                            class="link docs-version-link"
                                            aria-label=label
                                            title="Read this release's notes"
                                            on:click=move |_| state.open_docs(DocsSection::Changes)
                                        >
                                            {version}
                                        </button>
                                    }
                                    .into_any()
                                }
                                Some(version) => view! { {version} }.into_any(),
                                None => view! { "—" }.into_any(),
                            }
                        }}
                    </dd>
                </div>
            </dl>
            <div class="controls">
                <button disabled=move || !can().start on:click=move |_| run(Command::Start)>
                    "Start"
                </button>
                <button disabled=move || !can().stop on:click=move |_| run(Command::Stop)>
                    "Stop"
                </button>
                <button disabled=move || !can().restart on:click=move |_| run(Command::Restart)>
                    "Restart"
                </button>
            </div>
            {move || {
                state
                    .node()
                    .stats
                    .with(|stats| stats.as_ref().map(|stats| stats.verification_progress))
                    .map(|progress| {
                        let percent = sync_percent(progress);
                        view! {
                            <div
                                class="sync-bar"
                                role="progressbar"
                                aria-label="Chain sync progress"
                                aria-valuemin="0"
                                aria-valuemax="100"
                                aria-valuenow=format!("{percent:.0}")
                            >
                                <div
                                    class="sync-bar-fill"
                                    class:synced=is_synced(progress)
                                    style:width=format!("{percent:.2}%")
                                ></div>
                            </div>
                        }
                    })
            }}
        </div>
        {move || {
            let node = state.node();
            let id = node.id();
            stops
                .with(|stops| stops.outcome(&id).cloned())
                .or_else(|| starts.with(|starts| starts.outcome(&id).cloned()))
                .map(|outcome| ("Last error", outcome))
                .or_else(|| {
                    node.status.with(|status| {
                        node.rpc_error.with(|problem| strip_error(status, problem.as_ref()))
                    })
                })
                .map(|(label, error)| {
                    let title = error.clone();
                    view! {
                        <div class="last-error" title=title>
                            <span class="label">{label}</span>
                            {error}
                        </div>
                    }
                })
        }}
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use launcher_types::{ExitClass, Phase};

    use super::*;

    /// D2 (headless): a node that gave up names when it is revived, in the user's zone (UTC
    /// natively).
    #[test]
    fn a_failed_node_names_its_revive() {
        let mut status = Status {
            phase: Phase::Failed {
                class: ExitClass::PortInUse,
            },
            ..Status::default()
        };
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let failed = "a port zebrad needs is already in use";
        assert_eq!(phase_detail(&status, now).as_deref(), Some(failed));
        status.revive_at = Some(now + Duration::from_secs(3_600));
        let reviving = format!("{failed}; revive at 9 Sep, 02:46");
        assert_eq!(phase_detail(&status, now), Some(reviving));
    }

    /// S04 review: a start, and the start that ends a restart, waits for zebrad's RPC, up to
    /// 30 s, and Stop stayed greyed out meanwhile, while any command for the node was under
    /// way. A stop under way still blocks all three.
    #[test]
    fn a_start_under_way_leaves_stop_usable() {
        let none = Controls {
            start: false,
            stop: false,
            restart: false,
        };
        let at = |phase| Status {
            phase,
            ..Status::default()
        };
        assert_eq!(
            usable(controls(&at(Phase::Starting)), true, false),
            Controls { stop: true, ..none }
        );
        assert_eq!(usable(controls(&at(Phase::Running)), false, true), none);
        // M4 review: one that waits for its release to download, the phase still Stopped.
        assert_eq!(
            usable(controls(&at(Phase::Stopped)), true, false),
            Controls { stop: true, ..none }
        );
    }
}

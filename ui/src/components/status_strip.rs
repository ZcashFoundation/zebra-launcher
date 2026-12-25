//! The strip under the tabs: zebrad's phase, chain progress and the Start/Stop/Restart buttons.

use std::time::SystemTime;

use launcher_types::{NodeStats, Phase, RpcProblem, Status};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    app::{AppState, Tab},
    backend,
    components::node_commands::NodeCommands,
    format::{
        self, Controls, controls, exit_class_text, is_synced, named, percent, phase_class,
        phase_label, sync_percent,
    },
    health::rpc_problem_text,
    node_state::NodeState,
    pages::docs::DocsSection,
};
use launcher_types::thousands;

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

/// A Start, Stop or Restart from the strip that failed.
#[derive(Clone, Debug)]
struct Failure {
    /// What the strip shows: "Could not start zebrad: ...".
    text: String,
    /// The node's [`Status::run`] when it failed.
    run: u64,
}

/// The line under the strip, its label and its text: why the strip's last Stop failed, else
/// its last Start or Restart, while the node is in the run it failed in; else [`strip_error`].
/// A node started since, by the strip or another way (a restart after a crash, the stale
/// banner, the tray), is past the failure.
fn error_line(
    stop: Option<&Failure>,
    start: Option<&Failure>,
    status: &Status,
    rpc_error: Option<&RpcProblem>,
) -> Option<(&'static str, String)> {
    let current = |failure: &&Failure| failure.run == status.run;
    stop.filter(current)
        .or(start.filter(current))
        .map(|failure| ("Last error", failure.text.clone()))
        .or_else(|| strip_error(status, rpc_error))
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

/// Whether the strip shows zebrad's version as a link to its release notes on the Docs tab:
/// Zeal has them offline for its bundled zebrad only (`bundled`), where `backend` shows them
/// ([`Tab::visible`]): not on the website.
fn notes_link(backend: backend::Backend, bundled: bool) -> bool {
    bundled && Tab::Docs.visible(backend)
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

/// What the strip shows for `node`'s `command` that failed with `error`: nothing once the
/// node left the list while the command was under way (another website admin removed it, or
/// a reload of the server's file dropped it), which disposed of its state.
fn failure(node: NodeState, command: Command, error: &str) -> Option<Failure> {
    let program = node.info.try_with_untracked(|i| i.kind.program())?;
    let run = node.status.try_with_untracked(|status| status.run)?;
    Some(Failure {
        text: format!("Could not {} {program}: {error}", command.verb()),
        run,
    })
}

#[component]
pub fn StatusStrip() -> impl IntoView {
    let state = AppState::get();
    // Per node: the strip stays mounted while the user picks another node. The starts and
    // restarts are kept apart from the stops, so one under way leaves Stop free ([`usable`]).
    let starts = RwSignal::new(NodeCommands::<Failure>::default());
    let stops = RwSignal::new(NodeCommands::<Failure>::default());
    let under_way = move |kept: RwSignal<NodeCommands<Failure>>| {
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
            let failure = result
                .err()
                .and_then(|error| failure(node, command, &error.to_string()));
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
                            let bundled = node.info.with(|info| info.program.channel().is_some());
                            let version = node.stats.with(|stats| {
                                stats.as_ref().map(|stats| stats.zebrad_version.clone())
                            });
                            match version {
                                Some(version) if notes_link(backend::get(), bundled) => {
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
            {backend::can_write().then(|| view! {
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
            })}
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
            let stop = stops.with(|stops| stops.outcome(&id).cloned());
            let start = starts.with(|starts| starts.outcome(&id).cloned());
            node.status
                .with(|status| {
                    node.rpc_error.with(|problem| {
                        error_line(stop.as_ref(), start.as_ref(), status, problem.as_ref())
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

    use launcher_types::{ExitClass, ExitInfo, Phase, RpcProblemKind};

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

    /// T9 (bug sweep 2): a Start, Stop or Restart from the strip that failed stayed as the
    /// strip's "Last error" until the strip sent another command: beside a Running badge once
    /// the node was started another way (the stale banner, a restart after a crash, the tray),
    /// and ahead of any later RPC error. It now shows while the node is in the run it failed in.
    #[test]
    fn a_failure_goes_once_the_node_has_another_run() {
        let at = |phase, run| Status {
            phase,
            run,
            ..Status::default()
        };
        let failed = |text: &str, run| Failure {
            text: text.to_owned(),
            run,
        };
        let last_error = |text: &str| Some(("Last error", text.to_owned()));
        let refused = RpcProblem {
            message: "connection refused".to_owned(),
            since: UNIX_EPOCH,
            failures: 3,
            kind: RpcProblemKind::Refused,
        };
        let backoff = || Phase::Backoff {
            until: UNIX_EPOCH,
            crashes: 1,
        };

        // Start finds a zebrad from an earlier launcher run and spawns nothing: run 3 stays.
        let stale = "Could not start zebrad: a zebrad from an earlier launcher run is still \
                     running (pid 4242)";
        let start = failed(stale, 3);
        assert_eq!(
            error_line(None, Some(&start), &at(Phase::Stopped, 3), None),
            last_error(stale)
        );
        // The stale banner's "Stop it and start" spawns run 4, which runs: the failure is
        // past, and an RPC error of run 4 shows.
        assert_eq!(
            error_line(None, Some(&start), &at(Phase::Running, 4), None),
            None
        );
        assert_eq!(
            error_line(None, Some(&start), &at(Phase::Running, 4), Some(&refused)),
            Some(("RPC error", rpc_problem_text(&refused)))
        );
        // Run 4 crashes later: its own exit shows, not the failure from before it.
        let crashed = Status {
            last_exit: Some(ExitInfo {
                code: Some(1),
                class: ExitClass::Crash,
                detail: Some("panicked: boom".to_owned()),
                at: UNIX_EPOCH,
                requested: false,
                spawned: true,
            }),
            ..at(backoff(), 4)
        };
        assert_eq!(
            error_line(None, Some(&start), &crashed, None),
            last_error("panicked: boom")
        );

        // A start whose zebrad exits while it starts fails in run 5, which waits to restart;
        // the restart, run 6, starts.
        let exited = "Could not start zebrad: zebrad exited while it started";
        let start = failed(exited, 5);
        assert_eq!(
            error_line(None, Some(&start), &at(backoff(), 5), None),
            last_error(exited)
        );
        assert_eq!(
            error_line(None, Some(&start), &at(Phase::Starting, 6), None),
            None
        );

        // A failure in the run under way stays, ahead of an RPC error.
        let stop = failed("Could not stop zebrad: timed out", 6);
        assert_eq!(
            error_line(
                Some(&stop),
                Some(&start),
                &at(Phase::Running, 6),
                Some(&refused)
            ),
            last_error("Could not stop zebrad: timed out")
        );
    }

    /// W28 (bug sweep 5): on the website the strip's zebrad version was a "Read release notes"
    /// button that opened the Docs tab, which the website has not: the shell moved the user to
    /// the Dashboard instead. It is plain text there, as the herd header's Docs tab is gone.
    #[test]
    fn the_website_shows_the_version_without_a_docs_link() {
        use backend::Backend;
        assert!(notes_link(Backend::Tauri, true));
        assert!(notes_link(Backend::Mock, true));
        assert!(!notes_link(Backend::Tauri, false));
        assert!(!notes_link(Backend::Web, true));
    }

    /// W25 (bug sweep 5): a Start, Stop or Restart that failed read the node's info and
    /// status after the await. On the website another admin may remove the node meanwhile,
    /// and the list without it disposes of its state: the reads panicked, which aborts the
    /// wasm UI. A node gone by then has no failure to show.
    #[test]
    fn a_failure_for_a_removed_node_is_dropped() {
        let node = NodeState::new_at(crate::node_state::placeholder(), UNIX_EPOCH);
        let failed = failure(node, Command::Stop, "the node's task stopped").expect("a failure");
        assert_eq!(
            failed.text,
            "Could not stop zebrad: the node's task stopped"
        );
        node.dispose();
        assert!(failure(node, Command::Stop, "the node's task stopped").is_none());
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

//! The strip under the tabs: zebrad's phase, chain progress and the Start/Stop/Restart buttons.

use std::time::SystemTime;

use launcher_types::{NodeKind, NodeStats, Phase, RpcProblem, Status};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    app::AppState,
    components::node_commands::NodeCommands,
    format::{
        self, controls, exit_class_text, is_synced, percent, phase_class, phase_label,
        sync_percent, thousands,
    },
    health::rpc_problem_text,
    pages::docs::DocsSection,
};

/// Extra words for the badge: the restart countdown or the failure reason.
pub fn phase_detail(status: &Status, now: SystemTime) -> Option<String> {
    match &status.phase {
        Phase::Backoff { until, crashes } => Some(format!(
            "{} (crash {crashes})",
            match until.duration_since(now) {
                Ok(left) => format!("in {}", format::rough_duration(left)),
                Err(_) => "now".to_owned(),
            }
        )),
        Phase::Failed { class } => Some(exit_class_text(*class).to_owned()),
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
    // Per node: the strip stays mounted while the user picks another node.
    let commands = RwSignal::new(NodeCommands::<String>::default());
    let busy = move || commands.with(|commands| commands.is_busy(&state.node().id()));

    let run = move |command: Command| {
        let node = state.node_untracked();
        let id = node.id();
        commands.update(|commands| commands.begin(&id));
        spawn_local(async move {
            let result = match command {
                Command::Start => node.start().await,
                Command::Stop => node.stop().await,
                Command::Restart => node.restart().await,
            };
            let failure = result.err().map(|error| {
                let verb = command.verb();
                format!("Could not {verb} zebrad: {error}")
            });
            commands.update(|commands| commands.end(&id, failure));
        });
    };
    let can = move || state.node().status.with(|status| controls(&status.phase));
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
                                .with(|info| info.kind.program().unwrap_or("version"))
                        }}
                    </dt>
                    <dd>
                        {move || {
                            let node = state.node();
                            let zebra = node.info.with(|info| info.kind == NodeKind::Zebrad);
                            let version = node.stats.with(|stats| {
                                stats.as_ref().map(|stats| stats.zebrad_version.clone())
                            });
                            match version {
                                Some(version) if zebra => {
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
                <button
                    disabled=move || busy() || !can().start
                    on:click=move |_| run(Command::Start)
                >
                    "Start"
                </button>
                <button
                    disabled=move || busy() || !can().stop
                    on:click=move |_| run(Command::Stop)
                >
                    "Stop"
                </button>
                <button
                    disabled=move || busy() || !can().restart
                    on:click=move |_| run(Command::Restart)
                >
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
            commands
                .with(|commands| commands.outcome(&node.id()).cloned())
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

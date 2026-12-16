//! The overview of a launcher that runs several nodes (docs/MULTI-NODE.md): a card per node with
//! its state and actions, the network's alerts (docs/ALERTS.md), their ports and their data
//! folders. The sidebar opens it; with a single node the shell shows that node's dashboard
//! instead.

use std::time::{Duration, UNIX_EPOCH};

use launcher_types::{Network, NodeInfo, PortRole, alerts::Alert, status::StatusDoc};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api::{self, ApiResult},
    app::{AppState, Tab},
    components::{outcome_note::OutcomeNote, transient::Transient, zebrad_channel::ProgramChip},
    format::{controls, local_datetime_short, thousands},
    herd_view,
    node_state::NodeState,
    node_summary::{Tone, summarize},
    pages::dashboard::ask_while,
};

/// How often the alert list asks for the status document while the Overview is shown.
const ALERTS_EVERY: Duration = Duration::from_secs(30);

/// "5 nodes · 4 running · 1 stopped": how many there are and how they are doing.
pub fn herd_line(phases: &[launcher_types::Phase]) -> String {
    let running = phases.iter().filter(|phase| phase.is_active()).count();
    let stopped = phases.len() - running;
    let nodes = match phases.len() {
        1 => "1 node".to_owned(),
        n => format!("{n} nodes"),
    };
    let mut parts = vec![nodes];
    if running > 0 {
        parts.push(format!("{running} running"));
    }
    if stopped > 0 {
        parts.push(format!("{stopped} stopped"));
    }
    parts.join(" · ")
}

/// Starts (`starting`) or stops `nodes` through `act`, the node's start or stop call, each
/// whose phase allows it; a failure goes to the banner (`backend_error`), named after its node.
/// The starts run side by side, since each waits for its node's RPC (up to 30 s); the stops
/// run one after the other.
async fn run_each<Act: Future<Output = ApiResult<()>>>(
    nodes: Vec<NodeState>,
    starting: bool,
    act: impl Fn(NodeState) -> Act,
    backend_error: RwSignal<Option<String>>,
) {
    let one = |node: NodeState| {
        // A node removed while the ones before it stopped is skipped: its state went with
        // it. Its name is read now for the same reason.
        let call = if node.is_disposed() {
            None
        } else {
            let can = node.status.with_untracked(controls);
            let name = node.info.with_untracked(|info| info.name.clone());
            let allowed = if starting { can.start } else { can.stop };
            allowed.then(|| (name, act(node)))
        };
        async move {
            if let Some((name, call)) = call
                && let Err(error) = call.await
            {
                backend_error.set(Some(format!("{name}: {error}")));
            }
        }
    };
    if starting {
        join_all(nodes.into_iter().map(one).collect()).await;
    } else {
        for node in nodes {
            one(node).await;
        }
    }
}

/// Runs `tasks` side by side until every one is done.
async fn join_all<F: Future<Output = ()>>(tasks: Vec<F>) {
    let mut tasks: Vec<_> = tasks.into_iter().map(Box::pin).collect();
    std::future::poll_fn(|context| {
        tasks.retain_mut(|task| task.as_mut().poll(context).is_pending());
        if tasks.is_empty() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
}

#[component]
pub fn Overview(#[prop(into)] on_add: Callback<()>) -> impl IntoView {
    let state = AppState::get();
    let line = move || {
        let phases: Vec<_> = state
            .scoped_nodes()
            .iter()
            .map(|node| node.status.with(|status| status.phase.clone()))
            .collect();
        format!("{} · {}", state.network.get().as_str(), herd_line(&phases))
    };
    let run_all = move |starting: bool| {
        let nodes = untrack(|| state.scoped_nodes());
        let act = move |node: NodeState| async move {
            if starting {
                node.start().await
            } else {
                node.stop().await
            }
        };
        spawn_local(run_each(nodes, starting, act, state.backend_error));
    };
    view! {
        <div class="overview">
            <div class="overview-head">
                <p class="overview-line">{line}</p>
                <div class="buttons">
                    <button type="button" on:click=move |_| run_all(true)>
                        "Start all"
                    </button>
                    <button type="button" on:click=move |_| run_all(false)>
                        "Stop all"
                    </button>
                    <button
                        type="button"
                        class="primary"
                        title=move || state.add_refused()
                        disabled=move || state.add_refused().is_some()
                        on:click=move |_| on_add.run(())
                    >
                        "Add node"
                    </button>
                </div>
            </div>
            <HerdLine />
            <div class="node-cards">
                {move || {
                    let nodes = state.scoped_nodes();
                    if nodes.is_empty() {
                        let network = state.network.get();
                        return view! {
                            <div class="card overview-empty">
                                <p>{format!("No {} nodes yet.", network.as_str())}</p>
                                <button type="button" class="primary" on:click=move |_| on_add.run(())>
                                    {format!("Add a {} node", network.as_str())}
                                </button>
                            </div>
                        }
                        .into_any();
                    }
                    nodes.into_iter().map(|node| view! { <NodeCard node /> }).collect_view().into_any()
                }}
            </div>
            <div class="overview-tables">
                <AlertList />
                <PortsTable />
                <FoldersTable />
            </div>
        </div>
    }
}

/// The network's herd in one sentence (docs/HERD.md): whether its nodes agree, or who is
/// behind, stuck or on another chain, and its splits. Nothing for a network without a herd.
#[component]
fn HerdLine() -> impl IntoView {
    let state = AppState::get();
    let herd = move || state.herd_of(state.network.get());
    // Only a change of the herd's state is live: the sentence names the top block, which
    // changes with every block.
    let announced = Memo::new(move |previous: Option<&Option<herd_view::Announcement>>| {
        herd_view::announcement(previous.and_then(Option::as_ref), herd().as_ref())
    });
    let splits = Memo::new(move |_| herd().as_ref().map_or(vec![], herd_view::split_lines));
    view! {
        <span class="visually-hidden" role="status">
            {move || announced.with(|said| said.as_ref().map(|said| said.text.clone()))}
        </span>
        {move || {
            let herd = herd();
            let (text, tone) = herd_view::sentence(herd.as_ref())?;
            let glyph = herd_view::glyph(herd.as_ref());
            Some(view! {
                <p class=format!("herd-line {}", tone.class())>
                    {glyph.map(|glyph| view! { <span class=glyph.class() aria-hidden="true">{glyph.symbol()}</span> })}
                    <span>{text}</span>
                </p>
            })
        }}
        // Keyed by place, so a new tip, which changes a line's text, keeps its button, its
        // tooltip and its Copy note.
        <For each=move || 0..splits.with(Vec::len) key=|i| *i let:i>
            <SplitLine line=line_at(splits, i) />
        </For>
    }
}

/// Line `i` of `lines`, following its text; empty once it is gone.
fn line_at(lines: Memo<Vec<(String, String)>>, i: usize) -> Signal<(String, String)> {
    Signal::derive(move || lines.with(|lines| lines.get(i).cloned().unwrap_or_default()))
}

/// A split's line, cut, its hashes whole in its title and in what its Copy button copies.
#[component]
fn SplitLine(line: Signal<(String, String)>) -> impl IntoView {
    let copied = Transient::new();
    let copy = move |_| {
        let text = line.with_untracked(|(_, whole)| whole.clone());
        spawn_local(async move {
            copied.report(match crate::clipboard::copy_to_clipboard(&text).await {
                Ok(()) => Ok("Copied".to_owned()),
                Err(error) => Err(format!("Copy failed: {error}")),
            });
        })
    };
    view! {
        <p class="herd-line herd-tone-problem">
            <span title=move || line.with(|(_, whole)| whole.clone())>{move || line.with(|(cut, _)| cut.clone())}</span>
            <button class="link" type="button" on:click=copy>"Copy"</button>
            <OutcomeNote outcome=copied.signal() />
        </p>
    }
}

/// One node's card: name, kind and network, its state with a meter for a syncing full node,
/// its state in the herd, a line of facts, and Open plus Start or Stop.
#[component]
fn NodeCard(node: NodeState) -> impl IntoView {
    let state = AppState::get();
    let summary = Memo::new(move |_| {
        let (now, woke_at) = (state.now.get(), state.woke_at.get());
        node.status.with(|status| {
            node.stats
                .with(|stats| summarize(status, stats.as_ref(), now, woke_at))
        })
    });
    let facts = move || {
        let running = node.status.with(|status| status.phase.is_active());
        node.stats.with(|stats| {
            stats
                .as_ref()
                .filter(|_| running)
                .map(|stats| format!("{} peers · height {}", stats.peers, thousands(stats.height)))
        })
    };
    let open = move |_| {
        state.selected.set(node);
        state.tab.set(Tab::Dashboard);
    };
    let can = move || node.status.with(controls);
    let toggle = move |_| {
        let starting = can().start;
        spawn_local(async move {
            let result = if starting {
                node.start().await
            } else {
                node.stop().await
            };
            if let Err(error) = result {
                state.backend_error.set(Some(error.to_string()));
            }
        });
    };
    let label = move || node.info.with(|info| info.name.clone());
    let herd = move || {
        let (network, id) = node.info.with(|info| (info.network, info.id.clone()));
        herd_view::node_state(state.herd_of(network).as_ref(), &id)
    };
    view! {
        <article
            class="card node-card"
            class:node-card-problem=move || summary.with(|s| s.tone == Tone::Problem)
            aria-label=label
        >
            <header class="node-card-head">
                <span
                    class=move || format!("status-dot {}", summary.with(|s| s.tone.class()))
                    aria-hidden="true"
                ></span>
                <div class="node-card-title">
                    <h3>{label}</h3>
                    {move || {
                        node.info.with(|info| {
                            view! { <ProgramChip kind=info.kind program=info.program.clone() /> }
                        })
                    }}
                </div>
                <span class="chip">{move || node.info.with(|info| info.kind.label())}</span>
            </header>
            <p class="node-card-state">{move || summary.with(|s| s.text.clone())}</p>
            {move || {
                summary
                    .with(|s| s.progress)
                    .map(|percent| {
                        view! {
                            <div
                                class="meter node-card-meter"
                                role="meter"
                                aria-label="Sync progress"
                                aria-valuemin="0"
                                aria-valuemax="100"
                                aria-valuenow=format!("{percent:.1}")
                            >
                                <div class="meter-fill" style:width=format!("{percent}%")></div>
                            </div>
                        }
                    })
            }}
            {move || {
                herd()
                    .map(|(word, sentence, tone)| {
                        view! {
                            <p class=format!("node-card-herd {}", tone.class()) title=sentence>
                                <span class="node-card-herd-label">"In the herd:"</span>
                                " "
                                <span class="herd-word">{word}</span>
                            </p>
                        }
                    })
            }}
            <p class="muted node-card-facts">{facts}</p>
            <div class="buttons node-card-actions">
                <button type="button" on:click=open>"Open"</button>
                <button
                    type="button"
                    disabled=move || {
                        let can = can();
                        !(can.start || can.stop)
                    }
                    on:click=toggle
                >
                    {move || if can().start { "Start" } else { "Stop" }}
                </button>
            </div>
        </article>
    }
}

/// The status document's alerts about `network` or about none (Zeal, a volume), newest first:
/// each one's time, and its text, which starts with its kind and names its node.
fn alert_rows(doc: &StatusDoc, network: Network) -> Vec<(String, String)> {
    let about = |alert: &&Alert| alert.network.is_none_or(|of| of == network);
    let row = |alert: &Alert| {
        let at = UNIX_EPOCH.checked_add(Duration::from_secs(alert.at));
        (
            local_datetime_short(at.unwrap_or(UNIX_EPOCH)),
            alert.text.clone(),
        )
    };
    doc.alerts.iter().rev().filter(about).map(row).collect()
}

/// The tab the alert list is on: the Overview, or the Dashboard when the shell has one node,
/// and so no Overview.
fn alerts_tab(herd: bool) -> Tab {
    if herd { Tab::Overview } else { Tab::Dashboard }
}

/// The newest alerts (docs/ALERTS.md) about the network shown, from the status document, asked
/// for at once and every [`ALERTS_EVERY`] while their tab ([`alerts_tab`]) is on screen.
#[component]
pub(crate) fn AlertList() -> impl IntoView {
    let state = AppState::get();
    let (doc, failing) = (RwSignal::new(None::<StatusDoc>), StoredValue::new(false));
    let shown = move || state.tab.get() == alerts_tab(state.herd()) && state.shown.get();
    let ask = move |_: &()| {
        spawn_local(async move {
            let result = api::get_status_doc(true).await;
            let was = failing.try_update_value(|f| std::mem::replace(f, result.is_err()));
            match result {
                Ok(new) => drop(doc.try_set(Some(new))),
                Err(error) if was == Some(false) => {
                    state
                        .backend_error
                        .set(Some(format!("Reading the alerts: {error}")));
                }
                Err(_) => {}
            }
        });
    };
    ask_while(
        Memo::new(move |_| shown().then_some(())),
        ALERTS_EVERY,
        ask,
        ask,
    );
    let rows = move || doc.with(|doc| Some(alert_rows(doc.as_ref()?, state.network.get())));
    let row = |(at, text)| view! { <li><span class="muted">{at}</span>" "{text}</li> };
    view! {
        <section class="card overview-table" aria-labelledby="overview-alerts">
            <h3 id="overview-alerts">"Alerts"</h3>
            {move || match rows() {
                None => view! { <p class="muted">"Reading the alerts…"</p> }.into_any(),
                Some(rows) if rows.is_empty() => view! { <p class="muted">"No alerts."</p> }.into_any(),
                Some(rows) => view! { <ul>{rows.into_iter().map(row).collect_view()}</ul> }.into_any(),
            }}
        </section>
    }
}

/// Every node's ports in one table, to spot a clash at a glance.
#[component]
fn PortsTable() -> impl IntoView {
    let state = AppState::get();
    let roles = [
        PortRole::P2p,
        PortRole::Rpc,
        PortRole::Metrics,
        PortRole::Health,
        PortRole::Quic,
    ];
    let port_of = |info: &NodeInfo, role: PortRole| {
        info.ports
            .iter()
            .find(|port| port.role == role)
            .map_or_else(|| "—".to_owned(), |port| port.port.to_string())
    };
    view! {
        <section class="card overview-table" aria-labelledby="overview-ports">
            <h3 id="overview-ports">"Ports"</h3>
            <table class="chart-table">
                <thead>
                    <tr>
                        <th scope="col">"Node"</th>
                        {roles.map(|role| view! { <th scope="col">{role.label()}</th> }).collect_view()}
                    </tr>
                </thead>
                <tbody>
                    {move || {
                        state
                            .scoped_nodes()
                            .into_iter()
                            .map(|node| {
                                let info = node.info.get();
                                view! {
                                    <tr>
                                        <td>{info.name.clone()}</td>
                                        {roles
                                            .map(|role| view! { <td>{port_of(&info, role)}</td> })
                                            .collect_view()}
                                    </tr>
                                }
                            })
                            .collect_view()
                    }}
                </tbody>
            </table>
        </section>
    }
}

/// Where each node keeps its data.
#[component]
fn FoldersTable() -> impl IntoView {
    let state = AppState::get();
    view! {
        <section class="card overview-table" aria-labelledby="overview-folders">
            <h3 id="overview-folders">"Data folders"</h3>
            <table class="chart-table">
                <thead>
                    <tr>
                        <th scope="col">"Node"</th>
                        <th scope="col">"Folder"</th>
                    </tr>
                </thead>
                <tbody>
                    {move || {
                        state
                            .scoped_nodes()
                            .into_iter()
                            .map(|node| {
                                let info = node.info.get();
                                view! {
                                    <tr>
                                        <td>{info.name.clone()}</td>
                                        <td class="overview-folder">{info.data_dir.clone()}</td>
                                    </tr>
                                }
                            })
                            .collect_view()
                    }}
                </tbody>
            </table>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        future::poll_fn,
        pin::pin,
        rc::Rc,
        task::{Context, Poll, Waker},
        time::UNIX_EPOCH,
    };

    use launcher_types::{NodeId, Phase, Status};

    use super::*;

    /// A shell with one node has no Overview, so its alerts are on its Dashboard.
    #[test]
    fn the_alert_list_is_on_a_tab_the_shell_shows() {
        assert_eq!(alerts_tab(false), Tab::Dashboard);
        assert_eq!(alerts_tab(true), Tab::Overview);
    }
    use crate::api::ApiError;

    /// A node named after its `id`, in `phase`.
    fn node_in(id: &str, phase: Phase) -> NodeState {
        let info = NodeInfo {
            id: NodeId::new(id).expect("the test's ids are valid slugs"),
            name: id.to_owned(),
            ..crate::node_state::placeholder()
        };
        let node = NodeState::new_at(info, UNIX_EPOCH);
        node.status.set(Status {
            phase,
            ..Status::default()
        });
        node
    }

    /// Bugs-deferred row 11 (S36 review): a node removed while Stop all waits on the nodes
    /// before it (each stop waits out its node's grace period) is skipped. Its state went with
    /// it, and a read of it panics, which in wasm stops the whole UI.
    #[test]
    fn stop_all_skips_a_node_removed_meanwhile() {
        let (a, b) = (
            node_in("zebrad-mainnet", Phase::Running),
            node_in("zebrad-mainnet-2", Phase::Running),
        );
        // Each stop is answered once `stopped` is set.
        let (asked, stopped) = (Rc::new(RefCell::new(Vec::new())), Rc::new(Cell::new(false)));
        let act = {
            let (asked, stopped) = (asked.clone(), stopped.clone());
            move |node: NodeState| {
                asked.borrow_mut().push(node.id());
                let stopped = stopped.clone();
                poll_fn(move |_| {
                    if stopped.get() {
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Pending
                    }
                })
            }
        };
        let banner = RwSignal::new(None);
        let mut run = pin!(run_each(vec![a, b], false, act, banner));
        let mut context = Context::from_waker(Waker::noop());

        assert!(
            run.as_mut().poll(&mut context).is_pending(),
            "a is stopping"
        );
        b.dispose();
        stopped.set(true);

        assert!(run.as_mut().poll(&mut context).is_ready());
        assert_eq!(*asked.borrow(), [a.id()], "b was skipped");
        assert_eq!(banner.get_untracked(), None);
    }

    /// S04 review: Start all starts the nodes side by side. A start waits for its node's RPC,
    /// up to 30 s, so starting them one after the other spawned the fourth of four slow nodes
    /// about 90 s after the first. A failure still goes to the banner under its node's name.
    #[test]
    fn start_all_starts_the_nodes_side_by_side() {
        let (a, b) = (
            node_in("zebrad-mainnet", Phase::Stopped),
            node_in("zebrad-mainnet-2", Phase::Stopped),
        );
        // Each start is answered once `answered` is set; a's fails.
        let (asked, answered) = (Rc::new(RefCell::new(Vec::new())), Rc::new(Cell::new(false)));
        let act = {
            let (asked, answered, failing) = (asked.clone(), answered.clone(), a.id());
            move |node: NodeState| {
                let id = node.id();
                asked.borrow_mut().push(id.clone());
                let (answered, fails) = (answered.clone(), id == failing);
                poll_fn(move |_| match (answered.get(), fails) {
                    (false, _) => Poll::Pending,
                    (true, true) => Poll::Ready(Err(ApiError("boom".to_owned()))),
                    (true, false) => Poll::Ready(Ok(())),
                })
            }
        };
        let banner = RwSignal::new(None);
        let mut run = pin!(run_each(vec![a, b], true, act, banner));
        let mut context = Context::from_waker(Waker::noop());

        assert!(run.as_mut().poll(&mut context).is_pending());
        assert_eq!(
            *asked.borrow(),
            [a.id(), b.id()],
            "b's start does not wait for a's"
        );
        answered.set(true);
        assert!(run.as_mut().poll(&mut context).is_ready());
        assert_eq!(
            banner.get_untracked().as_deref(),
            Some("zebrad-mainnet: boom")
        );
    }

    /// The alert list: the mock's alerts about the shown network, and those about no network
    /// (Zeal, a volume) on either, newest first, each with its time.
    #[test]
    fn the_alert_list_shows_the_mocks_alerts_of_the_network_newest_first() {
        let info = |id: &str, network| NodeInfo {
            id: NodeId::new(id).expect("a valid slug"),
            network,
            ..crate::node_state::placeholder()
        };
        let nodes = [
            info("zebrad-mainnet", Network::Mainnet),
            info("zakura-mainnet", Network::Mainnet),
            info("zebrad-testnet", Network::Testnet),
            info("zakura-testnet", Network::Testnet),
        ];
        let now = UNIX_EPOCH + Duration::from_secs(1_765_000_000);
        let mut doc = crate::mock::nodes::status_doc(&nodes, now);
        let disk = Alert {
            network: None,
            node: None,
            text: "DISK LOW /: 4 GB free of 500 GB".into(),
            ..doc.alerts[0].clone()
        };
        doc.alerts.push(disk);
        let texts = |network| {
            let rows = alert_rows(&doc, network);
            rows.into_iter().map(|(_, text)| text).collect::<Vec<_>>()
        };
        let unreachable = |id| {
            format!("UNREACHABLE {id}: Zeal's Running nodes on Testnet had no inbound peer in 6h")
        };
        assert_eq!(
            texts(Network::Testnet),
            [
                "DISK LOW /: 4 GB free of 500 GB".to_owned(),
                unreachable("zakura-testnet"),
                unreachable("zebrad-testnet"),
            ]
        );
        let mainnet = texts(Network::Mainnet);
        assert_eq!(mainnet.len(), 3, "{mainnet:?}");
        assert!(
            mainnet[1].starts_with("RECOVERED zebrad-mainnet"),
            "{mainnet:?}"
        );
        assert!(
            mainnet[2].starts_with("STALLED zebrad-mainnet"),
            "{mainnet:?}"
        );
        let stalled = now - Duration::from_secs(7_200);
        let rows = alert_rows(&doc, Network::Mainnet);
        assert_eq!(rows[2].0, crate::format::local_datetime_short(stalled));
    }

    /// S11 review: a new tip changes a split line's text, which rebuilt the line and threw away
    /// its "Copied" note, a held "Copy failed" and an open tooltip. The lines are keyed by
    /// place now, and each follows its text; one that is gone reads empty.
    #[test]
    fn a_split_line_follows_its_text_in_place() {
        Owner::new().with(|| {
            let split = |tip: &str| (format!("A (tip {tip}) and B"), format!("whole {tip}"));
            let lines = RwSignal::new(vec![split("1")]);
            let line = line_at(Memo::new(move |_| lines.get()), 0);
            assert_eq!(line.get_untracked(), split("1"));
            lines.set(vec![split("2")]);
            assert_eq!(line.get_untracked(), split("2"));
            lines.set(vec![]);
            assert_eq!(line.get_untracked(), Default::default());
        });
    }

    #[test]
    fn the_line_counts_running_and_stopped_nodes() {
        assert_eq!(herd_line(&[Phase::Running]), "1 node · 1 running");
        assert_eq!(
            herd_line(&[Phase::Running, Phase::Starting, Phase::Stopped]),
            "3 nodes · 2 running · 1 stopped"
        );
        assert_eq!(
            herd_line(&[Phase::Stopped, Phase::Stopped]),
            "2 nodes · 2 stopped"
        );
    }
}

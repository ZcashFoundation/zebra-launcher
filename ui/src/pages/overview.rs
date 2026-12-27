//! The Overview of the network shown (docs/MULTI-NODE.md, "Overview"): how its nodes are doing
//! and what they cost. A header line counts them and says whether they agree; the problems strip
//! names what is wrong ([`problems`]); the Now table gives each node's figures and their total
//! with Zeal's ([`table`]); one chart shows them over time ([`overlay`]). The sidebar opens it,
//! and the window opens on it.

mod common;
mod overlay;
mod problems;
mod table;

use std::time::Duration;

use launcher_types::{Phase, herd::HerdState, status::StatusDoc};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api::{self, ApiResult},
    app::{AppState, Tab},
    backend,
    format::controls,
    herd_view,
    node_state::NodeState,
    pages::dashboard::ask_while,
};
use launcher_types::thousands;

pub use common::CommonRange;
pub use table::{Group, NodeTable};

/// How often the Overview, or the Performance page, asks for the status document while shown.
const DOC_EVERY: Duration = Duration::from_secs(30);

/// "2 running · 1 restarting · 1 failed · 1 stopped": how the nodes are doing, each count only
/// when there are some. Running counts the ones starting; restarting, the ones in crash backoff;
/// stopped, the ones stopping.
pub fn count_line(phases: &[Phase]) -> String {
    let count = |of: fn(&Phase) -> bool| phases.iter().filter(|phase| of(phase)).count();
    let counts = [
        (
            count(|p| matches!(p, Phase::Starting | Phase::Running)),
            "running",
        ),
        (count(|p| matches!(p, Phase::Backoff { .. })), "restarting"),
        (count(|p| matches!(p, Phase::Failed { .. })), "failed"),
        (
            count(|p| matches!(p, Phase::Stopped | Phase::Stopping)),
            "stopped",
        ),
    ];
    let counts = counts.into_iter().filter(|(n, _)| *n > 0);
    let parts: Vec<_> = counts.map(|(n, word)| format!("{n} {word}")).collect();
    parts.join(" · ")
}

/// What the header adds about the herd: "agree on 2,500,001" while the nodes agree, else its
/// state in a few words (the problems strip has the sentence); nothing without a herd or while
/// it checks (the Sync column says how far each node is).
pub fn herd_part(view: Option<&launcher_types::herd::HerdView>) -> Option<String> {
    let shown = view.filter(|view| !matches!(view.state, HerdState::Off | HerdState::Checking))?;
    match (shown.state, shown.top.as_ref()) {
        (HerdState::Agreed, Some(top)) => {
            Some(format!("agree on {}", thousands(u64::from(top.height))))
        }
        _ => herd_view::tab_state(view),
    }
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
    // One poll of the document for the strip and the table.
    let doc = status_doc(Memo::new(move |_| {
        (state.tab.get() == Tab::Overview && state.shown.get()).then_some(())
    }));
    // The page is built again only when the network has nodes again or none.
    let empty = Memo::new(move |_| state.scoped_nodes().is_empty());
    let herd = move || state.herd_of(state.network.get());
    let line = move || {
        let phases: Vec<_> = state
            .scoped_nodes()
            .iter()
            .map(|node| node.status.with(|status| status.phase.clone()))
            .collect();
        let herd = herd();
        let parts = [Some(count_line(&phases)), herd_part(herd.as_ref())];
        let parts: Vec<String> = parts
            .into_iter()
            .flatten()
            .filter(|p| !p.is_empty())
            .collect();
        parts.join(" · ")
    };
    let glyph = move || {
        let glyph = herd_view::glyph(herd().as_ref())?;
        Some(view! { <span class=glyph.class() aria-hidden="true">{glyph.symbol()}" "</span> })
    };
    // The live region speaks only of a change of the herd's state, never the sentence the
    // header already shows.
    let spoken = Memo::new(move |previous| {
        let last =
            previous.and_then(|(said, _): &(Option<herd_view::Announcement>, _)| said.as_ref());
        problems::spoken(previous, herd_view::announcement(last, herd().as_ref()))
    });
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
    let page = move || {
        if !empty.get() {
            return view! {
                <div class="overview-head">
                    <p class="overview-line">{glyph}{line}</p>
                    {backend::can_write().then(|| view! {
                        <div class="buttons">
                            <button type="button" on:click=move |_| run_all(true)>"Start all"</button>
                            <button type="button" on:click=move |_| run_all(false)>"Stop all"</button>
                        </div>
                    })}
                </div>
                <problems::Problems doc />
                <table::NowTable doc />
                <overlay::Overlay />
            }
            .into_any();
        }
        let network = state.network.get();
        view! {
            <div class="card overview-empty">
                <p>{format!("No {} nodes yet.", network.as_str())}</p>
                {backend::can_write().then(|| view! {
                    <button
                        type="button"
                        class="primary"
                        title=move || state.add_refused()
                        disabled=move || state.add_refused().is_some()
                        on:click=move |_| on_add.run(())
                    >
                        {format!("Add a {} node", network.as_str())}
                    </button>
                })}
            </div>
        }
        .into_any()
    };
    view! {
        <div class="overview">
            <span class="visually-hidden" role="status">{move || spoken.with(|(_, said)| said.clone())}</span>
            {page}
        </div>
    }
}

/// The status document, asked for at once and every [`DOC_EVERY`] while `wanted`.
pub(crate) fn status_doc(wanted: Memo<Option<()>>) -> RwSignal<Option<StatusDoc>> {
    let state = AppState::get();
    let (doc, failing) = (RwSignal::new(None::<StatusDoc>), StoredValue::new(false));
    let ask = move |_: &()| {
        spawn_local(async move {
            let result = api::get_status_doc(true).await;
            let was = failing.try_update_value(|f| std::mem::replace(f, result.is_err()));
            match result {
                Ok(new) => drop(doc.try_set(Some(new))),
                Err(error) if was == Some(false) => {
                    state
                        .backend_error
                        .set(Some(format!("Reading the status document: {error}")));
                }
                Err(_) => {}
            }
        });
    };
    ask_while(wanted, DOC_EVERY, ask, ask);
    doc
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

    use launcher_types::{Network, NodeId, NodeInfo, Phase, Status};

    use super::*;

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

    #[test]
    fn the_line_counts_running_and_stopped_nodes() {
        assert_eq!(count_line(&[Phase::Running]), "1 running");
        assert_eq!(
            count_line(&[Phase::Running, Phase::Starting, Phase::Stopped]),
            "2 running · 1 stopped"
        );
        assert_eq!(count_line(&[Phase::Stopped, Phase::Stopped]), "2 stopped");
        // R39 (review wave): a failed node read as stopped, and one in crash backoff as
        // running, hiding both failures.
        let failed = Phase::Failed {
            class: launcher_types::ExitClass::Crash,
        };
        let backoff = Phase::Backoff {
            until: UNIX_EPOCH,
            crashes: 1,
        };
        assert_eq!(
            count_line(&[Phase::Running, failed, backoff]),
            "1 running · 1 restarting · 1 failed"
        );
    }

    /// The header says "agree on" the top while the herd agrees, its state in words otherwise,
    /// and nothing without a herd.
    #[test]
    fn the_header_says_where_the_herd_agrees() {
        use launcher_types::herd::{BlockRef, HerdView};
        let off = HerdView::off(Network::Mainnet, UNIX_EPOCH);
        assert_eq!(herd_part(Some(&off)), None);
        assert_eq!(herd_part(None), None);
        let checking = HerdView {
            state: HerdState::Checking,
            ..off.clone()
        };
        assert_eq!(herd_part(Some(&checking)), None);
        let agreed = HerdView {
            state: HerdState::Agreed,
            level: launcher_types::Level::Healthy,
            top: Some(BlockRef {
                height: 2_500_001,
                hash: "00ab".into(),
            }),
            ..off.clone()
        };
        assert_eq!(
            herd_part(Some(&agreed)).as_deref(),
            Some("agree on 2,500,001")
        );
        let split = HerdView {
            state: HerdState::Split,
            level: launcher_types::Level::Problem,
            ..agreed
        };
        assert_eq!(
            herd_part(Some(&split)).as_deref(),
            Some("Problem: the nodes disagree")
        );
    }
}

//! The sidebar, for any number of nodes (docs/MULTI-NODE.md): a tab for each network with
//! nodes, which scopes the whole window to it, the overview and, with two nodes or more there,
//! the Performance page, that network's nodes with a status dot and one fact each, adding a
//! node, and the pages that are not about one node.

use launcher_types::{Network, NodeInfo};
use leptos::prelude::*;

use crate::{
    app::{AppState, Tab},
    backend,
    charts::widgets::focus_sibling,
    components::{nav::badge_class, zebrad_channel::program_tag},
    format::shortcut_label,
    herd_view,
    node_state::NodeState,
    node_summary::summarize,
};

/// The networks in the order the sidebar lists them.
const NETWORKS: [Network; 2] = [Network::Mainnet, Network::Testnet];

/// Whether the sidebar lists `network`'s tab: when it has nodes, or is the one shown (no node at
/// all). A network without nodes is reached by adding one there.
fn lists_network(count: usize, shown: bool) -> bool {
    count > 0 || shown
}

/// The network `by` places from `network` in the sidebar's order, wrapping around: where the
/// arrow keys move the network choice, if that network's tab is listed ([`lists_network`]).
fn step_network(network: Network, by: i32) -> Network {
    let len = NETWORKS.len() as i32;
    let index = NETWORKS
        .iter()
        .position(|candidate| *candidate == network)
        .unwrap_or(0) as i32;
    NETWORKS[(index + by).rem_euclid(len) as usize]
}

/// A network choice's name and tooltip, which the folded rail shows only as a letter:
/// "Testnet · 1 node", "Mainnet · 4 nodes".
fn network_label(network: Network, count: usize) -> String {
    match count {
        1 => format!("{} · 1 node", network.as_str()),
        count => format!("{} · {count} nodes", network.as_str()),
    }
}

/// What a node is called in the sidebar, under its network's tab: a default name without
/// its network ("Zebra", "Zebra 2"), any other name as it is.
pub fn short_name(info: &NodeInfo) -> String {
    match info
        .name
        .strip_prefix(&NodeInfo::default_name(info.kind, info.network))
    {
        Some(rest) => format!("{}{rest}", info.kind.label()),
        None => info.name.clone(),
    }
}

/// A page item's icon: a 16-unit outline in `currentColor`, the only thing the folded rail
/// shows of the item, so it carries the item's name as its title there.
fn page_icon(path: &'static str) -> impl IntoView {
    view! {
        <svg class="side-icon" viewBox="0 0 16 16" aria-hidden="true">
            <path d=path />
        </svg>
    }
}

const OVERVIEW_ICON: &str =
    "M2.5 2.5h4.5v4.5H2.5zM9 2.5h4.5v4.5H9zM2.5 9h4.5v4.5H2.5zM9 9h4.5v4.5H9z";
const PERFORMANCE_ICON: &str = "M8 3.5a5 5 0 1 1 0 10 5 5 0 1 1 0-10zM8 8.5l2.5-2.5M6.5 1.5h3";
const GRAFANA_ICON: &str = "M2 13.5h12M3 11l3-4 3 2.5 4-6";
const SETTINGS_ICON: &str = "M8 5.5a2.5 2.5 0 1 1 0 5 2.5 2.5 0 1 1 0-5zM8 1.5v2M8 12.5v2M1.5 8h2M12.5 8h2M3.4 3.4l1.4 1.4M11.2 11.2l1.4 1.4M12.6 3.4l-1.4 1.4M4.8 11.2l-1.4 1.4";

#[component]
pub fn Sidebar(#[prop(into)] on_add: Callback<()>) -> impl IntoView {
    let state = AppState::get();
    let mac = crate::components::nav::is_mac();
    // The page's name, and its shortcut if it has one ([`Tab::number`]).
    let tooltip = move |tab: Tab| match tab.number() {
        Some(number) => format!("{} ({})", tab.label(), shortcut_label(number, mac)),
        None => tab.label().to_owned(),
    };
    let page_item = move |tab: Tab, icon: &'static str| {
        view! {
            <button
                type="button"
                class="side-item side-page"
                class:active=move || state.tab.get() == tab
                aria-current=move || (state.tab.get() == tab).then_some("page")
                title=tooltip(tab)
                on:click=move |_| state.tab.set(tab)
            >
                {page_icon(icon)}
                <span class="side-label">{tab.label()}</span>
                {move || {
                    tab.badge(&state).map(|badge| {
                        view! {
                            <span class=badge_class(badge) role="img" aria-label=badge.label()>
                                {badge.text()}
                            </span>
                        }
                    })
                }}
            </button>
        }
    };
    let scoped = move || state.scoped_nodes();
    let running = move || {
        let nodes = scoped();
        let running = nodes
            .iter()
            .filter(|node| node.status.with(|status| status.phase.is_active()))
            .count();
        format!("{running}/{}", nodes.len())
    };
    let list = move || {
        let nodes = scoped();
        if nodes.is_empty() {
            return view! {
                <p class="side-empty muted">
                    {format!("No {} nodes yet.", state.network.get().as_str())}
                </p>
            }
            .into_any();
        }
        view! {
            <div class="side-group" role="group" aria-label=move || state.network.get().as_str()>
                {nodes.into_iter().map(|node| view! { <NodeItem node /> }).collect_view()}
            </div>
        }
        .into_any()
    };
    // The network choice is a radio group: it scopes the whole window rather than showing a
    // panel of its own. Tab reaches the chosen network only; the arrow keys choose the other.
    let network_tab = move |network: Network| {
        let selected = move || state.network.get() == network;
        let count = move || state.nodes_on(network).len();
        let herd = move || state.herd_of(network);
        // The herd joins the name and tooltip, since the folded rail shows only a letter and
        // the glyph: its state in the name, which must not change with every block, and its
        // sentence in the tooltip.
        let label = move || {
            let mut label = network_label(network, count());
            if let Some(part) = herd_view::tab_state(herd().as_ref()) {
                label.push_str(&format!(" · {part}"));
            }
            label
        };
        let title = move || {
            let mut title = network_label(network, count());
            if let Some(part) = herd_view::tab_part(herd().as_ref()) {
                title.push_str(&format!(" · {part}"));
            }
            title
        };
        let glyph = move || herd_view::glyph(herd().as_ref());
        let listed = move |network: Network| {
            lists_network(
                state.nodes_on(network).len(),
                state.network.get() == network,
            )
        };
        view! {
            <button
                type="button"
                role="radio"
                hidden=move || !listed(network)
                class="net-tab"
                class:net-tab-testnet=network == Network::Testnet
                class:active=selected
                aria-checked=move || selected().to_string()
                tabindex=move || if selected() { "0" } else { "-1" }
                aria-label=label
                title=title
                on:click=move |_| state.network.set(network)
                on:keydown=move |event: web_sys::KeyboardEvent| {
                    let by = match event.key().as_str() {
                        "ArrowRight" | "ArrowDown" => 1,
                        "ArrowLeft" | "ArrowUp" => -1,
                        _ => return,
                    };
                    event.prevent_default();
                    let next = step_network(network, by);
                    if next != network && listed(next) {
                        state.network.set(next);
                        focus_sibling(&event, by);
                    }
                }
            >
                <span class="net-tab-name">{network.as_str()}</span>
                <span class="net-tab-short" aria-hidden="true">{&network.as_str()[..1]}</span>
                <span class="net-tab-count">{count}</span>
                {move || {
                    glyph()
                        .map(|glyph| {
                            view! {
                                <span class=glyph.class() aria-hidden="true">{glyph.symbol()}</span>
                            }
                        })
                }}
            </button>
        }
    };
    view! {
        <nav class="sidebar" aria-label="Nodes and pages">
            <div class="brand sidebar-brand">
                <img class="brand-icon" src="/64x64.png" alt="" width="64" height="64" />
                <span class="brand-name">"Zeal"</span>
            </div>
            <div class="net-tabs" role="radiogroup" aria-label="Network">
                {NETWORKS.map(network_tab).collect_view()}
            </div>
            <button
                type="button"
                class="side-item side-page"
                class:active=move || state.tab.get() == Tab::Overview
                aria-current=move || (state.tab.get() == Tab::Overview).then_some("page")
                title=tooltip(Tab::Overview)
                on:click=move |_| state.tab.set(Tab::Overview)
            >
                {page_icon(OVERVIEW_ICON)}
                <span class="side-label">"Overview"</span>
                <span class="side-fact" title="Nodes running">{running}</span>
            </button>
            // Two nodes or more on the network to compare ([`Tab::or_home`]).
            {move || {
                let compared = state.scoped_nodes().len() >= 2;
                compared.then(|| page_item(Tab::Performance, PERFORMANCE_ICON))
            }}
            {list}
            {backend::can_write().then(|| view! {
                <button
                    type="button"
                    class="side-item side-add"
                    title=move || state.add_refused().unwrap_or_else(|| "Add node".to_owned())
                    disabled=move || state.add_refused().is_some()
                    on:click=move |_| on_add.run(())
                >
                    <span class="side-plus" aria-hidden="true">"+"</span>
                    <span class="side-label">"Add node"</span>
                </button>
            })}
            <div class="side-spacer"></div>
            {Tab::Grafana.visible(backend::get()).then(|| page_item(Tab::Grafana, GRAFANA_ICON))}
            {page_item(Tab::Settings, SETTINGS_ICON)}
        </nav>
    }
}

/// What a node's problem badge counts: its warnings and errors since its Logs page was looked
/// at ([`NodeState::unseen_problems`]).
fn problems_title(count: u32) -> String {
    match count {
        1 => "1 warning or error since you looked at its logs".to_owned(),
        count => format!("{count} warnings or errors since you looked at its logs"),
    }
}

/// One node in the sidebar: its status dot, name and one fact. Picking it shows its pages.
#[component]
fn NodeItem(node: NodeState) -> impl IntoView {
    let state = AppState::get();
    let summary = Memo::new(move |_| {
        let (now, woke_at) = (state.now.get(), state.woke_at.get());
        node.status.with(|status| {
            node.stats
                .with(|stats| summarize(status, stats.as_ref(), now, woke_at))
        })
    });
    let active = move || state.node() == node && state.tab.get().is_node_tab();
    let pick = move |_| {
        state.selected.set(node);
        if !state.tab.get_untracked().is_node_tab() {
            state.tab.set(Tab::Dashboard);
        }
    };
    let unseen = move || node.unseen_problems();
    // The name with the state and any new problems: what the folded rail, which shows only
    // the dot, offers as the item's name and tooltip.
    let described = move || {
        let name = node
            .info
            .with(|info| format!("{} · {}", info.name, program_tag(&info.program)));
        let mut text = format!("{} · {}", name, summary.with(|s| s.text.clone()));
        let (network, id) = node.info.with(|info| (info.network, info.id.clone()));
        if let Some(part) = herd_view::title_part(state.herd_of(network).as_ref(), &id) {
            text.push_str(&format!(" · {part}"));
        }
        // The warnings and errors since its Logs page was looked at
        // ([`NodeState::unseen_problems`]).
        if unseen() > 0 {
            text.push_str(&format!(" · {}", problems_title(unseen())));
        }
        text
    };
    view! {
        <button
            type="button"
            class="side-item side-node"
            class:active=active
            aria-current=move || active().then_some("page")
            title=described
            aria-label=described
            on:click=pick
        >
            <span
                class=move || format!("status-dot {}", summary.with(|s| s.tone.class()))
                aria-hidden="true"
            ></span>
            <span class="side-label">{move || node.info.with(short_name)}</span>
            <span class="side-fact">
                {move || summary.with(|s| s.short.clone())}
            </span>
            {move || {
                let count = unseen();
                (count > 0)
                    .then(|| {
                        view! {
                            <span
                                class="tab-badge tab-badge-count"
                                title=problems_title(count)
                                aria-hidden="true"
                            >
                                {count}
                            </span>
                        }
                    })
            }}
        </button>
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::{NodeId, NodeKind, NodeProgram};

    use super::*;

    fn info(name: &str) -> NodeInfo {
        NodeInfo {
            id: NodeId::new("zebrad-mainnet").unwrap(),
            name: name.into(),
            kind: NodeKind::Zebrad,
            network: Network::Mainnet,
            data_dir: String::new(),
            own_folder: None,
            ports: Vec::new(),
            program: NodeProgram::Bundled,
            autostart: true,
            stop_grace_secs: 60,
        }
    }

    #[test]
    fn a_default_name_shortens_to_the_kind() {
        assert_eq!(short_name(&info("Zebra · Mainnet")), "Zebra");
        assert_eq!(short_name(&info("Zebra · Mainnet 2")), "Zebra 2");
        assert_eq!(short_name(&info("Archive node")), "Archive node");
    }

    #[test]
    fn the_arrow_keys_move_the_network_choice_around() {
        use Network::{Mainnet, Testnet};
        assert_eq!(step_network(Mainnet, 1), Testnet);
        assert_eq!(step_network(Testnet, -1), Mainnet);
        // Past either end, the choice wraps.
        assert_eq!(step_network(Testnet, 1), Mainnet);
        assert_eq!(step_network(Mainnet, -1), Testnet);
    }

    /// Simplify review: a network without nodes had a tab of its own, which showed an empty
    /// overview; a node is added there from Add node.
    #[test]
    fn only_a_network_with_nodes_or_the_one_shown_has_a_tab() {
        assert!(lists_network(2, false));
        assert!(
            lists_network(0, true),
            "a server with no node shows its empty overview"
        );
        assert!(!lists_network(0, false));
    }

    #[test]
    fn the_problem_badge_says_what_it_counts() {
        assert_eq!(
            problems_title(1),
            "1 warning or error since you looked at its logs"
        );
        assert_eq!(
            problems_title(3),
            "3 warnings or errors since you looked at its logs"
        );
    }

    #[test]
    fn a_network_choice_counts_its_nodes() {
        assert_eq!(network_label(Network::Testnet, 1), "Testnet · 1 node");
        assert_eq!(network_label(Network::Mainnet, 4), "Mainnet · 4 nodes");
        assert_eq!(network_label(Network::Testnet, 0), "Testnet · 0 nodes");
    }
}

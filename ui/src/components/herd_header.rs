//! The header row beside the sidebar, for any number of nodes: on a node's pages, the node (its
//! status, name, kind, channel and network) and its tabs; on the overview and the Performance
//! page, the page's name and the network; on the launcher's own pages, the page's name. The
//! launcher's version and Sign out end it.

use leptos::prelude::*;

use crate::{
    app::{AppState, Tab},
    backend,
    components::{
        nav::{badge_class, focus_tab, is_mac, network_class, tab_for_key_in},
        zebrad_channel::ProgramChip,
    },
    format::{shortcut_label, version_tag},
    node_summary::summarize,
    pages::sign_in::SignOut,
};

/// The tabs a node offers: Docs only with offline documentation, which Zeal has for its bundled
/// zebrad (`bundled`, the node's program has a channel).
fn node_tabs(bundled: bool) -> Vec<Tab> {
    Tab::NODE
        .into_iter()
        .filter(|tab| bundled || *tab != Tab::Docs)
        .collect()
}

/// Whether the header of a page not about one node names the network: the overview and the
/// Performance page are about one; Grafana and Settings are the launcher's own.
fn names_network(tab: Tab) -> bool {
    matches!(tab, Tab::Overview | Tab::Performance)
}

/// Whether the node runs a bundled zebrad, which has offline documentation, where the backend
/// shows it ([`Tab::visible`]).
fn bundled(node: &crate::node_state::NodeState) -> bool {
    Tab::Docs.visible(backend::get()) && node.info.with(|info| info.program.channel().is_some())
}

#[component]
pub fn HerdHeader() -> impl IntoView {
    let state = AppState::get();
    let node = move || state.node();
    let mac = is_mac();
    // A node without a Docs tab shows its dashboard when picked from it.
    Effect::new(move |_| {
        let tabs = node_tabs(bundled(&state.node()));
        if !tabs.contains(&state.tab.get()) && state.tab.get().is_node_tab() {
            state.tab.set(Tab::Dashboard);
        }
    });
    let summary = Memo::new(move |_| {
        let (now, woke_at) = (state.now.get(), state.woke_at.get());
        let node = state.node();
        node.status.with(|status| {
            node.stats
                .with(|stats| summarize(status, stats.as_ref(), now, woke_at))
        })
    });
    let version = move || {
        state
            .update
            .with(|info| info.as_ref().map(|info| version_tag(&info.current_version)))
    };
    let title = move || {
        let tab = state.tab.get();
        if tab.is_node_tab() {
            let node = node();
            view! {
                <div class="herd-title">
                    <span
                        class=move || format!("status-dot {}", summary.with(|s| s.tone.class()))
                        aria-hidden="true"
                    ></span>
                    <h1>{move || node.info.with(|info| info.name.clone())}</h1>
                    <span class="chip">{move || node.info.with(|info| info.kind.label())}</span>
                    {move || {
                        node.info.with(|info| {
                            view! { <ProgramChip kind=info.kind program=info.program.clone() /> }
                        })
                    }}
                    <span class=move || node.info.with(|info| network_class(info.network))>
                        {move || node.info.with(|info| info.network.as_str())}
                    </span>
                </div>
                <nav class="tabs" role="tablist" aria-label="Node pages">
                    {node_tabs(bundled(&node))
                        .into_iter()
                        .map(|tab| {
                            let selected = move || state.tab.get() == tab;
                            let keydown = move |event: web_sys::KeyboardEvent| {
                                let tabs = node_tabs(bundled(&node));
                                let Some(next) = tab_for_key_in(&tabs, tab, &event.key()) else {
                                    return;
                                };
                                event.prevent_default();
                                state.tab.set(next);
                                focus_tab(next);
                            };
                            view! {
                                <button
                                    type="button"
                                    role="tab"
                                    id=tab.button_id()
                                    class="tab"
                                    class:active=selected
                                    aria-selected=move || selected().to_string()
                                    aria-controls=tab.page_id()
                                    tabindex=move || if selected() { "0" } else { "-1" }
                                    title=tab.number().map(|number| shortcut_label(number, mac))
                                    on:click=move |_| state.tab.set(tab)
                                    on:keydown=keydown
                                >
                                    {tab.label()}
                                    {move || {
                                        tab.badge(&state).map(|badge| {
                                            view! {
                                                <span
                                                    class=badge_class(badge)
                                                    role="img"
                                                    aria-label=badge.label()
                                                >
                                                    {badge.text()}
                                                </span>
                                            }
                                        })
                                    }}
                                </button>
                            }
                        })
                        .collect_view()}
                </nav>
            }
            .into_any()
        } else {
            let network = names_network(tab).then(|| state.network.get());
            view! {
                <div class="herd-title">
                    <h1>{tab.label()}</h1>
                    {network.map(|network| view! { <span class=network_class(network)>{network.as_str()}</span> })}
                </div>
                <div class="tabs"></div>
            }
            .into_any()
        }
    };
    view! {
        <div class="nav-bar herd-header">
            {title}
            <div class="nav-meta">
                <span class="launcher-version muted" title="Zeal version">
                    {version}
                </span>
                <SignOut />
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M4 review: a Zakura node had no Configure tab, though Configure edits its zakura.toml,
    /// and a zebrad node on a release or a picked file had a Docs tab Zeal has nothing for.
    #[test]
    fn every_node_has_configure_and_only_a_bundled_zebrad_offline_docs() {
        assert_eq!(
            node_tabs(true),
            [
                Tab::Dashboard,
                Tab::Peers,
                Tab::Logs,
                Tab::Configure,
                Tab::Docs,
                Tab::NodeSettings
            ]
        );
        assert_eq!(
            node_tabs(false),
            [
                Tab::Dashboard,
                Tab::Peers,
                Tab::Logs,
                Tab::Configure,
                Tab::NodeSettings
            ]
        );
    }

    /// S12 review: the Performance page, scoped to the network shown like the overview, named no
    /// network in its header.
    #[test]
    fn the_overview_and_the_performance_page_name_the_network() {
        assert!(names_network(Tab::Overview));
        assert!(names_network(Tab::Performance));
        assert!(!names_network(Tab::Grafana));
        assert!(!names_network(Tab::Settings));
    }

    #[test]
    fn node_tabs_keep_the_arrow_key_order() {
        let tabs = node_tabs(true);
        assert_eq!(
            tab_for_key_in(&tabs, Tab::Configure, "ArrowRight"),
            Some(Tab::Docs)
        );
        assert_eq!(
            tab_for_key_in(&tabs, Tab::NodeSettings, "ArrowRight"),
            Some(Tab::Dashboard)
        );
        assert_eq!(
            tab_for_key_in(&tabs, Tab::Docs, "End"),
            Some(Tab::NodeSettings)
        );
    }
}

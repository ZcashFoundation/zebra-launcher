//! The banner for a zebrad left behind by an earlier launcher run of the selected node, with a
//! button that terminates it and starts the node. It names the node's program (zakurad for a
//! Zakura node).

use launcher_types::{NodeKind, StaleProcessInfo};
use leptos::{prelude::*, task::spawn_local};

use crate::{api, app::AppState, backend, components::node_commands::NodeCommands};

/// What the banner says of `stale`, the earlier run's program still holding a node of `kind`.
/// The program is named from the kind, not through `format::named`, which would rename a
/// `zebrad` in the binary's path.
pub fn stale_text(stale: &StaleProcessInfo, kind: NodeKind) -> String {
    format!(
        "A {} from an earlier launcher run is still running (pid {}, {}), so the launcher cannot start its own. ",
        kind.program(),
        stale.pid,
        stale.binary,
    )
}

#[component]
pub fn StaleBanner() -> impl IntoView {
    let state = AppState::get();
    // Per node: several nodes come back stale after a launcher crash.
    let commands = RwSignal::new(NodeCommands::<String>::default());
    let busy = move || commands.with(|commands| commands.is_busy(&state.node().id()));
    let error = move || commands.with(|commands| commands.outcome(&state.node().id()).cloned());

    let kill_and_start = move |_| {
        let node = state.node_untracked().id();
        commands.update(|commands| commands.begin(&node));
        spawn_local(async move {
            let failure = api::start_node_killing_stale(&node)
                .await
                .err()
                .map(|failure| format!("Could not stop it and start: {failure}"));
            commands.update(|commands| commands.end(&node, failure));
        });
    };

    move || {
        let text = state
            .node()
            .status
            .with(|status| (status.stale.as_ref()).map(|stale| stale_text(stale, status.kind)))?;
        Some(view! {
            <div class="banner banner-warn" role="alert">
                <span>{text}</span>
                {backend::can_write().then(|| view! {
                    <button class="primary" disabled=busy on:click=kill_and_start>
                        {move || if busy() { "Stopping it…" } else { "Stop it and start" }}
                    </button>
                })}
                {move || error().map(|error| view! { <span class="error">{error}</span> })}
            </div>
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sweep 4 V19: the banner said "A zebrad from an earlier launcher run" for a Zakura node,
    /// beside its verdict's "An earlier zakurad is still running".
    #[test]
    fn the_banner_names_the_nodes_program() {
        let stale = StaleProcessInfo {
            pid: 4242,
            binary: "/opt/zakura/zakurad".to_owned(),
        };
        assert_eq!(
            stale_text(&stale, NodeKind::Zakura),
            "A zakurad from an earlier launcher run is still running (pid 4242, /opt/zakura/zakurad), so the launcher cannot start its own. "
        );
        let stale = StaleProcessInfo {
            pid: 7,
            binary: "/opt/zebrad".to_owned(),
        };
        assert_eq!(
            stale_text(&stale, NodeKind::Zebrad),
            "A zebrad from an earlier launcher run is still running (pid 7, /opt/zebrad), so the launcher cannot start its own. "
        );
    }
}

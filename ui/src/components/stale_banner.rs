//! The banner for a zebrad left behind by an earlier launcher run of the selected node, with a
//! button that terminates it and starts the node.

use leptos::{prelude::*, task::spawn_local};

use crate::{api, app::AppState, components::node_commands::NodeCommands};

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
        let stale = state.node().status.with(|status| status.stale.clone())?;
        Some(view! {
            <div class="banner banner-warn" role="alert">
                <span>
                    {format!(
                        "A zebrad from an earlier launcher run is still running (pid {}, {}), so the launcher cannot start its own. ",
                        stale.pid,
                        stale.binary,
                    )}
                </span>
                <button class="primary" disabled=busy on:click=kill_and_start>
                    {move || if busy() { "Stopping it…" } else { "Stop it and start" }}
                </button>
                {move || error().map(|error| view! { <span class="error">{error}</span> })}
            </div>
        })
    }
}

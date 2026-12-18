//! "Reset to managed defaults": replaces the node's configuration file (`zebrad.toml`, or a
//! Zakura node's `zakura.toml`) with the minimal file the launcher writes, after a confirmation. Used on the Configure page and in the post-update recovery
//! panel.

use launcher_types::NodeId;
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api, app::AppState, backend, components::node_commands::NodeCommands,
    format::data_change_allowed, node_state::NodeState,
};

/// Whether the reset confirmation opened for `confirming` shows, and acts, while `selected` is
/// the selected node: only for the node it was opened for. The pages stay mounted while the
/// user picks another node.
pub fn confirmation_open(confirming: Option<&NodeId>, selected: &NodeId) -> bool {
    confirming == Some(selected)
}

/// The reset button, its confirmation and the outcome, for `node`, or the selected node when
/// it is not given. The backend only resets while the node is stopped or failed, so the button
/// is disabled otherwise. A reset bumps [`NodeState::config_changed`] of the node; `disabled`
/// blocks the button while the caller is busy (an edit or a save in progress). A website viewer
/// gets nothing.
#[component]
pub fn ResetConfigButton(
    #[prop(into, optional)] disabled: Signal<bool>,
    #[prop(optional)] node: Option<NodeState>,
) -> impl IntoView {
    let state = AppState::get();
    // The node it resets, tracked, and untracked for the handlers.
    let target = move || node.unwrap_or_else(|| state.node());
    let target_untracked = move || node.unwrap_or_else(|| state.node_untracked());
    let allowed = move || {
        target()
            .status
            .with(|status| data_change_allowed(&status.phase))
    };
    let file = move || target().info.with(|info| info.kind.config_file());
    // The node the confirmation was opened for, and each node's reset and outcome.
    let confirming = RwSignal::new(None::<NodeId>);
    let commands = RwSignal::new(NodeCommands::<Result<String, String>>::default());
    let busy = move || commands.with(|commands| commands.is_busy(&target().id()));
    let open = move || {
        let selected = target().id();
        confirming.with(|confirming| confirmation_open(confirming.as_ref(), &selected))
    };

    let reset = move |_| {
        let node = target_untracked();
        let id = node.id();
        let open =
            confirming.with_untracked(|confirming| confirmation_open(confirming.as_ref(), &id));
        if !open || commands.with_untracked(|commands| commands.is_busy(&id)) {
            return;
        }
        commands.update(|commands| commands.begin(&id));
        spawn_local(async move {
            let result = match api::reset_config(&id).await {
                Ok(document) => {
                    let message = format!(
                        "Reset. The previous file is kept as {}.before-reset.",
                        document.path
                    );
                    node.config_changed.update(|n| *n += 1);
                    Ok(message)
                }
                Err(error) => Err(format!("Could not reset the config: {error}")),
            };
            commands.update(|commands| commands.end(&id, Some(result)));
            confirming.update(|confirming| {
                if confirming.as_ref() == Some(&id) {
                    *confirming = None;
                }
            });
        });
    };

    backend::can_write().then(|| view! {
        <div class="reset-config">
            <div class="buttons">
                <button
                    type="button"
                    class="reset-config-start"
                    disabled=move || busy() || open() || disabled.get() || !allowed()
                    on:click=move |_| {
                        let id = target_untracked().id();
                        commands.update(|commands| commands.clear(&id));
                        confirming.set(Some(id));
                    }
                >
                    "Reset to managed defaults…"
                </button>
                <span class="muted">
                    {move || {
                        if allowed() {
                            format!(
                                "Replaces {} with the launcher's minimal file; the keys you added are removed.",
                                file(),
                            )
                        } else {
                            "Stop the node to reset its config.".to_owned()
                        }
                    }}
                </span>
            </div>
            <Show when=open>
                <div class="reset-confirm banner banner-warn" role="alert">
                    <p>
                        {move || {
                            format!(
                                "This removes every key you added to {} and keeps only the ones the launcher manages. The current file is kept as ",
                                file(),
                            )
                        }}
                        <code>{move || format!("{}.before-reset", file())}</code>
                        ", replacing the one an earlier reset kept. Saves leave it alone, so you can take settings back from it."
                    </p>
                    <div class="buttons">
                        <button
                            type="button"
                            class="danger reset-config-confirm"
                            disabled=move || busy() || !allowed()
                            on:click=reset
                        >
                            {move || {
                                if busy() { "Resetting…".to_owned() } else { format!("Reset {}", file()) }
                            }}
                        </button>
                        <button
                            type="button"
                            disabled=busy
                            on:click=move |_| confirming.set(None)
                        >
                            "Cancel"
                        </button>
                    </div>
                </div>
            </Show>
            {move || {
                commands
                    .with(|commands| commands.outcome(&target().id()).cloned())
                    .map(|result| match result {
                        Ok(text) => view! { <p class="ok reset-result">{text}</p> }.into_any(),
                        Err(text) => view! { <p class="error reset-result">{text}</p> }.into_any(),
                    })
            }}
        </div>
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confirmation_opened_for_one_node_does_not_reset_another() {
        let a = NodeId::new("zebrad-mainnet").unwrap();
        let b = NodeId::new("zebrad-testnet").unwrap();
        assert!(confirmation_open(Some(&a), &a));
        // Opened on A's Configure page, then B picked: B's page shows no confirmation, and
        // "Reset zebrad.toml" cannot reset B.
        assert!(!confirmation_open(Some(&a), &b));
        assert!(!confirmation_open(None, &a));
    }
}

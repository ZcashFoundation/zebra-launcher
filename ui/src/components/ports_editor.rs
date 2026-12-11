//! A node's ports as fields, one per role, in the add-node dialog and Node settings. A port of 0
//! and a port given twice are pointed out here; the backend checks again, against the other
//! nodes' ports and the ports in use on this computer.

use launcher_types::{NodePort, PortRole};
use leptos::prelude::*;

/// What is wrong with each of `ports` that the UI can tell alone: 0, or an earlier role's port.
pub fn port_hints(ports: &[NodePort]) -> Vec<Option<String>> {
    (ports.iter().enumerate())
        .map(|(index, port)| {
            if port.port == 0 {
                return Some("pick a port from 1 to 65535".to_owned());
            }
            (ports[..index].iter())
                .find(|earlier| earlier.port == port.port)
                .map(|earlier| format!("also the {} port", earlier.role.label()))
        })
        .collect()
}

/// The first of the [`port_hints`], as a sentence: why the ports cannot be used as they are.
pub fn ports_problem(ports: &[NodePort]) -> Option<String> {
    (ports.iter().zip(port_hints(ports)))
        .find_map(|(port, hint)| Some(format!("The {} port: {}.", port.role.label(), hint?)))
}

/// A field for each of `ports`, which `on_change` gets back with the one edited. A field that
/// is not a number from 1 to 65535 reads as 0.
#[component]
pub fn PortsEditor(
    #[prop(into)] ports: Signal<Vec<NodePort>>,
    on_change: Callback<Vec<NodePort>>,
) -> impl IntoView {
    // The fields are made again only when the roles change, so an edit keeps the focus.
    let roles = Memo::new(move |_| {
        ports.with(|ports| ports.iter().map(|port| port.role).collect::<Vec<_>>())
    });
    let field = move |index: usize, role: PortRole| {
        let hint = move || ports.with(|ports| port_hints(ports).into_iter().nth(index).flatten());
        view! {
            <label class="port-field">
                <span class="muted">{role.label()}</span>
                <input
                    type="number"
                    min="1"
                    max="65535"
                    prop:value=move || ports.with(|ports| ports.get(index).map(|port| port.port.to_string()).unwrap_or_default())
                    aria-invalid=move || hint().is_some().to_string()
                    on:change=move |event| {
                        let mut next = ports.get_untracked();
                        if let Some(port) = next.get_mut(index) {
                            port.port = event_target_value(&event).trim().parse().unwrap_or(0);
                        }
                        on_change.run(next);
                    }
                />
                {move || hint().map(|hint| view! { <span class="port-hint">{hint}</span> })}
            </label>
        }
    };
    view! {
        <div class="ports-editor">
            {move || (roles.get().into_iter().enumerate())
                .map(|(index, role)| field(index, role))
                .collect_view()}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_given_twice_or_zero_is_flagged() {
        let port = |role, port| NodePort { role, port };
        let ports = [
            port(PortRole::P2p, 8233),
            port(PortRole::Rpc, 8232),
            port(PortRole::Metrics, 8232),
            port(PortRole::Health, 0),
        ];
        assert_eq!(
            port_hints(&ports),
            [
                None,
                None,
                Some("also the RPC port".to_owned()),
                Some("pick a port from 1 to 65535".to_owned()),
            ]
        );
        assert_eq!(
            ports_problem(&ports).as_deref(),
            Some("The metrics port: also the RPC port.")
        );
        assert_eq!(ports_problem(&ports[..2]), None);
    }
}

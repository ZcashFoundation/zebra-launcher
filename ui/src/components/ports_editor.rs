//! A node's ports as fields, one per role, in the add-node dialog and the node's Settings. A port of 0
//! and a port given twice are pointed out here; the backend checks again, against the other
//! nodes' ports and the ports in use on this computer.

use launcher_types::{NodePort, PortRole, port_role_problem};
use leptos::prelude::*;

/// What is wrong with each of `ports` that the UI can tell alone: 0, reserved/refused for the
/// role, or an earlier role's port.
pub fn port_hints(ports: &[NodePort]) -> Vec<Option<String>> {
    (ports.iter().enumerate())
        .map(|(index, port)| {
            if port.port == 0 {
                return Some("pick a port from 1 to 65535".to_owned());
            }
            if let Some(why) = port_role_problem(port.role, port.port) {
                return Some(why.to_owned());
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

/// A port field's text as a port: 0 for anything but a number from 1 to 65535.
fn read_port(text: &str) -> u16 {
    text.trim().parse().unwrap_or(0)
}

/// A field for each of `ports`, which `on_change` gets back with the one edited as it is typed,
/// so a form's Save takes it before the field loses the focus. A field that is not a number
/// from 1 to 65535 reads as 0.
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
        let port = move || ports.with(|ports| ports.get(index).map_or(0, |port| port.port));
        let hint = move || ports.with(|ports| port_hints(ports).into_iter().nth(index).flatten());
        let input = NodeRef::<leptos::html::Input>::new();
        // The field is written only when its port changes elsewhere (another node, Revert, a
        // save): written back as the user types, a field cleared to type a port would show 0.
        Effect::new(move |_| {
            let port = port();
            if let Some(input) = input.get()
                && read_port(&input.value()) != port
            {
                input.set_value(&port.to_string());
            }
        });
        view! {
            <label class="port-field">
                <span class="muted">{role.label()}</span>
                <input
                    node_ref=input
                    type="number"
                    min="1"
                    max="65535"
                    aria-invalid=move || hint().is_some().to_string()
                    on:input=move |event| {
                        let mut next = ports.get_untracked();
                        if let Some(port) = next.get_mut(index) {
                            port.port = read_port(&event_target_value(&event));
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

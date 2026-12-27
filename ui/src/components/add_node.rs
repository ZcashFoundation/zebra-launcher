//! The add-node dialog (docs/MULTI-NODE.md): pick Zebra or Zakura, fill in its details
//! (network, name, program, the data folder with its free space, the ports, and for Zakura
//! pruning), and review what Zeal will set up. The program is a bundled Zebra channel, a
//! release Zeal downloads and verifies, or a picked file ([`ProgramPicker`]); the ports are
//! moved out of the way of the nodes that exist, and can be edited ([`PortsEditor`]).

use launcher_types::{
    DEFAULT_STOP_GRACE_SECS, MAX_NODES, Network, NodeDraft, NodeId, NodeInfo, NodeKind, NodePort,
    node_ports,
};
use leptos::{ev, html, prelude::*, task::spawn_local};
use wasm_bindgen::JsCast;

use crate::{
    api,
    app::AppState,
    components::{
        ports_editor::{PortsEditor, ports_problem},
        program_picker::{ProgramChoice, ProgramPicker},
        zebrad_channel::{ZebradChannelChip, availability_note, channel_build},
    },
    pages::node_settings::fields::{free_space_text, free_space_view},
};

/// A new node's own folder in the launcher's data folder `base`, `<base>/nodes/<id>`, with the
/// separator `base` uses.
pub fn node_folder(base: &str, id: &NodeId) -> String {
    let separator = if base.contains('\\') && !base.contains('/') {
        '\\'
    } else {
        '/'
    };
    let base = base.trim_end_matches(separator);
    format!("{base}{separator}nodes{separator}{id}")
}

/// The id the backend gives a new node of `kind` on `network`: the first that none of the
/// `listed` nodes has and that is not one of `with_files`, the ids whose folder is in Zeal's
/// data folder ([`api::node_ids_with_files`]), which a removed node's kept folder holds back.
fn new_node_id(
    kind: NodeKind,
    network: Network,
    listed: &[NodeInfo],
    with_files: &[NodeId],
) -> NodeId {
    let taken = listed.iter().map(|info| &info.id).chain(with_files);
    NodeId::suggest(kind, network, taken)
}

/// Where a kind's program comes from (the website's server bundles none), for its card.
fn requirement(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Zebrad if crate::backend::is_web() => "A verified release or your own zebrad",
        NodeKind::Zebrad => "Bundled with Zeal, a verified release (Linux) or your own zebrad",
        NodeKind::Zakura => "A verified release (Linux x86-64 and arm64) or your own zakurad",
    }
}

/// What Zeal says before adding a kind with a caveat.
fn caveat(kind: NodeKind) -> Option<&'static str> {
    match kind {
        NodeKind::Zebrad => None,
        NodeKind::Zakura => Some(
            "Zakura's default x86-64 builds need a CPU with the BMI2 and ADX extensions; it stops at startup without them. Its database cannot be shared with Zebra's.",
        ),
    }
}

/// The warning for a new node of `kind` on `network` when `existing` already has a node there
/// that peers would count as the same: two zebrad nodes on one network. Peers accept one
/// connection from each IP address, so the two compete for them.
fn same_network_warning(kind: NodeKind, network: Network, existing: &[NodeInfo]) -> Option<String> {
    if kind != NodeKind::Zebrad {
        return None;
    }
    let other = existing
        .iter()
        .find(|node| node.kind == NodeKind::Zebrad && node.network == network)?;
    Some(format!(
        "{} is already on {network}. Peers accept one connection from each IP address, so two \
         nodes on one network behind this computer's address compete for the same peers. A \
         second node of a network is mainly for testing a build.",
        other.name
    ))
}

/// The request for the node the dialog shows (`info`, as reviewed): its ports only when they were
/// edited away from the `suggested` ones, which the backend would otherwise assign itself,
/// probing them too; pruning only for Zakura.
fn node_draft(
    info: &NodeInfo,
    suggested: &[NodePort],
    data_dir: Option<String>,
    prune: bool,
) -> NodeDraft {
    NodeDraft {
        kind: info.kind,
        network: info.network,
        name: info.name.clone(),
        id: None,
        ports: (info.ports != suggested).then(|| info.ports.clone()),
        data_dir,
        program: info.program.clone(),
        autostart: true,
        prune: prune && info.kind == NodeKind::Zakura,
    }
}

/// "P2P 18233 · RPC 18232": a node's ports in a line.
pub fn ports_line(ports: &[NodePort]) -> String {
    if ports.is_empty() {
        return "none".to_owned();
    }
    ports
        .iter()
        .map(|port| format!("{} {}", port.role.label(), port.port))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Another kind starts with its own program and no pruning, and the ports suggested for
/// another kind or network replace the edited ones. A click on the kind or network picked
/// already sets it again, and keeps what was picked.
fn follow_kind(
    kind: RwSignal<NodeKind>,
    network: RwSignal<Network>,
    choice: ProgramChoice,
    prune: RwSignal<bool>,
    edited_ports: RwSignal<Option<Vec<NodePort>>>,
) {
    Effect::new(move |previous: Option<(NodeKind, Network)>| {
        let now = (kind.get(), network.get());
        if let Some(previous) = previous.filter(|previous| *previous != now) {
            if previous.0 != now.0 {
                choice.start_over(now.0);
                prune.set(false);
            }
            edited_ports.set(None);
        }
        now
    });
}

/// The first run opens the dialog with the kind and network already chosen, on the details
/// step. `then` gets the added node's id (the first run removes the Zebra node it set up when
/// only Zakura was chosen).
#[derive(Clone, Copy)]
pub struct AddPreset {
    pub kind: NodeKind,
    pub network: Network,
    pub then: Option<Callback<NodeId>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Kind,
    Details,
    Review,
}

#[component]
pub fn AddNode(
    open: RwSignal<bool>,
    /// What had focus before the dialog opened, taken by the opener before the app behind
    /// the dialog turned inert; focus goes back to it on close.
    return_focus: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>,
    /// Read, and cleared, when the dialog opens ([`AddPreset`]).
    preset: RwSignal<Option<AddPreset>>,
) -> impl IntoView {
    let state = AppState::get();
    // Only the browser mock honors this URL scenario; Tauri always uses the version pins.
    let beta_unavailable = crate::backend::is_mock() && crate::mock::force_beta_unavailable();
    let step = RwSignal::new(Step::Kind);
    let kind = RwSignal::new(NodeKind::Zebrad);
    let network = RwSignal::new(Network::Testnet);
    let name = RwSignal::new(String::new());
    let name_edited = RwSignal::new(false);
    let choice = ProgramChoice::new();
    // The ports as edited; `None`: the ones suggested.
    let edited_ports = RwSignal::new(None::<Vec<NodePort>>);
    let prune = RwSignal::new(false);
    // The data folder picked with Change…; `None`: a folder of its own in Zeal's data folder.
    let chosen_dir = RwSignal::new(None::<String>);
    let picking = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    // The ids whose folder is in Zeal's data folder, which the backend gives no new node.
    let with_files = RwSignal::new(Vec::<NodeId>::new());
    // The preset's `then`, for this opening.
    let then = StoredValue::new(None::<Callback<NodeId>>);

    // A fresh dialog each time it opens, on the network the window shows; a closed one reads
    // no releases.
    Effect::new(move |_| {
        let opened = open.get();
        let given = opened.then(|| preset.get_untracked()).flatten();
        let start = given.map_or(NodeKind::Zebrad, |given| given.kind);
        choice.start_over(start);
        then.set_value(given.and_then(|given| given.then));
        if opened {
            preset.set(None);
            step.set(if given.is_some() {
                Step::Details
            } else {
                Step::Kind
            });
            kind.set(start);
            network.set(given.map_or_else(|| state.network.get_untracked(), |given| given.network));
            name_edited.set(false);
            edited_ports.set(None);
            prune.set(false);
            chosen_dir.set(None);
            error.set(None);
            with_files.set(Vec::new());
            // Read again at each opening: removing a node with its data kept adds one. Unread,
            // the listed nodes' ids alone are skipped, and the backend still picks the id.
            spawn_local(async move {
                if let Ok(ids) = api::node_ids_with_files().await {
                    with_files.set(ids);
                }
            });
        }
    });
    follow_kind(kind, network, choice, prune, edited_ports);
    // The name follows the kind and network until the user types one, and is not one that a
    // node already has.
    Effect::new(move |_| {
        let (kind, network) = (kind.get(), network.get());
        let default = state.nodes.with(|nodes| {
            let names: Vec<String> = nodes
                .iter()
                .map(|node| node.info.with(|info| info.name.clone()))
                .collect();
            NodeInfo::unique_default_name(kind, network, names.iter().map(String::as_str))
        });
        if !name_edited.get_untracked() {
            name.set(default);
        }
    });
    let existing = move || {
        state
            .nodes
            .with(|nodes| nodes.iter().map(|n| n.info.get()).collect::<Vec<_>>())
    };
    let suggested_ports = Memo::new(move |_| {
        let taken: Vec<u16> = existing()
            .iter()
            .flat_map(|info| info.ports.iter().map(|port| port.port))
            .collect();
        node_ports(kind.get(), network.get(), &taken)
    });
    let draft = Memo::new(move |_| {
        let kind = kind.get();
        let network = network.get();
        let id = with_files.with(|with_files| new_node_id(kind, network, &existing(), with_files));
        let own_folder = state
            .default_data_dir
            .with(|base| base.as_deref().map(|base| node_folder(base, &id)));
        NodeInfo {
            data_dir: chosen_dir
                .get()
                .or_else(|| own_folder.clone())
                .unwrap_or_else(|| "a folder of its own in Zeal's data folder".to_owned()),
            own_folder,
            id,
            name: name.get().trim().to_owned(),
            kind,
            network,
            ports: edited_ports.get().unwrap_or_else(|| suggested_ports.get()),
            // Until a program is picked, Review is off ([`ProgramChoice::program`]).
            program: choice.program(kind).unwrap_or_default(),
            autostart: true,
            stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
        }
    });
    // Where the chain would go, once it is known: the folder picked, or the node's own.
    let target_dir = Memo::new(move |_| {
        chosen_dir
            .get()
            .or_else(|| draft.with(|info| info.own_folder.clone()))
    });
    // The free space there (`Some(None)` when it cannot be read), read whenever the folder
    // changes; a folder that does not exist yet is measured on the drive it would be on.
    let free_at = RwSignal::new(None::<(String, Option<u64>)>);
    Effect::new(move |_| {
        let Some(dir) = target_dir.get().filter(|_| open.get()) else {
            return;
        };
        spawn_local(async move {
            let free = api::free_space(dir.clone()).await.ok().flatten();
            // Unless the folder changed meanwhile.
            if target_dir.with_untracked(|current| current.as_ref() == Some(&dir)) {
                free_at.set(Some((dir, free)));
            }
        });
    });
    let free_here = move || {
        let target = target_dir.get()?;
        free_at.with(|read| {
            read.as_ref()
                .filter(|(dir, _)| *dir == target)
                .map(|(_, free)| *free)
        })
    };
    // The free space, with the warning when Mainnet would not fit; Testnet's chain is smaller.
    let free_view = move || match free_here() {
        None => view! { <span class="muted">"Checking the free space…"</span> }.into_any(),
        Some(free) if network.get() == Network::Mainnet => free_space_view(free).into_any(),
        Some(free) => view! { <span class="muted">{free_space_text(free)}</span> }.into_any(),
    };
    let change_dir = move |_| {
        picking.set(true);
        error.set(None);
        spawn_local(async move {
            match api::pick_data_dir().await {
                Ok(Some(path)) => chosen_dir.set(Some(path)),
                Ok(None) => {}
                Err(failure) => {
                    error.set(Some(format!("Could not open the folder picker: {failure}")));
                }
            }
            picking.set(false);
        });
    };

    // Suggested ports that moved, and who has the one they wanted.
    let moved = move || {
        let nodes = existing();
        kind.get()
            .default_ports(network.get())
            .into_iter()
            .zip(suggested_ports.get())
            .filter(|(wanted, got)| wanted.port != got.port)
            .map(|(wanted, got)| {
                let holder = nodes
                    .iter()
                    .find(|node| node.ports.iter().any(|port| port.port == wanted.port))
                    .map_or_else(|| "another node".to_owned(), |node| node.name.clone());
                format!(
                    "{} {} instead of {}, which {holder} uses",
                    got.role.label(),
                    got.port,
                    wanted.port
                )
            })
            .collect::<Vec<_>>()
    };
    // Why Next or Add is off, if it is.
    let problem = move || -> Option<String> {
        let info = draft.get();
        if state.nodes.with(Vec::len) >= MAX_NODES {
            return Some(format!("Zeal runs at most {MAX_NODES} nodes."));
        }
        if let Err(missing) = choice.program(info.kind) {
            return Some(missing);
        }
        if info.kind == NodeKind::Zebrad
            && let Some(channel) = info.program.channel()
            && let Some(note) = availability_note(channel, beta_unavailable)
        {
            return Some(note);
        }
        if info.name.is_empty() {
            return Some("Give the node a name.".into());
        }
        if let Some(problem) = ports_problem(&info.ports) {
            return Some(problem);
        }
        if let Some(chosen) = chosen_dir.get()
            && let Some(holder) = existing().into_iter().find(|node| node.data_dir == chosen)
        {
            return Some(format!(
                "{chosen} is {}'s data folder: choose another.",
                holder.name
            ));
        }
        None
    };

    // Focus goes back where it was, or to the sidebar's "Add node" where the browser did not
    // focus the clicked button (WebKit does not).
    let restore_focus = move || {
        let target = return_focus
            .get_value()
            .filter(|element| element.is_connected() && element.tag_name() != "BODY")
            .or_else(|| {
                web_sys::window()
                    .and_then(|window| window.document())
                    .and_then(|document| document.query_selector(".side-add").ok().flatten())
                    .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok())
            });
        if let Some(target) = target {
            request_animation_frame(move || {
                let _ = target.focus();
            });
        }
    };
    let close = move || {
        if !busy.get_untracked() {
            open.set(false);
            restore_focus();
        }
    };
    // Escape closes the dialog wherever focus is, as the tooltip's does.
    let escape = window_event_listener(ev::keydown, move |event| {
        if event.key() == "Escape" && open.get_untracked() {
            close();
        }
    });
    on_cleanup(move || escape.remove());
    // The title takes focus when the dialog opens and at every step, so keys reach the
    // dialog and the new step is read out.
    let heading = NodeRef::<html::H2>::new();
    Effect::new(move |_| {
        let _ = step.get();
        if open.get() {
            request_animation_frame(move || {
                if let Some(heading) = heading.get_untracked() {
                    let _ = heading.focus();
                }
            });
        }
    });
    // The backend checks the draft and fills in the id, the ports (out of the way of every
    // node's and of ports in use on this computer) and the folder; the node comes back as it
    // was set up.
    let add = move |start: bool| {
        // A release may have failed verification since the review opened.
        if let Some(problem) = untrack(problem) {
            error.set(Some(problem));
            return;
        }
        let request = node_draft(
            &draft.get_untracked(),
            &suggested_ports.get_untracked(),
            chosen_dir.get_untracked(),
            prune.get_untracked(),
        );
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match api::add_node(request).await {
                Ok(added) => {
                    if let Ok(list) = api::list_nodes().await {
                        state.apply_nodes(list);
                    }
                    let node = state.find(&added.id);
                    if let Some(node) = node {
                        state.selected.set(node);
                        state.tab.set(crate::app::Tab::Dashboard);
                    }
                    busy.set(false);
                    open.set(false);
                    restore_focus();
                    if let Some(then) = then.get_value() {
                        then.run(added.id.clone());
                    }
                    if start
                        && let Some(node) = node
                        && let Err(failure) = node.start().await
                    {
                        state.backend_error.set(Some(failure.to_string()));
                    }
                }
                Err(failure) => {
                    busy.set(false);
                    error.set(Some(failure.to_string()));
                }
            }
        });
    };

    let kind_step = move || {
        view! {
            <p>"What should the new node run?"</p>
            <div class="kind-cards" role="radiogroup" aria-label="Kind">
                {NodeKind::ALL
                    .into_iter()
                    .map(|choice| {
                        view! {
                            <button
                                type="button"
                                role="radio"
                                class="kind-card"
                                class:selected=move || kind.get() == choice
                                aria-checked=move || (kind.get() == choice).to_string()
                                on:click=move |_| kind.set(choice)
                                on:dblclick=move |_| {
                                    kind.set(choice);
                                    step.set(Step::Details);
                                }
                            >
                                <span class="kind-card-name">{choice.label()}</span>
                                <span class="kind-card-summary">{choice.summary()}</span>
                                <span class="kind-card-needs muted">{requirement(choice)}</span>
                            </button>
                        }
                    })
                    .collect_view()}
            </div>
        }
    };

    let details_step = move || {
        let current = kind.get();
        view! {
            <div class="form-grid">
                <span class="form-label" id="add-node-network">"Network"</span>
                <div class="dash-segmented" role="radiogroup" aria-labelledby="add-node-network">
                    {[Network::Mainnet, Network::Testnet]
                        .into_iter()
                        .map(|choice| {
                            view! {
                                <button
                                    type="button"
                                    role="radio"
                                    class:active=move || network.get() == choice
                                    aria-checked=move || (network.get() == choice).to_string()
                                    on:click=move |_| network.set(choice)
                                >
                                    {choice.as_str()}
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
                <label class="form-label" for="add-node-name">"Name"</label>
                <input
                    id="add-node-name"
                    type="text"
                    prop:value=move || name.get()
                    on:input=move |event| {
                        name_edited.set(true);
                        name.set(event_target_value(&event));
                    }
                />
                <span class="form-label">"Program"</span>
                <ProgramPicker choice kind on_screen=state.shown beta_unavailable />
                <span class="form-label">"Data folder"</span>
                <div class="form-value">
                    <code>{move || draft.with(|info| info.data_dir.clone())}</code>
                    <p class="form-note">{free_view}</p>
                    <div class="buttons">
                        <button type="button" disabled=move || picking.get() on:click=change_dir>
                            "Change…"
                        </button>
                        {move || {
                            chosen_dir
                                .get()
                                .is_some()
                                .then(|| {
                                    view! {
                                        <button type="button" on:click=move |_| chosen_dir.set(None)>
                                            "Use a folder of its own"
                                        </button>
                                    }
                                })
                        }}
                    </div>
                    <p class="muted form-note">
                        "The chain state goes into its state folder; its configuration and log stay in its own folder."
                    </p>
                </div>
                <span class="form-label">"Ports"</span>
                <div class="form-value">
                    <PortsEditor
                        ports=Signal::derive(move || draft.with(|info| info.ports.clone()))
                        on_change=Callback::new(move |ports| edited_ports.set(Some(ports)))
                    />
                    {move || match edited_ports.with(Option::is_some) {
                        false => view! {
                            {moved()
                                .into_iter()
                                .map(|line| view! { <p class="muted form-note">{line}</p> })
                                .collect_view()}
                            <p class="muted form-note">
                                "Checked again when the node is added: a port another program holds moves too."
                            </p>
                        }
                        .into_any(),
                        true => view! {
                            <p class="muted form-note">
                                "Checked again when the node is added: a port another node or program holds is refused. "
                                <button type="button" on:click=move |_| edited_ports.set(None)>
                                    "Use the suggested ports"
                                </button>
                            </p>
                        }
                        .into_any(),
                    }}
                </div>
                {(current == NodeKind::Zakura).then(|| view! {
                    <span class="form-label">"Storage"</span>
                    <div class="form-value">
                        <label class="check">
                            <input
                                type="checkbox"
                                prop:checked=move || prune.get()
                                on:change=move |event| prune.set(event_target_checked(&event))
                            />
                            "Prune: keep only the recent blocks' transactions"
                        </label>
                        <p class="muted form-note">
                            "One way: a pruned node cannot become an archive node again."
                        </p>
                    </div>
                })}
            </div>
            {move || {
                same_network_warning(current, network.get(), &existing())
                    .map(|text| view! { <div class="banner banner-warn">{text}</div> })
            }}
            {caveat(current).map(|text| view! { <div class="banner banner-warn">{text}</div> })}
        }
    };

    let review_step = move || {
        let info = draft.get();
        let channel = info
            .program
            .channel()
            .filter(|_| info.kind == NodeKind::Zebrad);
        view! {
            <p>"Zeal will set this node up, stopped. You can start it now or later."</p>
            <dl class="rows">
                <dt>"Name"</dt>
                <dd>{info.name.clone()}</dd>
                <dt>"Kind"</dt>
                <dd>{info.kind.label()}</dd>
                <dt>"Network"</dt>
                <dd>{info.network.as_str()}</dd>
                <dt>"Program"</dt>
                <dd>
                    {match channel {
                        Some(channel) => view! {
                            <div class="review-channel">
                                <ZebradChannelChip channel />
                                <code>{channel_build(channel)}</code>
                            </div>
                        }
                        .into_any(),
                        None => view! { <code>{info.program.label(info.kind)}</code> }.into_any(),
                    }}
                </dd>
                <dt>"Data folder"</dt>
                <dd>
                    <code>{info.data_dir.clone()}</code>
                    <br />
                    {free_view}
                </dd>
                <dt>"Ports"</dt>
                <dd>{ports_line(&info.ports)}</dd>
                {(info.kind == NodeKind::Zakura).then(|| view! {
                    <dt>"Storage"</dt>
                    <dd>{if prune.get() { "Pruned, for good" } else { "Archive" }}</dd>
                })}
                <dt>"Id"</dt>
                <dd><code>{info.id.to_string()}</code></dd>
            </dl>
        }
    };

    let body = move || match step.get() {
        Step::Kind => kind_step().into_any(),
        Step::Details => details_step().into_any(),
        Step::Review => review_step().into_any(),
    };
    let title = move || match step.get() {
        Step::Kind => "Add node".to_owned(),
        Step::Details => format!("A {} node", kind.get().label()),
        Step::Review => format!("Add {}?", draft.with(|info| info.name.clone())),
    };
    let number = move || match step.get() {
        Step::Kind => 1,
        Step::Details => 2,
        Step::Review => 3,
    };
    let footer = move || {
        let current = step.get();
        view! {
            <div class="buttons wizard-nav">
                <button type="button" on:click=move |_| close()>"Cancel"</button>
                <span class="spacer"></span>
                <button
                    type="button"
                    disabled=move || busy.get() || current == Step::Kind
                    on:click=move |_| {
                        step.set(if current == Step::Review { Step::Details } else { Step::Kind })
                    }
                >
                    "Back"
                </button>
                {match current {
                    Step::Kind => view! {
                        <button type="button" class="primary" on:click=move |_| step.set(Step::Details)>
                            "Next"
                        </button>
                    }
                    .into_any(),
                    Step::Details => view! {
                        <button
                            type="button"
                            class="primary"
                            disabled=move || problem().is_some()
                            title=move || problem().unwrap_or_default()
                            on:click=move |_| step.set(Step::Review)
                        >
                            "Review"
                        </button>
                    }
                    .into_any(),
                    Step::Review => view! {
                        <button type="button" disabled=move || busy.get() on:click=move |_| add(false)>
                            "Add"
                        </button>
                        <button
                            type="button"
                            class="primary"
                            disabled=move || busy.get()
                            on:click=move |_| add(true)
                        >
                            "Add and start"
                        </button>
                    }
                    .into_any(),
                }}
            </div>
        }
    };
    move || {
        open.get().then(|| {
            view! {
                <div class="modal-backdrop">
                    <div class="modal modal-wide" role="dialog" aria-modal="true" aria-labelledby="add-node-title">
                        <p class="muted step-count">{move || format!("Step {} of 3", number())}</p>
                        <h2 id="add-node-title" tabindex="-1" node_ref=heading>{title}</h2>
                        <div>{body}</div>
                        {move || {
                            (step.get() != Step::Kind)
                                .then(problem)
                                .flatten()
                                .map(|text| view! { <p class="muted form-note">{text}</p> })
                        }}
                        {move || error.get().map(|text| view! { <p class="error" role="alert">{text}</p> })}
                        {footer}
                    </div>
                </div>
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::{NodeProgram, PortRole};

    use super::*;
    use crate::app::tests::{run_tasks, test_tasks};

    #[test]
    fn ports_read_as_one_line() {
        let ports = [
            NodePort {
                role: PortRole::P2p,
                port: 18233,
            },
            NodePort {
                role: PortRole::Rpc,
                port: 18232,
            },
        ];
        assert_eq!(ports_line(&ports), "P2P 18233 · RPC 18232");
        assert_eq!(ports_line(&[]), "none");
    }

    #[test]
    fn a_new_node_gets_a_folder_in_the_launchers_data_folder() {
        let id = NodeId::new("zebrad-testnet").unwrap();
        assert_eq!(
            node_folder("/home/me/.local/share/org.zfnd.zeal", &id),
            "/home/me/.local/share/org.zfnd.zeal/nodes/zebrad-testnet"
        );
        assert_eq!(
            node_folder("C:\\Users\\me\\AppData\\Local\\org.zfnd.zeal\\", &id),
            "C:\\Users\\me\\AppData\\Local\\org.zfnd.zeal\\nodes\\zebrad-testnet"
        );
    }

    #[test]
    fn a_removed_nodes_kept_folder_holds_its_id_back() {
        let id = |id: &str| NodeId::new(id).unwrap();
        let listed = [NodeInfo {
            id: id("zebrad-mainnet"),
            name: "Zebra · Mainnet".into(),
            kind: NodeKind::Zebrad,
            network: Network::Mainnet,
            data_dir: String::new(),
            own_folder: None,
            ports: node_ports(NodeKind::Zebrad, Network::Mainnet, &[]),
            program: NodeProgram::Bundled,
            autostart: true,
            stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
        }];
        // Zebra · Testnet was removed with its data kept: `<data>/nodes/zebrad-testnet` is there.
        let with_files = [id("zebrad-testnet")];
        let shown = new_node_id(NodeKind::Zebrad, Network::Testnet, &listed, &with_files);
        assert_eq!(shown, id("zebrad-testnet-2"), "the id add_node gives");
        assert_eq!(
            node_folder("/data", &shown),
            "/data/nodes/zebrad-testnet-2",
            "the folder add_node makes"
        );
        // A listed node's id is taken whether or not its folder is listed too.
        assert_eq!(
            new_node_id(NodeKind::Zebrad, Network::Mainnet, &listed, &[]),
            id("zebrad-mainnet-2")
        );
    }

    #[test]
    fn a_second_zebrad_node_on_a_network_is_warned_about() {
        let info = |name: &str, network| NodeInfo {
            id: NodeId::new("zebrad-mainnet").unwrap(),
            name: name.into(),
            kind: NodeKind::Zebrad,
            network,
            data_dir: String::new(),
            own_folder: None,
            ports: Vec::new(),
            program: NodeProgram::Bundled,
            autostart: true,
            stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
        };
        let existing = [info("Zebra · Mainnet", Network::Mainnet)];
        let warning = same_network_warning(NodeKind::Zebrad, Network::Mainnet, &existing)
            .expect("a second Mainnet node");
        assert!(
            warning.starts_with("Zebra · Mainnet is already on Mainnet."),
            "{warning}"
        );
        assert_eq!(
            same_network_warning(NodeKind::Zebrad, Network::Testnet, &existing),
            None,
            "Testnet next to Mainnet"
        );
    }

    #[test]
    fn a_click_on_the_kind_or_network_picked_keeps_what_was_picked() {
        test_tasks();
        let owner = Owner::new();
        owner.with(|| {
            let kind = RwSignal::new(NodeKind::Zebrad);
            let network = RwSignal::new(Network::Testnet);
            let choice = ProgramChoice::new();
            let (prune, edited_ports) = (RwSignal::new(false), RwSignal::new(None));
            follow_kind(kind, network, choice, prune, edited_ports);
            run_tasks();
            choice.show(&NodeProgram::BundledNightly);
            prune.set(true);
            let ports = node_ports(NodeKind::Zebrad, Network::Testnet, &[18_233]);
            edited_ports.set(Some(ports.clone()));
            // The kind cards and the network buttons set what they show, picked or not.
            kind.set(NodeKind::Zebrad);
            network.set(Network::Testnet);
            run_tasks();
            let nightly = Ok(NodeProgram::BundledNightly);
            assert_eq!(choice.program(NodeKind::Zebrad), nightly);
            assert!(prune.get_untracked());
            assert_eq!(edited_ports.get_untracked(), Some(ports));
            // Another network has ports of its own.
            network.set(Network::Mainnet);
            run_tasks();
            assert_eq!(edited_ports.get_untracked(), None);
            assert_eq!(choice.program(NodeKind::Zebrad), nightly);
            // Another kind starts over. (Natively, only Zebra's start needs no window.)
            let zakura = RwSignal::new(NodeKind::Zakura);
            follow_kind(zakura, network, choice, prune, edited_ports);
            run_tasks();
            zakura.set(NodeKind::Zebrad);
            run_tasks();
            assert_eq!(choice.program(NodeKind::Zebrad), Ok(NodeProgram::Bundled));
            assert!(!prune.get_untracked());
        });
    }

    #[test]
    fn the_draft_sends_edited_ports_only_and_pruning_for_zakura_only() {
        let suggested = node_ports(NodeKind::Zakura, Network::Mainnet, &[]);
        let mut info = NodeInfo {
            id: NodeId::new("zakura-mainnet").unwrap(),
            name: "Zakura · Mainnet".into(),
            kind: NodeKind::Zakura,
            network: Network::Mainnet,
            data_dir: String::new(),
            own_folder: None,
            ports: suggested.clone(),
            program: NodeProgram::Release {
                tag: "v1.9.1".into(),
            },
            autostart: true,
            stop_grace_secs: DEFAULT_STOP_GRACE_SECS,
        };
        let untouched = node_draft(&info, &suggested, None, true);
        assert_eq!(untouched.ports, None, "the backend assigns and probes them");
        assert!(untouched.prune);
        assert_eq!(untouched.program, info.program);

        info.ports[1].port = 38_232;
        let edited = node_draft(&info, &suggested, Some("/data/zakura".into()), true);
        assert_eq!(edited.ports, Some(info.ports.clone()));
        assert_eq!(edited.data_dir.as_deref(), Some("/data/zakura"));

        info.kind = NodeKind::Zebrad;
        assert!(!node_draft(&info, &suggested, None, true).prune);
    }
}

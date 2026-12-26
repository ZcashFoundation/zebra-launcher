//! A node's own settings, a tab of the node header with several nodes and of the tab bar with
//! one: its name, whether it starts when Zeal opens, its program and ports, which it takes at
//! its next start ("Restart now" while it runs), and removing it, keeping or deleting its data
//! (Zeal keeps at least one node).

pub(crate) mod fields;

use launcher_types::{NodeInfo, NodePort, NodeProgram, NodeUpdate, Status};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::{AppState, Tab},
    backend,
    components::{
        outcome_note::OutcomeNote,
        ports_editor::{PortsEditor, ports_problem},
        program_picker::{ProgramChoice, ProgramPicker},
        rows::Rows,
        transient::Transient,
        typed_confirm::TypedConfirm,
    },
    format::state_dir,
    node_state::NodeState,
    pages::node_settings::fields::DELETE_WORD,
};

/// What the form edits.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fields {
    name: String,
    autostart: bool,
    ports: Vec<NodePort>,
    program: NodeProgram,
}

impl Fields {
    fn of(info: &NodeInfo) -> Self {
        Self {
            name: info.name.clone(),
            autostart: info.autostart,
            ports: info.ports.clone(),
            program: info.program.clone(),
        }
    }

    /// What `update_node` changes to make `stored` read as `self`; `None` when nothing does.
    /// The name is compared as it would be saved, trimmed.
    fn update(&self, stored: &NodeInfo) -> Option<NodeUpdate> {
        let name = self.name.trim();
        let update = NodeUpdate {
            name: (name != stored.name).then(|| name.to_owned()),
            autostart: (self.autostart != stored.autostart).then_some(self.autostart),
            ports: (self.ports != stored.ports).then(|| self.ports.clone()),
            program: (self.program != stored.program).then(|| self.program.clone()),
            ..NodeUpdate::default()
        };
        (update != NodeUpdate::default()).then_some(update)
    }
}

/// A field that a refused save can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Ports,
    Program,
}

/// The field a refusal of `update` goes under: the ports when it names one of them, as the
/// backend's port checks do ("the RPC port 8232 is in use by another program"), the program
/// when nothing else sent can be refused; `None` for the form's own note.
fn refused_field(update: &NodeUpdate, error: &str) -> Option<Field> {
    let mut ports = update.ports.iter().flatten();
    if ports.any(|port| error.contains(&format!("{} port", port.role.label()))) {
        return Some(Field::Ports);
    }
    (update.program.is_some() && update.ports.is_none() && update.name.is_none())
        .then_some(Field::Program)
}

/// What a node stored as `info` and now in `status` takes only when it starts again, in words,
/// while it runs: its program, when the run executes another (a release saved while it runs
/// waits for the next start, past crash restarts), and its ports, when they changed during the
/// run: `ports_saved` is the run they were first saved in and the ports that run listens on.
fn restart_takes(
    info: &NodeInfo,
    status: &Status,
    ports_saved: Option<(u64, &[NodePort])>,
) -> Option<&'static str> {
    if !status.phase.is_active() {
        return None;
    }
    let program = status.program.as_ref() != Some(&info.program);
    let ports = if !status.ports.is_empty() {
        status.ports != info.ports
    } else {
        ports_saved.is_some_and(|(run, ports)| run == status.run && ports != info.ports)
    };
    match (program, ports) {
        (true, true) => Some("program and ports"),
        (true, false) => Some("program"),
        (false, true) => Some("ports"),
        (false, false) => None,
    }
}

/// Why the name cannot be saved, if it cannot: empty, too long, or another node's.
fn name_problem(name: &str, others: &[String]) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return Some("Give the node a name.".into());
    }
    if name.chars().count() > NodeInfo::MAX_NAME_LEN {
        return Some(format!(
            "Keep the name to {} characters.",
            NodeInfo::MAX_NAME_LEN
        ));
    }
    others
        .iter()
        .any(|other| other.trim().to_lowercase() == name.to_lowercase())
        .then(|| format!("Another node is called {name}."))
}

/// What a finished save does on the form, which stays mounted while the user picks another
/// node: the save was for `saved`, named `name`, and the form now shows `shown`. Gives the
/// fields to put in the form and the note to show under it. Another node's form keeps that
/// node's own values and says nothing of the save, unless it failed: then the note names the
/// node it was for, since nothing else tells the user.
fn after_save<N: PartialEq>(
    saved: &N,
    shown: &N,
    name: &str,
    result: Result<&NodeInfo, String>,
) -> (Option<Fields>, Option<Result<String, String>>) {
    match (result, saved == shown) {
        (Ok(info), true) => (Some(Fields::of(info)), Some(Ok("Saved.".into()))),
        (Ok(_), false) => (None, None),
        (Err(error), true) => (None, Some(Err(format!("Could not save: {error}")))),
        (Err(error), false) => (None, Some(Err(format!("Could not save {name}: {error}")))),
    }
}

/// What a removal does with the node's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keep {
    Data,
    Nothing,
}

#[component]
pub fn NodeSettings() -> impl IntoView {
    let state = AppState::get();
    let node = move || state.node();
    let kind = Memo::new(move |_| node().info.with(|info| info.kind));
    // The page stays mounted (Tab::stays_mounted), so its picker reads the releases each time
    // it comes on screen, and as a start of the node downloads its release.
    let on_screen = Memo::new(move |_| state.tab.get() == Tab::NodeSettings && state.shown.get());
    let downloading = Memo::new(move |_| node().status.with(|status| status.downloading.clone()));
    // Only the browser mock honors this URL scenario; Tauri always uses the version pins.
    let beta_unavailable = crate::backend::is_mock() && crate::mock::force_beta_unavailable();
    let fields = RwSignal::new(None::<Fields>);
    let choice = ProgramChoice::new();
    let saving = RwSignal::new(false);
    // The nodes whose "Restart now" is under way.
    let restarting = RwSignal::new(Vec::<NodeState>::new());
    let outcome = Transient::<Result<String, String>>::new();
    // The last save refused under a field: what it sent, the field and why.
    let refused = RwSignal::new(None::<(NodeUpdate, Field, String)>);
    // Per node, the run its ports were first saved in, with the ports that run listens on.
    let ports_saved = RwSignal::new(Vec::<(NodeState, u64, Vec<NodePort>)>::new());
    // The form as edited, with the program picked, or what the program still needs.
    let edited = move || {
        let program = choice.program(kind.get());
        (fields.get()).map(|fields| program.map(|program| Fields { program, ..fields }))
    };
    let show = move |form: Fields| {
        choice.show(&form.program);
        fields.set(Some(form));
    };
    // The form follows the node: another node picked, or a change saved elsewhere while the
    // form is not edited.
    Effect::new(move |previous: Option<(NodeState, Fields)>| {
        let node = node();
        let stored = node.info.with(Fields::of);
        let untouched = match &previous {
            Some((before, before_stored)) => {
                *before != node || untrack(edited) == Some(Ok(before_stored.clone()))
            }
            None => true,
        };
        if untouched {
            show(stored.clone());
            outcome.clear();
        }
        (node, stored)
    });
    let others = move || {
        let current = node();
        state.nodes.with(|nodes| {
            nodes
                .iter()
                .filter(|other| **other != current)
                .map(|other| other.info.with(|info| info.name.clone()))
                .collect::<Vec<_>>()
        })
    };
    let problem = move || {
        fields.with(|fields| {
            fields
                .as_ref()
                .and_then(|fields| name_problem(&fields.name, &others()))
        })
    };
    let bad_ports = move || fields.with(|f| f.as_ref().and_then(|f| ports_problem(&f.ports)));
    let program_problem = move || choice.program(kind.get()).err();
    let update = move || {
        let fields = edited()?.ok()?;
        node().info.with(|stored| fields.update(stored))
    };
    let save = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        // Enter in a field submits the form, which a website viewer has no Save for.
        if !backend::can_write()
            || saving.get_untracked()
            || untrack(problem).is_some()
            || untrack(bad_ports).is_some()
        {
            return;
        }
        let Some(change) = untrack(update) else {
            return;
        };
        let target = state.node_untracked();
        let (name, ports) =
            (target.info).with_untracked(|info| (info.name.clone(), info.ports.clone()));
        let run = target.status.with_untracked(|status| status.run);
        saving.set(true);
        outcome.clear();
        spawn_local(async move {
            let result = api::update_node(&target.id(), change.clone()).await;
            let shown = state.node_untracked();
            let (form, mut note) = after_save(
                &target,
                &shown,
                &name,
                result.as_ref().map_err(ToString::to_string),
            );
            if let Some(form) = form {
                show(form);
            }
            match result {
                Ok(info) => {
                    // The run listens on the ports stored before its first save.
                    if change.ports.is_some() {
                        ports_saved.update(|saved| {
                            if !saved
                                .iter()
                                .any(|(node, at, _)| *node == target && *at == run)
                            {
                                saved.retain(|(node, ..)| *node != target);
                                saved.push((target, run, ports));
                            }
                        });
                    }
                    target.info.set(info);
                    state.refresh_nodes();
                }
                Err(error) => {
                    if let Some(field) =
                        refused_field(&change, &error.0).filter(|_| target == shown)
                    {
                        refused.set(Some((change, field, error.0)));
                        note = None;
                    }
                }
            }
            if let Some(note) = note {
                outcome.report(note);
            }
            saving.set(false);
        });
    };
    // Why the save was refused, under `field`, while the form would send the same again.
    let refusal = move |field: Field| {
        move || {
            let sending = update();
            refused.with(|refused| {
                (refused.as_ref())
                    .filter(|(sent, at, _)| *at == field && sending.as_ref() == Some(sent))
                    .map(|(_, _, why)| view! { <p class="error">{format!("Could not save: {why}")}</p> })
            })
        }
    };
    // What the node takes when it starts again ([`restart_takes`]).
    let restart_due = move || {
        let node = node();
        ports_saved.with(|saved| {
            let ports = (saved.iter())
                .find(|(saved, ..)| *saved == node)
                .map(|(_, run, ports)| (*run, ports.as_slice()));
            node.info.with(|info| {
                node.status
                    .with(|status| restart_takes(info, status, ports))
            })
        })
    };
    let restart_now = move |_| {
        let target = state.node_untracked();
        let name = target.info.with_untracked(|info| info.name.clone());
        restarting.update(|nodes| nodes.push(target));
        outcome.clear();
        spawn_local(async move {
            if let Err(error) = target.restart().await {
                outcome.report(Err(format!("Could not restart {name}: {error}")));
            }
            restarting.update(|nodes| nodes.retain(|node| *node != target));
        });
    };

    view! {
        <Show
            when=move || fields.with(Option::is_some)
            fallback=|| view! { <p class="muted">"Loading the node…"</p> }
        >
            <form class="settings node-settings" on:submit=save>
                <h2>"Node settings"</h2>
                <fieldset disabled=!backend::can_write()>
                    <legend>"Node"</legend>
                    <label class="field">
                        <span>"Name"</span>
                        <input
                            type="text"
                            maxlength=NodeInfo::MAX_NAME_LEN
                            class:invalid=move || problem().is_some()
                            prop:value=move || {
                                fields.with(|f| f.as_ref().map(|f| f.name.clone()).unwrap_or_default())
                            }
                            on:input=move |event| {
                                fields.update(|f| {
                                    if let Some(f) = f {
                                        f.name = event_target_value(&event);
                                    }
                                });
                                outcome.clear();
                            }
                        />
                        <span class="muted">"How the sidebar, the overview and the tray name it."</span>
                        {move || problem().map(|text| view! { <span class="error">{text}</span> })}
                    </label>
                    <label class="check">
                        <input
                            type="checkbox"
                            prop:checked=move || fields.with(|f| f.as_ref().is_some_and(|f| f.autostart))
                            on:change=move |event| {
                                fields.update(|f| {
                                    if let Some(f) = f {
                                        f.autostart = event_target_checked(&event);
                                    }
                                });
                                outcome.clear();
                            }
                        />
                        "Start this node when Zeal opens"
                    </label>
                </fieldset>
                <fieldset disabled=!backend::can_write()>
                    <legend>"Program"</legend>
                    <ProgramPicker choice kind on_screen downloading beta_unavailable />
                    {refusal(Field::Program)}
                </fieldset>
                <fieldset disabled=!backend::can_write()>
                    <legend>"Ports"</legend>
                    <PortsEditor
                        ports=Signal::derive(move || {
                            fields.with(|f| f.as_ref().map(|f| f.ports.clone()).unwrap_or_default())
                        })
                        on_change=Callback::new(move |ports| {
                            fields.update(|f| {
                                if let Some(f) = f {
                                    f.ports = ports;
                                }
                            });
                            outcome.clear();
                        })
                    />
                    <p class="muted form-note">
                        "Checked as you save: a port another node or program holds is refused."
                    </p>
                    {refusal(Field::Ports)}
                </fieldset>
                {backend::can_write().then(|| view! {
                    <div class="buttons">
                        <button
                            type="button"
                            disabled=move || saving.get() || (update().is_none() && program_problem().is_none())
                            on:click=move |_| {
                                show(node().info.with_untracked(Fields::of));
                                outcome.clear();
                            }
                        >
                            "Revert"
                        </button>
                        <button
                            type="submit"
                            class="primary"
                            disabled=move || {
                                saving.get() || update().is_none() || problem().is_some() || bad_ports().is_some()
                            }
                            title=move || program_problem().unwrap_or_default()
                        >
                            {move || if saving.get() { "Saving…" } else { "Save" }}
                        </button>
                        <OutcomeNote outcome=outcome.signal() />
                    </div>
                })}
                {move || restart_due().map(|what| view! {
                    <div class="banner" role="status">
                        {format!("The node takes its new {what} when it starts again. ")}
                        {backend::can_write().then(|| view! {
                            <button
                                type="button"
                                disabled=move || restarting.with(|nodes| nodes.contains(&node()))
                                on:click=restart_now
                            >
                                "Restart now"
                            </button>
                        })}
                    </div>
                })}
                <fieldset>
                    <legend>"Files"</legend>
                    <Rows rows=vec![
                        ("Id", (move || node().info.with(|info| info.id.to_string())).into_any()),
                        (
                            "Data folder",
                            (move || view! { <code>{node().info.with(|info| info.data_dir.clone())}</code> })
                                .into_any(),
                        ),
                    ] />
                    {move || {
                        let (program, file) = (kind.get().program(), kind.get().config_file());
                        view! {
                            <p class="muted">
                                {format!("{program}'s own settings, its {file}, are on the Configure tab.")}
                            </p>
                        }
                    }}
                </fieldset>
            </form>
            {backend::can_write().then(|| view! {
                <section class="settings node-settings"><RemoveNode /></section>
            })}
        </Show>
    }
}

/// "Remove node…": stops the node and takes it off the list, keeping its data folder or
/// deleting its chain state (typing [`DELETE_WORD`] to confirm). Zeal keeps at least one node.
#[component]
fn RemoveNode() -> impl IntoView {
    let state = AppState::get();
    let node = move || state.node();
    let keep = RwSignal::new(Keep::Data);
    let confirming = RwSignal::new(false);
    let removing = RwSignal::new(false);
    let outcome = Transient::<Result<String, String>>::new();
    // Another node picked: start over.
    Effect::new(move |_| {
        let _ = node();
        confirming.set(false);
        keep.set(Keep::Data);
        outcome.clear();
    });
    // The desktop needs a node; the website's server may run none.
    let last = move || !backend::is_web() && state.nodes.with(Vec::len) < 2;
    let name = move || node().info.with(|info| info.name.clone());
    let remove = move || {
        if removing.get_untracked() {
            return;
        }
        // The id, read now: the `nodes` event the removal sends may dispose of the node's
        // state before the answer lands.
        let (target, name) = state
            .node_untracked()
            .info
            .with_untracked(|info| (info.id.clone(), info.name.clone()));
        let delete = keep.get_untracked() == Keep::Nothing;
        removing.set(true);
        outcome.clear();
        spawn_local(async move {
            let result = api::remove_node(&target, delete).await;
            // A removal that could not delete all of the node's files has still taken the node
            // off the list: the backend saves the list first. Its error says so.
            let gone = match &result {
                Ok(_) => true,
                Err(_) => api::list_nodes()
                    .await
                    .is_ok_and(|list| list.iter().all(|info| info.id != target)),
            };
            if gone {
                // The page goes with the node; the overview shows the nodes left, and what
                // could not be deleted goes to the error banner.
                state.refresh_nodes();
                state.tab.set(Tab::Overview);
                if let Err(error) = result {
                    state.backend_error.set(Some(error.to_string()));
                }
            } else if let Err(error) = result {
                outcome.report(Err(format!("Could not remove {name}: {error}")));
            }
            removing.set(false);
            confirming.set(false);
        });
    };
    let choice = move |value: Keep, label: &'static str, explanation: &'static str| {
        view! {
            <label class="radio-row">
                <input
                    type="radio"
                    name="remove-node-data"
                    prop:checked=move || keep.get() == value
                    disabled=move || removing.get()
                    on:change=move |_| keep.set(value)
                />
                <span>{label}</span>
                <span class="muted">{explanation}</span>
            </label>
        }
    };
    view! {
        <fieldset>
            <legend>"Remove"</legend>
            <p class="muted">
                {move || {
                    if last() {
                        "Zeal needs a node: add another before removing this one.".to_owned()
                    } else {
                        format!("Stops {} and takes it off the list.", name())
                    }
                }}
            </p>
            {choice(Keep::Data, "Keep its data", "The folder stays, with the chain it synced.")}
            {choice(
                Keep::Nothing,
                "Delete its chain state",
                "Frees the disk space the chain uses.",
            )}
            <div class="buttons">
                <button
                    type="button"
                    class="danger remove-node"
                    disabled=move || last() || removing.get() || confirming.get()
                    on:click=move |_| {
                        outcome.clear();
                        confirming.set(true);
                    }
                >
                    "Remove node…"
                </button>
            </div>
            <Show when=move || confirming.get() && keep.get() == Keep::Data>
                <div class="banner banner-warn" role="alert">
                    <p>
                        {move || format!("Remove {}? It is stopped first. Its data folder stays: ", name())}
                        <code>{move || node().info.with(|info| info.data_dir.clone())}</code>
                    </p>
                    <div class="buttons">
                        <button
                            type="button"
                            class="danger"
                            disabled=move || removing.get()
                            on:click=move |_| remove()
                        >
                            {move || if removing.get() { "Removing…" } else { "Remove" }}
                        </button>
                        <button
                            type="button"
                            disabled=move || removing.get()
                            on:click=move |_| confirming.set(false)
                        >
                            "Cancel"
                        </button>
                    </div>
                </div>
            </Show>
            <Show when=move || confirming.get() && keep.get() == Keep::Nothing>
                <TypedConfirm
                    word=DELETE_WORD
                    action="Remove and delete"
                    busy_label="Removing…"
                    busy=Signal::derive(move || removing.get())
                    on_confirm=Callback::new(move |()| remove())
                    on_cancel=Callback::new(move |()| confirming.set(false))
                    class="delete-confirm"
                >
                    <p>
                        {move || format!("This stops {} and deletes its chain state in ", name())}
                        <code>{move || node().info.with(|info| state_dir(&info.data_dir))}</code>
                        {move || {
                            // A node added later has a folder of its own, which goes too; the
                            // first node keeps its files in the launcher's own folders, which
                            // stay but for its stored history.
                            match node().info.with(|info| info.own_folder.clone()) {
                                Some(folder) => view! {
                                    ", then its folder "
                                    <code>{folder}</code>
                                    ". The node leaves the list."
                                }
                                .into_any(),
                                None => "; its stored history goes too, and the rest of its data folder and the launcher's own files stay. The node leaves the list."
                                    .into_any(),
                            }
                        }}
                    </p>
                </TypedConfirm>
            </Show>
            <OutcomeNote outcome=outcome.signal() block=true />
        </fieldset>
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::{ExitClass, Network, NodeId, NodeKind, Phase};

    use super::*;

    fn info() -> NodeInfo {
        NodeInfo {
            id: NodeId::new("zebrad-testnet").unwrap(),
            name: "Zebra · Testnet".into(),
            kind: NodeKind::Zebrad,
            network: Network::Testnet,
            data_dir: "/data/nodes/zebrad-testnet".into(),
            own_folder: Some("/data/nodes/zebrad-testnet".into()),
            ports: NodeKind::Zebrad.default_ports(Network::Testnet),
            program: NodeProgram::Bundled,
            autostart: true,
            stop_grace_secs: 60,
        }
    }

    #[test]
    fn only_what_changed_is_sent() {
        let stored = info();
        assert_eq!(Fields::of(&stored).update(&stored), None);
        let padded = Fields {
            name: " Zebra · Testnet ".into(),
            ..Fields::of(&stored)
        };
        assert_eq!(
            padded.update(&stored),
            None,
            "a padded name is the same name"
        );
        let mut ports = stored.ports.clone();
        ports[1].port = 28_232;
        let release = NodeProgram::Release {
            tag: "v7.3.0".into(),
        };
        let edited = Fields {
            name: "Test bench".into(),
            autostart: false,
            ports: ports.clone(),
            program: release.clone(),
        };
        assert_eq!(
            edited.update(&stored),
            Some(NodeUpdate {
                name: Some("Test bench".into()),
                autostart: Some(false),
                ports: Some(ports.clone()),
                program: Some(release.clone()),
                ..NodeUpdate::default()
            })
        );
        let ports_only = Fields {
            ports: ports.clone(),
            ..Fields::of(&stored)
        };
        assert_eq!(
            ports_only.update(&stored),
            Some(NodeUpdate {
                ports: Some(ports),
                ..NodeUpdate::default()
            }),
            "the program it runs is not sent again"
        );
        let program_only = Fields {
            program: release.clone(),
            ..Fields::of(&stored)
        };
        assert_eq!(
            program_only.update(&stored),
            Some(NodeUpdate {
                program: Some(release),
                ..NodeUpdate::default()
            }),
            "nor the ports it has"
        );
    }

    #[test]
    fn restart_is_offered_while_the_run_has_another_program_or_older_ports() {
        let stored = info();
        let status = |phase, run, program: &NodeProgram| Status {
            phase,
            run,
            program: Some(program.clone()),
            ..Status::default()
        };
        let running = |run| status(Phase::Running, run, &NodeProgram::Bundled);
        assert_eq!(restart_takes(&stored, &running(3), None), None);
        // A release saved while the node runs waits for its next start, past a crash restart.
        let release = NodeInfo {
            program: NodeProgram::Release {
                tag: "v7.3.0".into(),
            },
            ..info()
        };
        assert_eq!(restart_takes(&release, &running(3), None), Some("program"));
        assert_eq!(
            restart_takes(&release, &running(4), None),
            Some("program"),
            "a crash restart runs the old program"
        );
        let started = status(Phase::Starting, 5, &release.program);
        assert_eq!(restart_takes(&release, &started, None), None);
        // Ports saved during run 3 wait for another run, unless saved back.
        let mut moved = info();
        moved.ports[1].port = 28_232;
        let saved = Some((3, stored.ports.as_slice()));
        assert_eq!(restart_takes(&moved, &running(3), saved), Some("ports"));
        assert_eq!(restart_takes(&moved, &running(4), saved), None);
        assert_eq!(restart_takes(&stored, &running(3), saved), None);
        let both = NodeInfo {
            program: release.program.clone(),
            ..moved
        };
        assert_eq!(
            restart_takes(&both, &running(3), saved),
            Some("program and ports")
        );
        let crashed = Phase::Failed {
            class: ExitClass::Crash,
        };
        for settled in [Phase::Stopped, crashed] {
            let status = status(settled, 3, &NodeProgram::Bundled);
            assert_eq!(
                restart_takes(&both, &status, saved),
                None,
                "the next start takes them"
            );
        }
    }

    #[test]
    fn a_refused_port_or_program_is_named_under_its_field() {
        let mut ports = info().ports;
        ports[1].port = 9_999;
        let ports_and_name = NodeUpdate {
            name: Some("Test bench".into()),
            ports: Some(ports),
            ..NodeUpdate::default()
        };
        let in_use = "the RPC port 9999 is in use by another program";
        assert_eq!(refused_field(&ports_and_name, in_use), Some(Field::Ports));
        assert_eq!(
            refused_field(&ports_and_name, "another node is called \"Test bench\""),
            None,
            "the form's own note says the rest"
        );
        let program = NodeUpdate {
            program: Some(NodeProgram::File {
                path: "/opt/zebrad".into(),
            }),
            autostart: Some(false),
            ..NodeUpdate::default()
        };
        assert_eq!(
            refused_field(&program, "this is zakurad, not zebrad"),
            Some(Field::Program)
        );
    }

    #[test]
    fn a_name_is_not_empty_not_too_long_and_not_another_nodes() {
        let others = vec!["Zebra · Mainnet".to_owned()];
        assert_eq!(name_problem("Test bench", &others), None);
        assert!(name_problem("  ", &others).is_some());
        assert!(name_problem(&"x".repeat(NodeInfo::MAX_NAME_LEN + 1), &others).is_some());
        assert!(name_problem("zebra · mainnet", &others).is_some());
    }

    #[test]
    fn a_save_fills_only_its_own_nodes_form() {
        let (a, b) = ("zebrad-testnet", "zebrad-mainnet");
        let saved = NodeInfo {
            name: "Test bench".into(),
            autostart: false,
            ..info()
        };
        let name = "Zebra · Testnet";
        assert_eq!(
            after_save(&a, &a, name, Ok(&saved)),
            (Some(Fields::of(&saved)), Some(Ok("Saved.".into())))
        );
        assert_eq!(
            after_save(&a, &a, name, Err("disk full".into())),
            (None, Some(Err("Could not save: disk full".into())))
        );
        // B was picked while A's save was under way: B's form keeps B's own values, and
        // says nothing of a save it did not make, unless it failed, naming the node.
        assert_eq!(after_save(&a, &b, name, Ok(&saved)), (None, None));
        assert_eq!(
            after_save(&a, &b, name, Err("disk full".into())),
            (
                None,
                Some(Err("Could not save Zebra · Testnet: disk full".into()))
            )
        );
    }
}

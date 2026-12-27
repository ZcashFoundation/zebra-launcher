//! The first-run flow: a modal wizard shown while `settings.first_run_done` is false, over an
//! empty window (the app shell is not mounted meanwhile). It cannot be dismissed; Finish
//! records completion (`complete_first_run`) and starts the first node, a bundled Zebra, which
//! the backend does not start at launch until then. The network and the data folder chosen
//! here are the first node's (`update_node`, `choose_data_dir`).
//!
//! The second step also picks what to run: Zebra, Zakura or both. Zakura is added through the
//! add-node dialog, which opens on its details once the wizard closes ([`AddPreset`]); with
//! Zakura alone, the Zebra node is removed once Zakura is added, and stays, stopped, if the
//! dialog is cancelled.
//!
//! Steps: welcome, what to run (nodes, network, data folder), update mode, and notes.
//! [`Wizard`] holds the choices and makes the backend calls; each step's body is a plain
//! function over it, and [`FirstRun`] is the shell: the step count, the title, the error line
//! and the Back, Next and Finish footer, which saves what a step chose.

use launcher_types::{
    FirstRunInfo, Network, NodeId, NodeInfo, NodeKind, NodeUpdate, Phase, Settings, UpdateMode,
};
use leptos::{prelude::*, task::spawn_local};

use steps::{data_step, notes_step, updates_step, welcome_step};

use crate::{api, app::AppState, components::add_node::AddPreset};

mod steps;

/// One page of the wizard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Welcome,
    Data,
    Updates,
    Notes,
}

impl Step {
    fn title(self) -> &'static str {
        match self {
            Step::Welcome => "Welcome to Zeal",
            Step::Data => "What to run",
            Step::Updates => "Zeal updates",
            Step::Notes => "Before you finish",
        }
    }
}

/// The steps shown, in order.
const STEPS: [Step; 4] = [Step::Welcome, Step::Data, Step::Updates, Step::Notes];

/// Which node implementations the first run sets up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Zebra,
    Zakura,
    Both,
}

impl Pick {
    /// The choices, with their labels and hints, in the order shown.
    const OPTIONS: [(Pick, &'static str, &'static str); 3] = [
        (
            Pick::Zebra,
            "Zebra",
            "the Zcash Foundation's node, bundled with Zeal",
        ),
        (
            Pick::Zakura,
            "Zakura",
            "a Zebra fork with pruning and snapshots",
        ),
        (
            Pick::Both,
            "Zebra and Zakura",
            "side by side, to compare how they do and what they cost",
        ),
    ];

    fn label(self) -> &'static str {
        Self::OPTIONS
            .iter()
            .find(|(pick, _, _)| *pick == self)
            .map_or("", |(_, label, _)| label)
    }

    /// Whether the bundled Zebra node, which the wizard sets up, is kept and started.
    fn runs_zebra(self) -> bool {
        self != Pick::Zakura
    }

    /// Whether the add-node dialog opens for Zakura once the wizard closes.
    fn adds_zakura(self) -> bool {
        self != Pick::Zebra
    }

    /// The label of the last step's button.
    fn finish_label(self) -> &'static str {
        match self {
            Pick::Zebra => "Finish and start Zebra",
            Pick::Zakura => "Finish and add Zakura",
            Pick::Both => "Finish, start Zebra and add Zakura",
        }
    }
}

/// True when the backend reports the first node starting or running.
async fn already_running(state: AppState) -> bool {
    let node = state.nodes.with_untracked(|nodes| nodes[0].id());
    api::get_status(&node)
        .await
        .is_ok_and(|status| matches!(status.phase, Phase::Starting | Phase::Running))
}

/// Gives the first node `network`. While the first run is not done, the backend gives the
/// node the network's id too, so the list is read again.
async fn save_network(state: AppState, network: Network) -> Result<(), String> {
    let node = state.nodes.with_untracked(|nodes| nodes[0].id());
    let update = NodeUpdate {
        network: Some(network),
        ..NodeUpdate::default()
    };
    api::update_node(&node, update)
        .await
        .map_err(|error| format!("Could not save the network: {error}"))?;
    if let Ok(list) = api::list_nodes().await {
        state.apply_nodes(list);
    }
    Ok(())
}

/// Turns off starting the first (Zebra) node when Zeal opens.
async fn keep_zebra_stopped(state: AppState) -> Result<(), String> {
    let node = state.nodes.with_untracked(|nodes| nodes[0].id());
    let update = NodeUpdate {
        autostart: Some(false),
        ..NodeUpdate::default()
    };
    api::update_node(&node, update)
        .await
        .map_err(|error| format!("Could not keep Zebra stopped: {error}"))?;
    if let Ok(list) = api::list_nodes().await {
        state.apply_nodes(list);
    }
    Ok(())
}

/// Saves a change to the current settings and publishes what was stored.
async fn save_settings(state: AppState, change: impl FnOnce(&mut Settings)) -> Result<(), String> {
    let mut settings = state
        .settings
        .get_untracked()
        .ok_or("the settings are not loaded yet")?;
    change(&mut settings);
    let stored = api::set_settings(settings)
        .await
        .map_err(|error| format!("Could not save the settings: {error}"))?;
    state.settings.set(Some(stored));
    Ok(())
}

/// The wizard's choices and the calls that act on them, shared by the shell and the steps.
/// Every field is a signal, so the struct is `Copy`. Whether the wizard is shown is the
/// shell's, as its caller owns that signal.
#[derive(Clone, Copy)]
struct Wizard {
    state: AppState,
    /// What the backend found on this computer, `None` while it looks.
    info: RwSignal<Option<Result<FirstRunInfo, String>>>,
    step: RwSignal<Step>,
    /// A backend call is in flight.
    busy: RwSignal<bool>,
    /// Why the last action failed, shown under the step until the next action.
    error: RwSignal<Option<String>>,
    /// Data step: the chosen directory and its free space (`None`: the default).
    chosen: RwSignal<Option<(String, Option<u64>)>>,
    /// True while the free space of a folder chosen in an earlier run is being read.
    probing: RwSignal<bool>,
    network: RwSignal<Network>,
    /// Data step: which nodes to set up.
    pick: RwSignal<Pick>,
    /// Updates step: Notify is preselected.
    update_mode: RwSignal<UpdateMode>,
    /// Set when the settings were saved but zebrad did not start.
    start_error: RwSignal<Option<String>>,
}

impl Wizard {
    fn new() -> Self {
        Self {
            state: AppState::get(),
            info: RwSignal::new(None),
            step: RwSignal::new(Step::Welcome),
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
            chosen: RwSignal::new(None),
            probing: RwSignal::new(false),
            network: RwSignal::new(Network::Mainnet),
            pick: RwSignal::new(Pick::Zebra),
            update_mode: RwSignal::new(UpdateMode::Notify),
            start_error: RwSignal::new(None),
        }
    }

    /// Asks the backend what is on this computer. A data folder the first node has that is not
    /// the default was chosen in an earlier, unfinished run of the wizard: it is shown as the
    /// choice, with its free space read again.
    fn load_info(self) {
        self.info.set(None);
        spawn_local(async move {
            let info = api::get_first_run_info()
                .await
                .map_err(|error| format!("Could not look at this computer: {error}"));
            if let Ok(info) = &info {
                let dir = self.state.nodes.with_untracked(|nodes| {
                    nodes[0].info.with_untracked(|node| node.data_dir.clone())
                });
                if dir != info.default_data_dir && self.chosen.with_untracked(Option::is_none) {
                    self.chosen.set(Some((dir.clone(), None)));
                    self.refresh_stored_dir(dir);
                }
            }
            self.info.set(Some(info));
        });
    }

    /// A folder chosen in an earlier, unfinished run of the wizard: read the free space there
    /// (read-only, creating nothing). Nothing waits for it; until it answers, or if it fails,
    /// the space shows as unknown.
    fn refresh_stored_dir(self, dir: String) {
        self.probing.set(true);
        spawn_local(async move {
            let free = api::free_space(dir.clone()).await.ok().flatten();
            // Unless another folder was chosen meanwhile.
            self.chosen.update(|current| {
                if let Some((current_dir, current_free)) = current
                    && *current_dir == dir
                    && current_free.is_none()
                {
                    *current_free = free;
                }
            });
            self.probing.set(false);
        });
    }

    /// The data directory in use, its free space and whether it is the default, tracked.
    fn current_dir(self) -> Option<(String, Option<u64>, bool)> {
        if let Some((dir, free)) = self.chosen.get() {
            return Some((dir, free, false));
        }
        self.info.with(|info| match info {
            Some(Ok(info)) => Some((
                info.default_data_dir.clone(),
                info.free_bytes_at_default,
                true,
            )),
            _ => None,
        })
    }

    /// Stores `path` as the data directory, or the folder the picker gives when `None`.
    fn choose(self, path: Option<String>) {
        self.busy.set(true);
        self.error.set(None);
        spawn_local(async move {
            let path = match path {
                Some(path) => Some(path),
                None => match api::pick_data_dir().await {
                    Ok(path) => path,
                    Err(failure) => {
                        self.error
                            .set(Some(format!("Could not open the folder picker: {failure}")));
                        None
                    }
                },
            };
            if let Some(path) = path {
                let node = self.state.nodes.with_untracked(|nodes| nodes[0]);
                match api::choose_data_dir(&node.id(), path).await {
                    Ok(choice) => {
                        let default = self.info.with_untracked(|info| match info {
                            Some(Ok(info)) => Some(info.default_data_dir.clone()),
                            _ => None,
                        });
                        let dir = choice.node.data_dir.clone();
                        self.chosen.set(
                            (default.as_deref() != Some(dir.as_str()))
                                .then_some((dir, choice.free_bytes)),
                        );
                        node.info.set(choice.node);
                    }
                    Err(failure) => {
                        self.error
                            .set(Some(format!("Could not use that folder: {failure}")));
                    }
                }
            }
            self.busy.set(false);
        });
    }
}

/// The first-run wizard. `open` is true while it is shown; the caller mounts nothing behind it
/// meanwhile. `on_add` opens the add-node dialog for Zakura.
#[component]
pub fn FirstRun(open: RwSignal<bool>, on_add: Callback<AddPreset>) -> impl IntoView {
    let wizard = Wizard::new();
    let Wizard {
        state,
        info,
        step,
        busy,
        error,
        start_error,
        ..
    } = wizard;

    // Open once the settings say the flow is due and the backend's nodes are known, starting
    // from the first node's network and folder.
    Effect::new(move |_| {
        let due = state
            .settings
            .with(|settings| settings.as_ref().is_some_and(|s| !s.first_run_done));
        if due && state.nodes_loaded.get() && !open.get_untracked() {
            let network = state
                .nodes
                .with_untracked(|nodes| nodes[0].info.with_untracked(|info| info.network));
            wizard.network.set(network);
            open.set(true);
            wizard.load_info();
        }
    });

    let position = move || {
        let current = step.get();
        STEPS.iter().position(|s| *s == current).unwrap_or(0)
    };
    let go = move |offset: isize| {
        let current = STEPS
            .iter()
            .position(|s| *s == step.get_untracked())
            .unwrap_or(0);
        if let Some(next) = current
            .checked_add_signed(offset)
            .and_then(|index| STEPS.get(index))
        {
            error.set(None);
            step.set(*next);
        }
    };

    // Next saves what the step chose before moving on.
    let next = move |_| {
        let current = step.get_untracked();
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let saved = match current {
                Step::Data => save_network(state, wizard.network.get_untracked()).await,
                Step::Updates => {
                    let mode = wizard.update_mode.get_untracked();
                    save_settings(state, |s| s.update_mode = mode).await
                }
                _ => Ok(()),
            };
            busy.set(false);
            match saved {
                Ok(()) => go(1),
                Err(failure) => error.set(Some(failure)),
            }
        });
    };

    // With Zakura alone, the Zebra node the wizard set up goes once Zakura is added. Its data
    // is kept: it never ran, and the folder may be one the user chose.
    let remove_zebra = Callback::new(move |_added: NodeId| {
        spawn_local(async move {
            let zebra = state.nodes.with_untracked(|nodes| {
                nodes
                    .iter()
                    .map(|node| node.info.get_untracked())
                    .find(|info| info.kind == NodeKind::Zebrad)
            });
            let Some(NodeInfo {
                id: zebra, name, ..
            }) = zebra
            else {
                return;
            };
            match api::remove_node(&zebra, false).await {
                Ok(_) => {
                    if let Ok(list) = api::list_nodes().await {
                        state.apply_nodes(list);
                    }
                }
                Err(failure) => state
                    .backend_error
                    .set(Some(format!("Could not remove {name}: {failure}"))),
            }
        });
    });
    // Closing the wizard opens the add-node dialog when Zakura was chosen.
    let close = move || {
        if !open.get_untracked() {
            return;
        }
        open.set(false);
        let pick = wizard.pick.get_untracked();
        if pick.adds_zakura() {
            on_add.run(AddPreset {
                kind: NodeKind::Zakura,
                network: wizard.network.get_untracked(),
                then: (!pick.runs_zebra()).then_some(remove_zebra),
            });
        }
    };

    // Finish closes the wizard once the first node is starting: the start's own answer waits
    // for zebrad's RPC, up to 30 s. A start refused before zebrad ran is answered before that.
    let finishing = RwSignal::new(false);
    Effect::new(move |_| {
        let started = state.nodes.with(|nodes| {
            nodes.first().is_some_and(|node| {
                node.status
                    .with(|status| matches!(status.phase, Phase::Starting | Phase::Running))
            })
        });
        if finishing.get() && started {
            close();
        }
    });

    let finish = move |_| {
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            // With Zakura alone, Zebra must not start at the next launch if the add-node
            // dialog is cancelled or Zeal closes before Zakura is added.
            if !wizard.pick.get_untracked().runs_zebra() {
                if let Err(failure) = keep_zebra_stopped(state).await {
                    busy.set(false);
                    error.set(Some(failure));
                    return;
                }
            }
            match api::complete_first_run().await {
                Ok(()) => {
                    state.settings.update(|settings| {
                        if let Some(settings) = settings {
                            settings.first_run_done = true;
                        }
                    });
                    if !wizard.pick.get_untracked().runs_zebra() {
                        busy.set(false);
                        close();
                        return;
                    }
                    finishing.set(true);
                    let node = state.nodes.with_untracked(|nodes| nodes[0].id());
                    match api::start_node(&node).await {
                        Ok(()) => close(),
                        // Nothing starts zebrad before the first run is done, but if it runs
                        // anyway, the start failing is not a problem: the node is up.
                        Err(_) if already_running(state).await => close(),
                        // The wizard closed when the node began starting: its status shows
                        // how the start ended.
                        Err(_) if !open.get_untracked() => {}
                        Err(failure) => start_error.set(Some(failure.to_string())),
                    }
                }
                Err(failure) => error.set(Some(format!("Could not finish: {failure}"))),
            }
            busy.set(false);
        });
    };

    let body = move || match step.get() {
        Step::Welcome => welcome_step().into_any(),
        Step::Data => data_step(wizard).into_any(),
        Step::Updates => updates_step(wizard).into_any(),
        Step::Notes => notes_step(wizard).into_any(),
    };

    let footer = move || {
        if let Some(failure) = start_error.get() {
            return view! {
                <div class="banner banner-error" role="alert">
                    {format!(
                        "Setup is saved, but Zebra did not start: {failure}. You can start it from its Dashboard."
                    )}
                </div>
                <div class="buttons wizard-nav">
                    <span class="spacer"></span>
                    <button type="button" class="primary" on:click=move |_| close()>
                        "Close"
                    </button>
                </div>
            }
            .into_any();
        }
        let current = step.get();
        let is_last = STEPS.last() == Some(&current);
        // Next waits for the first-run info on the data step, since the next steps use it.
        let blocked =
            move || current == Step::Data && !info.with(|info| matches!(info, Some(Ok(_))));
        view! {
            <div class="buttons wizard-nav">
                <button
                    type="button"
                    disabled=move || busy.get() || current == Step::Welcome
                    on:click=move |_| go(-1)
                >
                    "Back"
                </button>
                <span class="spacer"></span>
                {if is_last {
                    view! {
                        <button
                            type="button"
                            class="primary"
                            disabled=move || busy.get()
                            on:click=finish
                        >
                            {move || {
                                if busy.get() {
                                    "Finishing…"
                                } else {
                                    wizard.pick.get().finish_label()
                                }
                            }}
                        </button>
                    }
                        .into_any()
                } else {
                    view! {
                        <button
                            type="button"
                            class="primary"
                            disabled=move || busy.get() || blocked()
                            on:click=next
                        >
                            "Next"
                        </button>
                    }
                        .into_any()
                }}
            </div>
        }
        .into_any()
    };

    move || {
        open.get().then(|| {
            view! {
                <div class="modal-backdrop">
                    <div
                        class="modal"
                        role="dialog"
                        aria-modal="true"
                        aria-labelledby="first-run-title"
                    >
                        <p class="muted step-count">
                            {move || {
                                format!(
                                    "Step {} of {}",
                                    position() + 1,
                                    STEPS.len(),
                                )
                            }}
                        </p>
                        <h2 id="first-run-title">{move || step.get().title()}</h2>
                        <div>{body}</div>
                        {move || {
                            error
                                .get()
                                .map(|error| {
                                    view! {
                                        <p class="error" role="alert">
                                            {error}
                                        </p>
                                    }
                                })
                        }}
                        {footer}
                    </div>
                </div>
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_pick_keeps_zebra_or_adds_zakura_or_both() {
        let does = |pick: Pick| (pick.runs_zebra(), pick.adds_zakura());
        assert_eq!(does(Pick::Zebra), (true, false));
        assert_eq!(does(Pick::Zakura), (false, true));
        assert_eq!(does(Pick::Both), (true, true));
    }

    #[test]
    fn the_finish_button_names_what_happens() {
        assert_eq!(Pick::Zebra.finish_label(), "Finish and start Zebra");
        assert_eq!(Pick::Zakura.finish_label(), "Finish and add Zakura");
        assert_eq!(
            Pick::Both.finish_label(),
            "Finish, start Zebra and add Zakura"
        );
        assert_eq!(Pick::Both.label(), "Zebra and Zakura");
    }
}

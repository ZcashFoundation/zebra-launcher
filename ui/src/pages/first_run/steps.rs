//! The bodies of the wizard's steps: a plain function over [`Wizard`] per step, which the shell
//! in `pages/first_run.rs` renders for the current one. A step reads and sets the wizard's
//! signals and calls its actions; moving between steps, and saving what a step chose, is the
//! shell's.

use launcher_types::Network;
use leptos::prelude::*;

use super::{Pick, Wizard};
use crate::{
    components::{radio_choice::RadioChoice, rows::Rows, update_mode_choice::UpdateModeChoice},
    format::{bytes, is_low_space, state_dir},
    pages::node_settings::fields::free_space_text,
    update_text::update_mode_text,
};

/// The welcome step: what Zeal is for and what a full node needs.
pub(super) fn welcome_step() -> impl IntoView {
    view! {
        <p>
            "Zeal runs Zcash nodes (Zebra, Zakura) and shows how they are doing and what they cost, side by side."
        </p>
        <p>
            "A full node downloads and verifies the whole Zcash chain. On Mainnet that is hundreds of GB, and the first sync can take a day or more."
        </p>
        <p class="muted">"Nothing is downloaded until you finish."</p>
    }
}

/// The warning shown below 300 GB of free space. The user may continue anyway.
fn low_space_warning(free_bytes: Option<u64>) -> Option<impl IntoView> {
    let free = free_bytes.filter(|_| is_low_space(free_bytes))?;
    Some(view! {
        <div class="banner banner-warn" role="status">
            {format!(
                "Only {} free there. Mainnet needs hundreds of GB, and the chain keeps growing. Choose a folder on a bigger drive, or continue if you use Testnet or will free up space.",
                bytes(free),
            )}
        </div>
    })
}

/// The data step: which nodes to run, the network, and Zebra's data folder with its free space.
/// Zakura's folder and program are chosen in the add-node dialog after the wizard.
pub(super) fn data_step(wizard: Wizard) -> impl IntoView {
    let Wizard { network, pick, .. } = wizard;
    view! {
        <fieldset class="choices">
            <legend>"Nodes"</legend>
            <RadioChoice
                name="first-run-nodes"
                options=Pick::OPTIONS.to_vec()
                selected=Signal::derive(move || Some(pick.get()))
                on_select=Callback::new(move |value| pick.set(value))
            />
        </fieldset>
        <fieldset class="choices">
            <legend>"Network"</legend>
            <RadioChoice
                name="first-run-network"
                options=vec![
                    (Network::Mainnet, Network::Mainnet.as_str(), "the real Zcash network"),
                    (
                        Network::Testnet,
                        Network::Testnet.as_str(),
                        "the public test network, with worthless coins and a much smaller chain",
                    ),
                ]
                selected=Signal::derive(move || Some(network.get()))
                on_select=Callback::new(move |value| network.set(value))
                value=Network::as_str
            />
        </fieldset>
        {move || {
            if pick.get().runs_zebra() {
                zebra_folder(wizard).into_any()
            } else {
                view! {
                    <p class="muted">"Zeal asks for Zakura's program and data folder next."</p>
                }
                    .into_any()
            }
        }}
    }
}

/// The data folder of the Zebra node the wizard sets up: where its chain state goes, the free
/// space there, and the buttons that change it.
fn zebra_folder(wizard: Wizard) -> impl IntoView {
    let Wizard {
        info,
        busy,
        chosen,
        probing,
        pick,
        ..
    } = wizard;
    view! {
        <h3>{move || if pick.get().adds_zakura() { "Zebra's data folder" } else { "Data folder" }}</h3>
        {move || match info.get() {
            None => view! { <p class="muted">"Looking at this computer…"</p> }.into_any(),
            Some(Err(failure)) => {
                view! {
                    <div class="banner banner-error" role="alert">
                        <span>{failure}</span>
                        " "
                        <button type="button" on:click=move |_| wizard.load_info()>
                            "Retry"
                        </button>
                    </div>
                }
                    .into_any()
            }
            Some(Ok(info)) => {
                let default_dir = info.default_data_dir.clone();
                view! {
                    {move || {
                        wizard
                            .current_dir()
                            .map(|(dir, free, is_default)| {
                                let space = if free.is_none() && probing.get() {
                                    "checking the free space…".to_owned()
                                } else {
                                    free_space_text(free)
                                };
                                view! {
                                    <Rows rows=vec![
                                        (
                                            "Data folder",
                                            view! {
                                                <code class="data-dir">{dir.clone()}</code>
                                                {is_default.then_some(" (default)")}
                                            }
                                                .into_any(),
                                        ),
                                        ("Chain state", view! { <code>{state_dir(&dir)}</code> }.into_any()),
                                        ("Space", space.into_any()),
                                    ] />
                                    {low_space_warning(free)}
                                }
                            })
                    }}
                    <div class="buttons">
                        <button
                            type="button"
                            disabled=move || busy.get()
                            on:click=move |_| wizard.choose(None)
                        >
                            "Choose another folder…"
                        </button>
                        {move || {
                            let default_dir = default_dir.clone();
                            chosen
                                .with(Option::is_some)
                                .then(|| {
                                    view! {
                                        <button
                                            type="button"
                                            disabled=move || busy.get()
                                            on:click=move |_| wizard.choose(Some(default_dir.clone()))
                                        >
                                            "Use the default"
                                        </button>
                                    }
                                })
                        }}
                    </div>
                }
                    .into_any()
            }
        }}
    }
}

/// The updates step: how Zeal keeps itself up to date.
pub(super) fn updates_step(wizard: Wizard) -> impl IntoView {
    let update_mode = wizard.update_mode;
    view! {
        <p>"How should Zeal keep itself up to date?"</p>
        <fieldset class="choices">
            <legend>"Updates"</legend>
            <UpdateModeChoice
                name="first-run-update-mode"
                selected=Signal::derive(move || Some(update_mode.get()))
                on_select=Callback::new(move |mode| update_mode.set(mode))
            />
        </fieldset>
        <p class="muted">
            "Zeal bundles Zebra, and each Zebra release stops working some months after it is published, so a Zeal that is never updated stops syncing. You can change this later in Zeal settings."
        </p>
    }
}

/// The notes step: the firewall prompt, where the logs are, and a summary of the choices.
pub(super) fn notes_step(wizard: Wizard) -> impl IntoView {
    let network = wizard.network;
    let pick = wizard.pick.get_untracked();
    let mode_label = update_mode_text(wizard.update_mode.get_untracked()).0;
    let mut rows = vec![("Nodes", pick.label().into_any())];
    if pick.runs_zebra() {
        rows.push((
            if pick.adds_zakura() {
                "Zebra's data folder"
            } else {
                "Data folder"
            },
            view! { <code>{move || wizard.current_dir().map(|(dir, _, _)| dir)}</code> }.into_any(),
        ));
    }
    rows.push(("Network", (move || network.get().as_str()).into_any()));
    rows.push(("Updates", mode_label.into_any()));
    view! {
        <p>
            "When a node starts, your system may ask whether it may accept incoming connections. Allowing it helps the Zcash network; the node still syncs if you deny it."
        </p>
        <p>"Logs: Zeal settings → Help → Open logs folder."</p>
        <Rows rows />
    }
}

//! Parts of a node's Settings tab: the stop grace check, its data folder row and "Delete chain
//! data".

use launcher_types::{OpenTarget, STOP_GRACE_SECS};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::{AppState, Tab},
    backend,
    components::{
        icons::warning_icon, outcome_note::OutcomeNote, transient::Transient,
        typed_confirm::TypedConfirm,
    },
    format::{bytes, data_change_allowed, is_low_space, state_dir},
};

/// The word to type before node data is deleted, here and in the first-run wizard.
pub(crate) const DELETE_WORD: &str = "delete";

/// Checks the stop grace field against the range the backend accepts, [`STOP_GRACE_SECS`].
pub(crate) fn parse_stop_grace(text: &str) -> Result<u64, String> {
    match text.trim().parse::<u64>() {
        Ok(secs) if STOP_GRACE_SECS.contains(&secs) => Ok(secs),
        _ => Err(format!(
            "Enter a whole number of seconds from {} to {}.",
            STOP_GRACE_SECS.start(),
            STOP_GRACE_SECS.end()
        )),
    }
}

/// "212.4 GB free", or a note that it is unknown: the data folder row here and the wizard's
/// data step.
pub(crate) fn free_space_text(free: Option<u64>) -> String {
    match free {
        Some(free) => format!("{} free", bytes(free)),
        None => "free space unknown".to_owned(),
    }
}

/// The note after the data folder was changed: the free space there, with the warning when
/// Mainnet would not fit.
fn data_dir_saved_text(free: Option<u64>) -> String {
    let mut text = match free {
        Some(free) => format!("Saved. {} free there.", bytes(free)),
        None => "Saved. The free space there could not be read.".to_owned(),
    };
    if is_low_space(free) {
        text.push_str(" Mainnet needs hundreds of GB; this drive may fill up.");
    }
    text
}

/// A change in flight on this page. Only one runs at a time: a Save that changes the node's
/// network, a data folder change and a node data deletion each hold the node's data permit
/// (and the first two its config permit) in the backend, so one started beside another would
/// be refused as busy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mutation {
    Save,
    DataDir,
    DeleteNodeData,
}

/// True while the backend accepts data changes for the selected node (stopped or failed).
pub(crate) fn data_change_open(state: AppState) -> impl Fn() -> bool + Copy {
    move || {
        state
            .node()
            .status
            .with(|status| data_change_allowed(&status.phase))
    }
}

/// Shows the free space read at `dir`.
fn take_free_space(
    dir_in_use: Memo<Option<String>>,
    free_in_use: RwSignal<Option<Option<u64>>>,
    dir: &str,
    free: Option<u64>,
) {
    // Unless the folder changed meanwhile, or the row went away: the task outlives it, and a
    // second node unmounts it while a read on a slow volume is still out.
    if dir_in_use.try_with_untracked(|current| current.as_deref() == Some(dir)) == Some(true) {
        free_in_use.try_set(Some(free));
    }
}

/// Reads the free space at the folder in use with `read` each time the row comes `on_screen`,
/// and while it is, when the folder changes or a deletion of the node data ends (`deleting`
/// goes false). The node's Settings stays mounted ([`crate::app::Tab::stays_mounted`]): its first read,
/// while Zeal opens, would otherwise be its last, for days with the window in the tray. A new
/// folder's figure is unread until its read lands; the same folder's stays until the new one.
fn read_free_space(
    dir_in_use: Memo<Option<String>>,
    on_screen: Signal<bool>,
    deleting: Signal<bool>,
    free_in_use: RwSignal<Option<Option<u64>>>,
    read: impl Fn(String) + 'static,
) {
    Effect::new(move |read_for: Option<Option<String>>| {
        let dir = dir_in_use.get();
        if read_for.as_ref() != Some(&dir) {
            free_in_use.set(None);
        }
        if on_screen.get()
            && !deleting.get()
            && let Some(dir) = &dir
        {
            read(dir.clone());
        }
        dir
    });
}

/// The node's data folder with its free space, "Change…" (folder picker, then
/// `choose_data_dir`) while the node is stopped, unless headless.toml names it (`declared`), and
/// "Open" on the desktop. A change is saved right away, not by the save bar.
#[component]
pub(crate) fn DataDirRow(busy: RwSignal<Option<Mutation>>, declared: Memo<bool>) -> impl IntoView {
    let state = AppState::get();
    let allowed = data_change_open(state);
    let outcome = Transient::<Result<String, String>>::new();
    // The free space at the folder in use, read (read-only) each time the page comes on screen
    // and while it is, when the folder changes or Delete node data ends ([`read_free_space`]).
    let dir_in_use = Memo::new(move |_| {
        state
            .nodes_loaded
            .get()
            .then(|| state.node().info.with(|info| info.data_dir.clone()))
    });
    let on_screen = Memo::new(move |_| state.tab.get() == Tab::NodeSettings && state.shown.get());
    let deleting = Memo::new(move |_| busy.get() == Some(Mutation::DeleteNodeData));
    // `None` while unread; `Some(None)` when the backend could not tell.
    let free_in_use = RwSignal::new(None::<Option<u64>>);
    let read = move |dir: String| {
        spawn_local(async move {
            let free = api::free_space(dir.clone()).await.ok().flatten();
            take_free_space(dir_in_use, free_in_use, &dir, free);
        });
    };
    // The probe reads the server's disk, which a website viewer may not.
    if backend::can_write() {
        read_free_space(
            dir_in_use,
            on_screen.into(),
            deleting.into(),
            free_in_use,
            read,
        );
    }

    let change = move |_| {
        if busy.get_untracked().is_some() {
            return;
        }
        busy.set(Some(Mutation::DataDir));
        outcome.clear();
        let node = state.node_untracked();
        // Read before the picker's await, for the same reason as Save.
        let id = node.id();
        spawn_local(async move {
            // Nothing to say when the picker was cancelled.
            let saved = match api::pick_data_dir().await {
                Ok(None) => None,
                Ok(Some(path)) => Some(match api::choose_data_dir(&id, path).await {
                    Ok(choice) => {
                        node.info.set(choice.node);
                        Ok(data_dir_saved_text(choice.free_bytes))
                    }
                    Err(error) => Err(format!("Could not use that folder: {error}")),
                }),
                Err(error) => Some(Err(format!("Could not open the folder picker: {error}"))),
            };
            if let Some(saved) = saved {
                outcome.report(saved);
            }
            busy.set(None);
        });
    };

    let open = move |_| {
        outcome.clear();
        let id = state.node_untracked().id();
        spawn_local(async move {
            if let Err(failure) = api::open_path(OpenTarget::DataDir, Some(&id)).await {
                outcome.report(Err(format!("Could not open the data folder: {failure}")));
            }
        });
    };

    view! {
        <div class="field">
            <span>"Data folder"</span>
            <code class="readonly">{move || state.node().info.with(|info| info.data_dir.clone())}</code>
            {move || {
                free_in_use
                    .get()
                    .filter(|_| outcome.get().is_none())
                    .map(free_space_view)
            }}
            <div class="buttons">
                {move || (backend::can_write() && !declared.get()).then(|| view! {
                    <button
                        type="button"
                        disabled=move || busy.get().is_some() || !allowed()
                        on:click=change
                    >
                        "Change…"
                    </button>
                })}
                // The website cannot open a folder on the server's screen.
                {(!backend::is_web()).then(|| view! {
                    <button type="button" on:click=open>"Open"</button>
                })}
                {move || (backend::can_write() && !declared.get()).then(|| view! {
                    <span class="muted">
                        {move || {
                            if allowed() {
                                "A new folder starts empty: the chain synced so far stays in the old one."
                            } else {
                                "Stop the node to change it."
                            }
                        }}
                    </span>
                })}
            </div>
            <OutcomeNote outcome=outcome.signal() />
        </div>
    }
}

/// The free space at the folder in use: `212.4 GB free`, in the warning tone with an icon when
/// Mainnet would not fit, or `free space unknown`: the data folder row here and the add-node
/// dialog's.
pub(crate) fn free_space_view(free: Option<u64>) -> impl IntoView {
    let low = is_low_space(free);
    view! {
        <span class="data-dir-free" class:warn=low class:muted=!low>
            {low.then(warning_icon)}
            {free_space_text(free)}
            {low.then_some(" (Mainnet needs hundreds of GB; this drive may fill up)")}
        </span>
    }
}

/// What "Delete node data" says once the deletion freed `freed` bytes. The backend returns 0
/// when it did not measure the state, which is not shown as "0 bytes".
fn deleted_text(freed: u64) -> String {
    if freed > 0 {
        format!("Deleted the node data, freeing {}.", bytes(freed))
    } else {
        "Deleted the node data.".to_owned()
    }
}

/// "Delete chain data (keep the node)": deletes the chain state after the user types
/// [`DELETE_WORD`]. Only while the node is stopped or failed.
#[component]
pub(crate) fn DeleteNodeData(busy: RwSignal<Option<Mutation>>) -> impl IntoView {
    let state = AppState::get();
    let allowed = data_change_open(state);
    let confirming = RwSignal::new(false);
    let deleting = move || busy.get() == Some(Mutation::DeleteNodeData);
    let outcome = Transient::<Result<String, String>>::new();

    let state_folder = move || {
        state
            .chosen_data_dir(state.node())
            .map(|dir| state_dir(&dir))
            .unwrap_or_else(|| "the state folder in Zeal's data folder".into())
    };
    let delete = move || {
        if busy.get_untracked().is_some() {
            return;
        }
        busy.set(Some(Mutation::DeleteNodeData));
        outcome.clear();
        // The node the user asked about, whichever is shown once the deletion ends.
        let node = state.node_untracked();
        let id = node.id();
        spawn_local(async move {
            outcome.report(match api::delete_node_data(&id).await {
                Ok(freed) => {
                    node.forget_chain();
                    Ok(deleted_text(freed))
                }
                Err(error) => Err(format!("Could not delete the node data: {error}")),
            });
            busy.set(None);
            confirming.set(false);
        });
    };

    view! {
        <div class="delete-node-data">
            <div class="buttons">
                <button
                    type="button"
                    disabled=move || busy.get().is_some() || confirming.get() || !allowed()
                    on:click=move |_| {
                        outcome.clear();
                        confirming.set(true);
                    }
                >
                    "Delete chain data (keep the node)…"
                </button>
                <span class="muted">
                    {move || {
                        if allowed() {
                            "The next start syncs from scratch."
                        } else {
                            "Stop the node to delete its chain data."
                        }
                    }}
                </span>
            </div>
            <Show when=move || confirming.get()>
                <TypedConfirm
                    word=DELETE_WORD
                    action="Delete"
                    busy_label="Deleting…"
                    busy=Signal::derive(deleting)
                    // Nothing typed enables Delete while the node runs or another change is in
                    // flight.
                    blocked=Signal::derive(move || {
                        !allowed()
                            || busy
                                .get()
                                .is_some_and(|mutation| mutation != Mutation::DeleteNodeData)
                    })
                    on_confirm=Callback::new(move |()| delete())
                    on_cancel=Callback::new(move |()| confirming.set(false))
                    class="delete-confirm"
                >
                    <p>
                        "This deletes the chain state in " <code>{state_folder}</code>
                        " and the node's stored history: its config file, its settings, the logs and the RPC cookie stay. The next start syncs the chain from scratch, which takes a day or more on Mainnet."
                    </p>
                </TypedConfirm>
            </Show>
            <OutcomeNote outcome=outcome.signal() block=true />
        </div>
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_free_space_reading_returning_after_the_row_went_away_is_dropped() {
        let owner = Owner::new();
        let (dir_in_use, free_in_use) = owner.with(|| {
            (
                Memo::new(|_| Some("/data".to_owned())),
                RwSignal::new(None::<Option<u64>>),
            )
        });
        // A reading for a folder no longer in use is dropped; one for the folder is shown.
        take_free_space(dir_in_use, free_in_use, "/old", Some(1));
        assert_eq!(free_in_use.get_untracked(), None);
        take_free_space(dir_in_use, free_in_use, "/data", Some(1));
        assert_eq!(free_in_use.get_untracked(), Some(Some(1)));
        // A second node unmounts the row, whose Show disposes what it owns, while a read on
        // a slow volume is still out.
        owner.cleanup();
        take_free_space(dir_in_use, free_in_use, "/data", Some(2));
        assert!(free_in_use.is_disposed());
    }

    /// Sweep 2's T10: Settings stays mounted, so the data folder's free space was read once,
    /// while Zeal opened. Days of sync later, or after Delete node data, the row still showed
    /// that figure, with or without the low-space warning it had then.
    #[test]
    fn the_free_space_is_read_each_time_settings_comes_on_screen_and_after_a_deletion() {
        use crate::app::tests::{run_tasks, test_tasks};

        test_tasks();
        let owner = Owner::new();
        owner.with(|| {
            let dir = RwSignal::new(Some("/data".to_owned()));
            let dir_in_use = Memo::new(move |_| dir.get());
            let (on_screen, deleting) = (RwSignal::new(true), RwSignal::new(false));
            let free_in_use = RwSignal::new(None::<Option<u64>>);
            let reads = StoredValue::new(Vec::<String>::new());
            let read = move |dir| reads.update_value(|reads| reads.push(dir));
            read_free_space(
                dir_in_use,
                on_screen.into(),
                deleting.into(),
                free_in_use,
                read,
            );
            run_tasks();
            assert_eq!(reads.get_value(), ["/data"], "the page shows");
            free_in_use.set(Some(Some(400_000_000_000)));
            // The Dashboard, or the window hidden to the tray, then Settings again.
            on_screen.set(false);
            run_tasks();
            on_screen.set(true);
            run_tasks();
            assert_eq!(reads.get_value().len(), 2, "the page shows again");
            // The figure read before stays until the new one lands.
            assert_eq!(free_in_use.get_untracked(), Some(Some(400_000_000_000)));
            // Delete node data: read once it ends, not as it starts.
            deleting.set(true);
            run_tasks();
            assert_eq!(reads.get_value().len(), 2, "the deletion starts");
            deleting.set(false);
            run_tasks();
            assert_eq!(reads.get_value().len(), 3, "the deletion ends");
            // Hidden, the folder changes: its old figure goes at once, and it is read as the
            // page shows again.
            on_screen.set(false);
            dir.set(Some("/big".to_owned()));
            run_tasks();
            assert_eq!(reads.get_value().len(), 3, "a hidden page reads nothing");
            assert_eq!(free_in_use.get_untracked(), None);
            on_screen.set(true);
            run_tasks();
            assert_eq!(reads.get_value()[3..], ["/big"]);
        });
    }

    #[test]
    fn a_deletion_of_unknown_size_does_not_say_it_freed_0_bytes() {
        // The backend returns 0 for a state it did not measure, as for a node's.
        assert_eq!(deleted_text(0), "Deleted the node data.");
        assert_eq!(
            deleted_text(312_400_000_000),
            "Deleted the node data, freeing 312.4 GB."
        );
    }

    #[test]
    fn stop_grace_must_be_in_range() {
        assert_eq!(parse_stop_grace(" 60 "), Ok(60));
        assert!(parse_stop_grace("4").is_err());
        assert!(parse_stop_grace("3601").is_err());
        assert!(parse_stop_grace("1.5").is_err());
        assert!(parse_stop_grace("").is_err());
    }

    #[test]
    fn free_space_words() {
        assert_eq!(free_space_text(Some(212_400_000_000)), "212.4 GB free");
        assert_eq!(free_space_text(None), "free space unknown");
        assert_eq!(
            data_dir_saved_text(Some(400_000_000_000)),
            "Saved. 400.0 GB free there."
        );
        assert!(data_dir_saved_text(Some(1_000_000_000)).ends_with("this drive may fill up."));
        assert_eq!(
            data_dir_saved_text(None),
            "Saved. The free space there could not be read."
        );
    }
}

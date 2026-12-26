//! The zebrad configuration editor's model: one draft of `zebrad.toml`, shared by the three
//! parts of the config editor, the Advanced section of a node's Settings tab. [`ConfigEditor`] holds the draft and the form's typing state
//! and does the reads, saves and reloads; the form pane is `components::config_form_view`, and
//! `pages/configure.rs` lays out the panes, the file view and the action bar. What each part
//! shows follows the model: the page shows [`Load`] and [`Notice`] (the outcome of a read, a
//! save or a reload), the form pane the draft's parse and render errors, and each row its own
//! field's validation error.
//!
//! The draft text is what the file pane shows and what Save writes. The form's edits (`edits`)
//! hold every field's text as typed, where a text that is empty once normalised the way the
//! file is written (blank, or a list of blank lines) means "use the default"; [`normalised`]
//! strips those. Each form edit is rendered into the draft at once (`render_config`, so comments
//! and unknown keys stay), a field whose text is invalid keeping its last valid value in the
//! file; a text edit replaces the draft and the form reads its values from it again. Changes are
//! counted against the saved file, so an edit made as text counts too. The outcomes of a save
//! follow the backend's: a rollback or a conflict keeps the draft.
//!
//! The form's schema is zebrad's. A Zakura node's file is edited as plain text: the form's
//! fields neither check, count nor rewrite it, its changes are counted by its text, and the
//! backend checks it on save.

use std::collections::{BTreeMap, HashSet};

use launcher_types::{
    ApplyError, ApplyErrorKind, ApplyOutcome, ConfigDocument, NodeId, NodeKind, Phase,
};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::{AppState, Tab},
    backend,
    components::transient::Transient,
    config_form::{
        Control, FIELDS, Field, FieldId, FormState, ParsedConfig, field_named, normalize,
        parse_config, render_config, validate,
    },
    node_state::NodeState,
};

/// Whether the file was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Load {
    Loading,
    Ready,
    /// The file could not be read. An earlier read may still be shown.
    Failed(String),
}

/// The message after a save, or after the file changed under the draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Saved {
        restarted: bool,
    },
    /// The file was saved and zebrad restarted with it, but zebrad has not started: what
    /// happened, for [`not_started_message`].
    NotStarted(String),
    RolledBack(String),
    /// The file was re-read because it changed on disk; `kept` says whether the draft was kept
    /// as it was (it is edited as text, holds more than form values, or the fresh file is not
    /// TOML) or its field edits were put back on top of the fresh file.
    Conflict {
        kept: bool,
    },
    Failed(String),
}

/// What a reload does with the draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reload {
    /// The fresh file replaces the draft.
    Replace,
    /// The draft stays as it is; only the saved file (and its token) is refreshed: after a
    /// rollback, when the draft holds anything a field edit cannot put back (it is edited as
    /// text, or carries a comment, an unknown key or other text edit), or when the fresh file is
    /// not TOML ([`reload_on`]).
    KeepDraft,
    /// The changed fields are set again on top of the fresh file: after a conflict, or when the
    /// file is re-read while the draft is the saved file with the form's edits and nothing more.
    ReapplyPending,
}

impl Reload {
    /// The reload of an edited draft: kept as it is, or its field edits put back.
    fn of_edited(kept: bool) -> Self {
        if kept {
            Self::KeepDraft
        } else {
            Self::ReapplyPending
        }
    }
}

/// `edits` with every text [`normalize`]d as the file is written, and the texts that are then
/// empty unset. Such a text means "use the default" ([`validate`] accepts it, [`render_config`]
/// removes the key), so it must not count as a value: a space typed into an unset field, or a
/// blank line added to a list, is not a change and must not restart zebrad for an unchanged
/// file.
fn normalised<'a>(fields: impl Iterator<Item = &'a Field>, edits: &FormState) -> FormState {
    let mut values = FormState::default();
    for field in fields {
        if let Some(text) = edits
            .get(field.id())
            .map(|text| normalize(field.kind, text))
            .filter(|text| !text.is_empty())
        {
            values.set(field.id(), Some(text));
        }
    }
    values
}

/// The message of every user-editable field whose edited text [`validate`] rejects. Locked
/// fields are never written ([`render_config`] skips them and the backend rewrites the managed
/// keys), and their rows show no error, so a value of theirs the form cannot read must not
/// block Save.
fn validation_errors<'a>(
    fields: impl Iterator<Item = &'a Field>,
    edits: &FormState,
) -> BTreeMap<FieldId, String> {
    fields
        .filter(|field| field.control == Control::User)
        .filter_map(|field| {
            let text = edits.get(field.id())?;
            validate(field, text)
                .err()
                .map(|message| (field.id(), message))
        })
        .collect()
}

/// [`validation_errors`] of the schema's fields, where the form is offered (`form`). A file
/// edited as text only has none: zebrad's rules would refuse values Zakura takes and keep
/// Save off.
fn field_errors(form: bool, edits: &FormState) -> BTreeMap<FieldId, String> {
    if form {
        validation_errors(FIELDS.iter(), edits)
    } else {
        BTreeMap::new()
    }
}

/// [`user_diff`], where the form is offered (`form`). A file edited as text only has no changed
/// fields: zebrad's fields miss Zakura's own keys, so its changes are counted by its text.
fn field_changes(form: bool, current: &FormState, saved: &FormState) -> Vec<FieldId> {
    if form {
        user_diff(current, saved)
    } else {
        Vec::new()
    }
}

/// The user-editable fields whose value differs between two states. Locked fields are left
/// out: the draft never writes them, and the forbidden keys it drops are [`removed_on_save`].
fn user_diff(a: &FormState, b: &FormState) -> Vec<FieldId> {
    a.diff(b)
        .into_iter()
        .filter(|(section, key)| {
            field_named(section, key).is_some_and(|field| field.control == Control::User)
        })
        .collect()
}

/// The changed fields with their edited text (`None`: reset to the default), to set again on
/// fresh values.
fn pending_edits(changes: &[FieldId], edits: &FormState) -> Vec<(FieldId, Option<String>)> {
    changes
        .iter()
        .map(|id| (*id, edits.get(*id).map(str::to_owned)))
        .collect()
}

/// `fresh` with `pending` set on top.
fn reapply(mut fresh: FormState, pending: Vec<(FieldId, Option<String>)>) -> FormState {
    for (id, text) in pending {
        fresh.set(id, text);
    }
    fresh
}

/// The forbidden keys set in the file. [`render_config`] drops them, so a save removes them
/// whatever else is edited: that counts as a change and enables Save, but it is not an edit to
/// discard or to keep across a reload.
fn removed_on_save<'a>(
    fields: impl Iterator<Item = &'a Field>,
    loaded: &FormState,
) -> Vec<FieldId> {
    fields
        .filter(|field| matches!(field.control, Control::Forbidden { .. }))
        .map(Field::id)
        .filter(|id| loaded.get(*id).is_some())
        .collect()
}

/// The values to render into the draft: `values`, with every field whose text is invalid
/// holding the value the draft has (`current`) instead, so the file keeps the last valid one
/// while the user types.
fn render_values(
    values: &FormState,
    errors: &BTreeMap<FieldId, String>,
    current: &FormState,
) -> FormState {
    let mut values = values.clone();
    for id in errors.keys() {
        values.set(*id, current.get(*id).map(str::to_owned));
    }
    values
}

/// The list under the change count: the `section.key` paths of the edited fields, then the
/// keys a save removes.
pub fn changed_list(changes: &[FieldId], removals: &[FieldId]) -> String {
    changes
        .iter()
        .map(|(section, key)| format!("{section}.{key}"))
        .chain(
            removals
                .iter()
                .map(|(section, key)| format!("{section}.{key} (removed on save)")),
        )
        .collect::<Vec<_>>()
        .join(", ")
}

/// `No changes`, `1 change`, `3 changes`; `No setting changes` when only the text differs
/// from the saved file (a comment, or formatting). A file edited as text only (`form` false)
/// is counted by its text: `Unsaved changes` or `No changes`.
pub fn changes_text(count: usize, text_differs: bool, form: bool) -> String {
    if !form {
        let text = if text_differs {
            "Unsaved changes"
        } else {
            "No changes"
        };
        return text.to_owned();
    }
    match count {
        0 if text_differs => "No setting changes".to_owned(),
        0 => "No changes".to_owned(),
        1 => "1 change".to_owned(),
        count => format!("{count} changes"),
    }
}

/// The bar's count while a field's text is invalid, in place of [`changes_text`]: Save stays
/// off until it is fixed, so that is what the bar says.
pub fn fix_text(count: usize) -> String {
    if count == 1 {
        "1 setting to fix".to_owned()
    } else {
        format!("{count} settings to fix")
    }
}

/// The fields whose text the form rejects and the saved file does not hold: typed edits the
/// draft cannot take yet, which Discard clears. A value the form rejects in the file itself is
/// not one; Discard cannot change it.
pub fn invalid_edits(
    errors: &BTreeMap<FieldId, String>,
    values: &FormState,
    saved: &FormState,
) -> Vec<FieldId> {
    errors
        .keys()
        .filter(|id| values.get(**id) != saved.get(**id))
        .copied()
        .collect()
}

/// The note under the count when the text differs from the saved file without a setting
/// changing; none for a file edited as text only (`form` false), whose settings the form does
/// not know.
pub fn text_only_note(count: usize, text_differs: bool, form: bool) -> Option<&'static str> {
    (form && count == 0 && text_differs)
        .then_some("The text differs from the saved file: comments or formatting.")
}

/// True while saving restarts zebrad: it is starting, running, or about to be restarted after a
/// crash ([`Phase::is_active`]). Otherwise (stopped, failed) the backend only writes the file,
/// and it refuses a save while zebrad is stopping; this mirrors the `apply_config` command.
fn restarts_zebrad(phase: &Phase) -> bool {
    phase.is_active()
}

/// The Save button's label, for a node that runs `program`.
pub fn save_label(restarts: bool, program: &str) -> String {
    if restarts {
        format!("Save and restart {program}")
    } else {
        "Save".to_owned()
    }
}

pub fn saved_message(restarted: bool, program: &str) -> String {
    if restarted {
        format!("Saved. {program} restarted with the new configuration.")
    } else {
        "Saved.".to_owned()
    }
}

/// The message for [`Notice::NotStarted`].
pub fn not_started_message(error: &str, program: &str) -> String {
    format!("Saved, but {program} has not started with the new configuration: {error}.")
}

/// The values of a config text, [`normalised`]; empty when the text is not TOML.
fn values_of(text: &str) -> FormState {
    parse_config(text)
        .map(|parsed| normalised(FIELDS.iter(), &parsed.form))
        .unwrap_or_default()
}

/// The draft `reset_draft` makes of a saved text: the text with its forbidden keys dropped, or
/// the text itself when it is not TOML or cannot be rendered.
fn pristine_text(text: &str) -> String {
    render_config(text, &values_of(text)).unwrap_or_else(|_| text.to_owned())
}

/// True when `draft` is `saved` with `values` written in and nothing more (no comment, unknown
/// key or other text edit), so writing those values into a fresh file loses nothing.
fn draft_is_form_only(saved: &str, draft: &str, values: &FormState) -> bool {
    render_config(saved, values).is_ok_and(|rendered| rendered == draft)
}

/// The first forbidden key `current` (the draft's values) sets and `saved` (the file's) does
/// not: one typed as text, which the draft keeps and names rather than drops quietly.
fn typed_forbidden<'a>(
    fields: impl Iterator<Item = &'a Field>,
    saved: &FormState,
    current: &FormState,
) -> Option<FieldId> {
    removed_on_save(fields, current)
        .into_iter()
        .find(|id| saved.get(*id).is_none())
}

/// What a re-read does with the draft, and what it tells the user. A draft without edits is
/// replaced quietly. An edited one is kept as it is when a field edit cannot put it back
/// (`keeps_draft`, asked only then), else its field edits are set again on top of the fresh
/// file; both ways the user is told how it was treated, once the file is seen to differ.
fn reload_plan(edited: bool, keeps_draft: impl FnOnce() -> bool) -> (Reload, Option<Notice>) {
    if !edited {
        return (Reload::Replace, None);
    }
    let kept = keeps_draft();
    (Reload::of_edited(kept), Some(Notice::Conflict { kept }))
}

/// True when a re-read must keep the draft as it is rather than set its changed fields again
/// on the fresh file: it is edited as text, it is not TOML (`current` is `None`), or it is
/// more than the saved file with the form's values written in (a comment, an unknown key, a
/// forbidden key or another text edit). `values` and `errors` are the form's; a field whose
/// text is invalid holds the draft's value in the file, as `sync_draft` rendered it.
fn draft_must_be_kept(
    text_mode: bool,
    current: Option<&FormState>,
    saved: &str,
    draft: &str,
    values: &FormState,
    errors: &BTreeMap<FieldId, String>,
) -> bool {
    if text_mode {
        return true;
    }
    let Some(current) = current else {
        return true;
    };
    !draft_is_form_only(saved, draft, &render_values(values, errors, current))
}

/// The reload to do once the file is read, given the one asked for: a `Replace` would lose a
/// draft edited while the file was read, so it becomes the re-read `plan` for the edited draft
/// (asked only then); `KeepDraft` and `ReapplyPending` already keep the edit.
fn reload_override(
    requested: Reload,
    edited_meanwhile: bool,
    plan: impl FnOnce() -> Reload,
) -> Reload {
    if requested == Reload::Replace && edited_meanwhile {
        plan()
    } else {
        requested
    }
}

/// The reload `mode` asks for, done on a fresh file whose text is `fresh_text`. Field edits are
/// put back on the fresh file's values, so on a file that is not TOML (saved broken from another
/// editor) there is nothing to put them back on: the draft is kept as it is instead, and the
/// next save replaces that file.
fn reload_on(mode: Reload, fresh_text: &str) -> Reload {
    if mode == Reload::ReapplyPending && parse_config(fresh_text).is_err() {
        Reload::KeepDraft
    } else {
        mode
    }
}

/// The notice planned before the file was read, once the reload has been done (`done`, `None`
/// when the file was not read): a conflict whose draft was kept as it is says so.
fn notice_after(notice: Notice, done: Option<Reload>) -> Notice {
    match (notice, done) {
        (Notice::Conflict { .. }, Some(Reload::KeepDraft)) => Notice::Conflict { kept: true },
        (notice, _) => notice,
    }
}

/// What a save's outcome means for the draft and the user. Applied, or kept with a zebrad that
/// has not started with it: the fresh file replaces the draft. Rolled back: the draft stays,
/// against the restored file. Conflict: the file is re-read around the draft as an edited
/// draft's re-read is (`keeps_draft`, asked only then). Any other failure leaves the file (put
/// back, for a restart refused before zebrad ran) and the draft as they are.
fn after_apply(
    result: Result<ApplyOutcome, ApplyError>,
    keeps_draft: impl FnOnce() -> bool,
) -> (Option<Reload>, Notice) {
    match result {
        Ok(ApplyOutcome::Applied { restarted }) => {
            (Some(Reload::Replace), Notice::Saved { restarted })
        }
        Ok(ApplyOutcome::NotStarted { error }) => {
            (Some(Reload::Replace), Notice::NotStarted(error))
        }
        Ok(ApplyOutcome::RolledBack { error }) => {
            (Some(Reload::KeepDraft), Notice::RolledBack(error))
        }
        Err(error) if error.kind == ApplyErrorKind::Conflict => {
            let kept = keeps_draft();
            (Some(Reload::of_edited(kept)), Notice::Conflict { kept })
        }
        Err(error) => (None, Notice::Failed(error.message)),
    }
}

/// What a save's outcome does on the page, which stays mounted while the user picks another
/// node during the restart.
#[derive(Clone, Debug, PartialEq, Eq)]
enum OnPage {
    /// The page still shows the draft that was saved: [`after_apply`]'s reload and notice.
    Draft(Option<Reload>, Notice),
    /// The saved node is shown again, but its draft is its file as read when it was picked
    /// again during the save, which may be the file the save then replaced (a rollback puts the
    /// previous one back): the file is read again around that draft. The outcome is not this
    /// draft's, so it is not shown.
    Reread,
    /// Another node is shown: its draft is left alone.
    Elsewhere,
}

/// What a save's outcome does on the page, which now shows `now` (the selected node and its
/// id) while the save was for `saved`. `same_draft` is false once another node's file replaced
/// the draft ([`ShownFile::forget`]), even if the saved node is shown again. Only the
/// draft that was saved gets [`after_apply`]: no other draft was kept, rolled back or put back
/// on a fresh file. An outcome the page does not show is on the saved node's timeline
/// ([`failure_for_timeline`]).
fn outcome_on_page<N: PartialEq>(
    saved: &(N, NodeId),
    now: &(N, NodeId),
    same_draft: bool,
    result: Result<ApplyOutcome, ApplyError>,
    keeps_draft: impl FnOnce() -> bool,
) -> OnPage {
    match node_change(saved, now) {
        NodeChange::Same if same_draft => {
            let (reload, notice) = after_apply(result, keeps_draft);
            OnPage::Draft(reload, notice)
        }
        NodeChange::Same => OnPage::Reread,
        NodeChange::Renamed | NodeChange::Other => OnPage::Elsewhere,
    }
}

/// The failure a save's outcome leaves to the saved node's timeline: one the page did not show
/// (`shown`), since another draft was shown when it arrived. Some failures arrive only after
/// the stop and the start, by when the user may well have picked another node; nothing else
/// would tell them the save did not go through. A success or a rollback is always on the
/// timeline.
fn failure_for_timeline(
    result: &Result<ApplyOutcome, ApplyError>,
    shown: bool,
) -> Option<&ApplyError> {
    result.as_ref().err().filter(|_| !shown)
}

/// What a change of the selected node means for the editor's file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeChange {
    /// The same node, under the same id: its file is the one shown.
    Same,
    /// The same node under another id: the first node list hands the placeholder's state
    /// (`zebrad-mainnet`) to the first node whatever its id, and a network change renames a
    /// node. Its file is read again around a pending draft, as after a reset elsewhere (the
    /// placeholder's was never read: [`file_read`]).
    Renamed,
    /// Another node: its file replaces the draft.
    Other,
}

/// How the selected node changed from `before` to `now`, each its state and its id.
fn node_change<N: PartialEq>(before: &(N, NodeId), now: &(N, NodeId)) -> NodeChange {
    if before.0 != now.0 {
        NodeChange::Other
    } else if before.1 != now.1 {
        NodeChange::Renamed
    } else {
        NodeChange::Same
    }
}

/// How the editor reads the selected node's file after a change of the node, its id or whether
/// the node list holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileRead {
    /// The fresh file replaces the draft.
    Replace,
    /// The file is read around a pending draft ([`ConfigEditor::reload_pending`]).
    AroundDraft,
}

/// What a change of the selected node from `before` to `now`, each its state, its id and
/// whether the node list holds it, means for the editor, and the read it asks for. A node no
/// list holds (the placeholder before the first list, or after the website's last node went)
/// has no file the backend would read, so nothing is read until a list holds it; then its file
/// replaces the draft, which holds nothing of it.
fn file_read<N: PartialEq>(
    before: Option<&(N, NodeId, bool)>,
    now: &(N, NodeId, bool),
) -> (NodeChange, Option<FileRead>) {
    let change = before.map_or(NodeChange::Same, |before| {
        node_change(&(&before.0, before.1.clone()), &(&now.0, now.1.clone()))
    });
    let read = match (now.2, before) {
        (false, _) => None,
        (true, None | Some((_, _, false))) => Some(FileRead::Replace),
        (true, Some(_)) => match change {
            NodeChange::Same => None,
            NodeChange::Renamed => Some(FileRead::AroundDraft),
            NodeChange::Other => Some(FileRead::Replace),
        },
    };
    (change, read)
}

/// The editor's signals that hold the file the page shows and its draft, without the app's
/// state, so a native test can run what is done to them ([`ConfigEditor::shown_file`]).
#[derive(Clone, Copy)]
struct ShownFile {
    document: RwSignal<Option<ConfigDocument>>,
    load: RwSignal<Load>,
    draft: RwSignal<String>,
    edits: RwSignal<FormState>,
    render_error: RwSignal<Option<String>>,
    draft_epoch: StoredValue<u64>,
}

impl ShownFile {
    /// Follows a change of the selected node. The same node's file and draft are kept (under
    /// another id they are read again around a pending draft); another node's are dropped
    /// before its own file is read, so a failed read cannot leave them on its page, nor a Retry
    /// put the other node's draft on top of its file.
    fn follow(self, change: NodeChange) {
        if change == NodeChange::Other {
            self.forget();
        }
    }

    /// Drops the file and the draft, which were another node's, until the selected node's file
    /// is read: the page shows it loading, and a failed read leaves nothing of the other file.
    fn forget(self) {
        self.draft_epoch.update_value(|epoch| *epoch += 1);
        self.document.set(None);
        self.load.set(Load::Loading);
        self.edits.set(FormState::default());
        self.draft.set(String::new());
        self.render_error.set(None);
    }
}

/// The draft of `zebrad.toml` and everything that reads or writes it. Every field is a signal
/// or a memo, so the struct is `Copy` and is shared by the form pane, the file pane and the
/// action bar.
#[derive(Clone, Copy)]
pub struct ConfigEditor {
    state: AppState,
    /// The file as last read, `None` until the first read succeeds.
    pub document: RwSignal<Option<ConfigDocument>>,
    pub load: RwSignal<Load>,
    /// The draft: the saved text with the form's edits rendered in, or the text as typed.
    pub draft: RwSignal<String>,
    /// The form's texts as typed.
    pub edits: RwSignal<FormState>,
    /// The draft read as a config, `Err` while it is not TOML.
    pub parsed: Memo<Result<ParsedConfig, String>>,
    /// The values the draft sets, normalised; those of the saved file while the draft is not
    /// TOML, so nothing counts as changed then.
    pub current: Memo<FormState>,
    /// The values the saved file sets, normalised like `values`, so that padding in the file
    /// does not count as a change.
    pub saved: Memo<FormState>,
    /// `edits` [`normalised`]: what the rows compare and what is rendered into the draft.
    pub values: Memo<FormState>,
    /// The message of every field whose text [`validate`] rejects.
    pub errors: Memo<BTreeMap<FieldId, String>>,
    /// The user fields whose value in the draft differs from the saved file.
    pub changes: Memo<Vec<FieldId>>,
    /// The forbidden keys in the saved file, which the draft drops.
    pub removals: Memo<Vec<FieldId>>,
    /// The draft differs from the saved file as text (a comment edit counts): there is
    /// something to save.
    pub dirty: Memo<bool>,
    /// The draft holds something a reload or a reset would lose: it differs from what Discard
    /// gives. A forbidden key the draft drops is not an edit, so it does not count here.
    pub edited: Memo<bool>,
    /// The form is offered: the node runs zebrad, whose configuration the form's schema is.
    /// Otherwise (Zakura) the file is edited as plain text (see the module's docs).
    pub form: Memo<bool>,
    /// Why the last form edit could not be written into the draft, if it could not.
    pub render_error: RwSignal<Option<String>>,
    /// The nodes whose save is under way; read it for the selected node with [`Self::saving`].
    saving_nodes: RwSignal<HashSet<NodeId>>,
    /// How many times another node's file replaced the draft ([`ShownFile::forget`]): a save's
    /// outcome is treated only while the draft it saved is shown ([`Self::shows_draft`]).
    draft_epoch: StoredValue<u64>,
    /// The outcome of the last save or re-read: a "Saved" for a while, the rest until the next
    /// outcome or Discard.
    pub notice: Transient<Notice>,
    /// The file pane shows the draft as a text editor; the form follows the text.
    pub text_mode: RwSignal<bool>,
    /// The field last edited in the form, set on every edit, for the file pane to show its
    /// line.
    pub last_edited: RwSignal<Option<FieldId>>,
}

impl ConfigEditor {
    /// Creates the editor for the selected node's file, reads it once a node list holds the
    /// node ([`file_read`]), and keeps it re-read: when
    /// another node is picked (its file replaces the draft), when the selected node gets another
    /// id or the file is replaced elsewhere (a reset, which bumps `config_changed`), both around
    /// a pending draft, and when the node's Settings tab is opened without pending changes.
    pub fn new() -> Self {
        let state = AppState::get();
        let document = RwSignal::new(None::<ConfigDocument>);
        let draft = RwSignal::new(String::new());
        let edits = RwSignal::new(FormState::default());
        let form = Memo::new(move |_| state.node().info.with(|info| info.kind == NodeKind::Zebrad));
        let parsed = Memo::new(move |_| draft.with(|draft| parse_config(draft)));
        let saved = Memo::new(move |_| {
            document.with(|document| {
                document
                    .as_ref()
                    .map(|document| values_of(&document.text))
                    .unwrap_or_default()
            })
        });
        let current = Memo::new(move |_| {
            parsed.with(|parsed| match parsed {
                Ok(parsed) => normalised(FIELDS.iter(), &parsed.form),
                Err(_) => saved.get(),
            })
        });
        let values = Memo::new(move |_| edits.with(|edits| normalised(FIELDS.iter(), edits)));
        let errors = Memo::new(move |_| edits.with(|edits| field_errors(form.get(), edits)));
        let changes = Memo::new(move |_| {
            current.with(|current| saved.with(|saved| field_changes(form.get(), current, saved)))
        });
        let removals = Memo::new(move |_| {
            if form.get() {
                saved.with(|saved| removed_on_save(FIELDS.iter(), saved))
            } else {
                Vec::new()
            }
        });
        let dirty = Memo::new(move |_| {
            document.with(|document| {
                document
                    .as_ref()
                    .is_some_and(|document| draft.with(|draft| *draft != document.text))
            })
        });
        let pristine = Memo::new(move |_| {
            let form = form.get();
            document.with(|document| match document {
                Some(document) if form => pristine_text(&document.text),
                Some(document) => document.text.clone(),
                None => String::new(),
            })
        });
        let edited = Memo::new(move |_| {
            document.with(Option::is_some)
                && draft.with(|draft| pristine.with(|pristine| *draft != *pristine))
        });
        let editor = Self {
            state,
            document,
            load: RwSignal::new(Load::Loading),
            draft,
            edits,
            parsed,
            current,
            saved,
            values,
            errors,
            changes,
            removals,
            dirty,
            edited,
            form,
            render_error: RwSignal::new(None),
            saving_nodes: RwSignal::new(HashSet::new()),
            draft_epoch: StoredValue::new(0),
            notice: Transient::new(),
            text_mode: RwSignal::new(false),
            last_edited: RwSignal::new(None),
        };

        // The selected node's file, once a node list holds the node ([`file_read`]): another
        // node's replaces the draft, which was the other file's, and the same node's under
        // another id ([`NodeChange::Renamed`]) is read around a pending draft.
        Effect::new(move |previous: Option<(NodeState, NodeId, bool)>| {
            let node = state.node();
            let listed =
                state.nodes_loaded.get() && state.nodes.with(|nodes| nodes.contains(&node));
            let shown = (node, node.info.with(|info| info.id.clone()), listed);
            let (change, read) = file_read(previous.as_ref(), &shown);
            editor.shown_file().follow(change);
            if change == NodeChange::Other {
                // The last outcome was the other node's.
                editor.notice.clear();
            }
            match read {
                None => {}
                Some(FileRead::AroundDraft) => spawn_local(editor.reload_pending()),
                Some(FileRead::Replace) => spawn_local(async move {
                    editor.reload(Reload::Replace).await;
                }),
            }
            shown
        });
        // The file was replaced elsewhere (a reset from the update recovery panel, or the one
        // below the panes): re-read it, keeping a pending draft.
        Effect::new(move |previous: Option<(NodeState, u64)>| {
            let node = state.node();
            let changed = node.config_changed.get();
            if previous.is_some_and(|(before, count)| before == node && count != changed) {
                spawn_local(editor.reload_pending());
            }
            (node, changed)
        });
        // Opening the page re-reads the file while there is nothing to lose: no draft edit, and
        // no rejected text typed into a field, which the draft does not hold.
        Effect::new(move |previous: Option<Tab>| {
            let tab = state.tab.get();
            if tab == Tab::NodeSettings
                && previous.is_some_and(|previous| previous != tab)
                && !untrack(|| editor.saving())
                && !editor.edited.get_untracked()
                && !untrack(|| editor.has_invalid_edit())
                && editor.load.with_untracked(|load| *load == Load::Ready)
            {
                spawn_local(async move {
                    editor.reload(Reload::Replace).await;
                });
            }
            tab
        });
        editor
    }

    /// The signals that hold the file the page shows and its draft.
    fn shown_file(self) -> ShownFile {
        ShownFile {
            document: self.document,
            load: self.load,
            draft: self.draft,
            edits: self.edits,
            render_error: self.render_error,
            draft_epoch: self.draft_epoch,
        }
    }

    /// The selected node and its id, untracked: whose file the editor shows.
    fn shown_untracked(self) -> (NodeState, NodeId) {
        let node = self.state.node_untracked();
        (node, node.id())
    }

    /// The page still shows the draft saved as `saved` (the node and its id) when the draft
    /// epoch was `epoch`: the same node under the same id, and no other node's file replaced the
    /// draft since, so picking another node and then this one again does not count.
    fn shows_draft(self, saved: &(NodeState, NodeId), epoch: u64) -> bool {
        node_change(saved, &self.shown_untracked()) == NodeChange::Same
            && self.draft_epoch.get_value() == epoch
    }

    /// Whether the selected node's save is under way, tracked.
    pub fn saving(self) -> bool {
        let id = self.state.node().info.with(|info| info.id.clone());
        self.saving_nodes.with(|saving| saving.contains(&id))
    }

    /// The saved file's text, tracked; empty until the first read.
    pub fn saved_text(self) -> String {
        self.document
            .with(|document| document.as_ref().map(|document| document.text.clone()))
            .unwrap_or_default()
    }

    /// [`Self::saved_text`] without tracking, for the editor's own steps.
    fn saved_text_untracked(self) -> String {
        self.document
            .with_untracked(|document| document.as_ref().map(|document| document.text.clone()))
            .unwrap_or_default()
    }

    /// The saved file's compare-and-swap token, untracked; `None` until the first read.
    fn saved_token(self) -> Option<String> {
        self.document
            .with_untracked(|document| document.as_ref().map(|document| document.token.clone()))
    }

    /// The saved file's path, tracked, for display; `None` until the first read.
    pub fn path(self) -> Option<String> {
        self.document
            .with(|document| document.as_ref().map(|document| document.path.clone()))
    }

    /// How to re-read the file around the current draft, and what to tell the user:
    /// [`reload_plan`] over the draft's state.
    fn pending_reload(self) -> (Reload, Option<Notice>) {
        reload_plan(self.edited.get_untracked(), || self.keeps_draft())
    }

    /// True when a re-read must keep the draft as it is: [`draft_must_be_kept`] over the
    /// draft's state.
    fn keeps_draft(self) -> bool {
        let current = self.parsed.with_untracked(|parsed| {
            parsed
                .as_ref()
                .ok()
                .map(|parsed| normalised(FIELDS.iter(), &parsed.form))
        });
        let saved = self.saved_text_untracked();
        let draft = self.draft.get_untracked();
        self.values.with_untracked(|values| {
            self.errors.with_untracked(|errors| {
                draft_must_be_kept(
                    self.shows_text_untracked(),
                    current.as_ref(),
                    &saved,
                    &draft,
                    values,
                    errors,
                )
            })
        })
    }

    /// Re-reads the file around the draft as [`Self::pending_reload`] says and, when the file
    /// differs from the one the draft was edited against, says how the draft was treated. A
    /// failed read leaves the draft and shows the error instead.
    async fn reload_pending(self) {
        let (mode, notice) = self.pending_reload();
        let before = self.saved_text_untracked();
        let done = self.reload(mode).await;
        if let Some(notice) = notice
            && self.saved_text_untracked() != before
            && self.load.with_untracked(|load| *load == Load::Ready)
        {
            self.show_notice(notice_after(notice, done));
        }
    }

    /// Reads the file again and updates the draft as `mode` says ([`reload_on`] the fresh file),
    /// and returns the reload done. A failure leaves the draft as it is, shows the error and
    /// returns `None`.
    async fn reload(self, mode: Reload) -> Option<Reload> {
        // The panes stay enabled while the file is read (a reload is not a save), so an edit
        // made meanwhile must not be replaced by the fresh file.
        let draft_before = self.draft.get_untracked();
        let asked = self.shown_untracked();
        let result = api::read_config(&asked.1).await;
        // Another node was picked meanwhile, or this one got another id: its own read follows.
        if node_change(&asked, &self.shown_untracked()) != NodeChange::Same {
            return None;
        }
        let fresh = match result {
            Ok(fresh) => fresh,
            Err(error) => {
                self.load.set(Load::Failed(format!(
                    "Could not read the configuration file: {error}"
                )));
                return None;
            }
        };
        let edited_meanwhile = self.draft.with_untracked(|draft| *draft != draft_before);
        let mode = reload_override(mode, edited_meanwhile, || self.pending_reload().0);
        let mode = reload_on(mode, &fresh.text);
        match mode {
            Reload::Replace => {
                self.document.set(Some(fresh));
                self.reset_draft();
            }
            Reload::KeepDraft => self.document.set(Some(fresh)),
            Reload::ReapplyPending => {
                let pending = self.values.with_untracked(|values| {
                    self.saved.with_untracked(|saved| {
                        self.edits
                            .with_untracked(|edits| pending_edits(&user_diff(values, saved), edits))
                    })
                });
                self.document.set(Some(fresh));
                self.reset_draft();
                self.edits
                    .update(|edits| *edits = reapply(edits.clone(), pending));
                self.sync_draft();
            }
        }
        self.load.set(Load::Ready);
        Some(mode)
    }

    /// Makes the draft the saved file again, the form reading its values from it.
    fn reset_draft(self) {
        let text = self.saved_text_untracked();
        self.edits.set(values_of(&text));
        self.draft.set(text);
        self.render_error.set(None);
        // A forbidden key in the file is dropped at once, so the draft shows (and a save makes)
        // the file the launcher accepts.
        self.sync_draft();
    }

    /// Writes the form's values into the draft. Nothing happens while the draft is not TOML (the
    /// text is then authoritative); a field whose text is invalid keeps the draft's value. A
    /// forbidden key typed as text is kept and named, not dropped quietly: only the saved file's
    /// forbidden keys are removed on save (`removals`), and Save is refused until it is removed.
    /// A file edited as text only is left as typed.
    fn sync_draft(self) {
        if !self.form.get_untracked() {
            return;
        }
        let current = match self.parsed.get_untracked() {
            Ok(parsed) => normalised(FIELDS.iter(), &parsed.form),
            Err(_) => return,
        };
        let typed = self
            .saved
            .with_untracked(|saved| typed_forbidden(FIELDS.iter(), saved, &current));
        if let Some((section, key)) = typed {
            self.render_error.set(Some(format!(
                "`{section}.{key}` is not allowed by the launcher; remove it from the file."
            )));
            return;
        }
        let values = self.values.with_untracked(|values| {
            self.errors
                .with_untracked(|errors| render_values(values, errors, &current))
        });
        match self
            .draft
            .with_untracked(|draft| render_config(draft, &values))
        {
            Ok(text) => {
                if self.draft.with_untracked(|draft| *draft != text) {
                    self.draft.set(text);
                }
                self.render_error.set(None);
            }
            Err(error) => self.render_error.set(Some(error)),
        }
    }

    /// A form edit: `None` resets the field to its default.
    pub fn set_field(self, id: FieldId, text: Option<String>) {
        self.edits.update(|edits| edits.set(id, text));
        self.sync_draft();
        self.last_edited.set(Some(id));
    }

    /// A text edit: the text replaces the draft and the form follows it, where it is TOML.
    pub fn set_text(self, text: String) {
        self.draft.set(text);
        if let Ok(parsed) = self.parsed.get_untracked() {
            self.edits.set(normalised(FIELDS.iter(), &parsed.form));
            self.render_error.set(None);
        }
    }

    /// Shows the draft as text, or as marked lines again. Both ways the form's values are
    /// written in first; a forbidden key typed as text stays in the draft and is named in the
    /// form pane until it is removed.
    pub fn set_text_mode(self, on: bool) {
        self.sync_draft();
        self.text_mode.set(on);
    }

    /// Whether the draft shows as text, tracked: the user asked for it, or the node's file has
    /// no form (a Zakura node's). Derived, so a node without a form leaves the user's choice
    /// for the next one that has one.
    pub fn shows_text(self) -> bool {
        self.text_mode.get() || !self.form.get()
    }

    /// [`Self::shows_text`], untracked.
    pub fn shows_text_untracked(self) -> bool {
        self.text_mode.get_untracked() || !self.form.get_untracked()
    }

    /// The node's program, tracked: `zebrad` or `zakurad`, as the page names it.
    pub fn program(self) -> &'static str {
        self.state.node().info.with(|info| info.kind.program())
    }

    /// True while saving restarts the node's zebrad.
    pub fn restarts(self) -> bool {
        self.state
            .node()
            .status
            .with(|status| restarts_zebrad(&status.phase))
    }

    /// True while a field holds invalid text the user typed ([`invalid_edits`]): Discard has
    /// something to clear although the draft is unchanged.
    pub fn has_invalid_edit(self) -> bool {
        self.errors.with(|errors| {
            self.values.with(|values| {
                self.saved
                    .with(|saved| !invalid_edits(errors, values, saved).is_empty())
            })
        })
    }

    /// Whether Save (and Ctrl+S) applies the draft: never in a website viewer's session.
    pub fn can_save(self) -> bool {
        backend::can_write()
            && self.load.with(|load| *load == Load::Ready)
            && !self.saving()
            && self.dirty.get()
            && self.parsed.with(Result::is_ok)
            && self.errors.with(BTreeMap::is_empty)
            && self.render_error.with(Option::is_none)
    }

    /// Applies the draft and treats the outcome as [`outcome_on_page`] says; a failure the page
    /// does not show goes to the saved node's timeline ([`failure_for_timeline`]).
    pub fn save(self) {
        if !untrack(|| self.can_save()) {
            return;
        }
        self.sync_draft();
        let Some(token) = self.saved_token() else {
            return;
        };
        let text = self.draft.get_untracked();
        let saved = self.shown_untracked();
        let epoch = self.draft_epoch.get_value();
        self.saving_nodes.update(|saving| {
            saving.insert(saved.1.clone());
        });
        self.notice.clear();
        spawn_local(async move {
            let result = api::apply_config(&saved.1, text, token).await;
            if let Ok(outcome) = &result {
                self.state.record_config_outcome(saved.0, outcome);
            }
            let same_draft = self.draft_epoch.get_value() == epoch;
            let page = outcome_on_page(
                &saved,
                &self.shown_untracked(),
                same_draft,
                result.clone(),
                || self.keeps_draft(),
            );
            let shown = match page {
                OnPage::Draft(reload, notice) => {
                    let notice = match reload {
                        Some(reload) => notice_after(notice, self.reload(reload).await),
                        None => notice,
                    };
                    // Another node may have been picked during the re-read.
                    let shown = self.shows_draft(&saved, epoch);
                    if shown {
                        self.show_notice(notice);
                    }
                    shown
                }
                OnPage::Reread => {
                    self.reload_pending().await;
                    false
                }
                OnPage::Elsewhere => false,
            };
            if let Some(error) = failure_for_timeline(&result, shown) {
                self.state.record_config_failure(saved.0, error);
            }
            self.saving_nodes.update(|saving| {
                saving.remove(&saved.1);
            });
        });
    }

    /// Drops the draft for the saved file.
    pub fn discard(self) {
        self.reset_draft();
        self.notice.clear();
    }

    /// Reads the file again after a failed read. The draft is kept across the failure (after a
    /// rollback or a conflict it was to be kept), so it is kept or put back on top of the fresh
    /// file as a re-read does, and the user is told when that file differs.
    pub fn retry(self) {
        if self.document.with_untracked(Option::is_none) {
            self.load.set(Load::Loading);
        }
        spawn_local(self.reload_pending());
    }

    /// A "Saved" stays for a while; a rollback, a conflict or a failure must be read, so it
    /// stays until the next outcome or Discard.
    fn show_notice(self, next: Notice) {
        if matches!(next, Notice::Saved { .. }) {
            self.notice.show(next);
        } else {
            self.notice.hold(next);
        }
    }
}

/// The schema fields the editor's and the form's tests share.
#[cfg(test)]
pub(crate) mod fixtures {
    use crate::config_form::{Control, Field, FieldId, FormState, Kind};

    pub(crate) const PORT: Field = Field {
        section: "rpc",
        key: "parallel_cpu_threads",
        label: "Parallel CPU threads",
        kind: Kind::Integer {
            min: Some(0),
            max: None,
        },
        default: Some("0"),
        doc: "How many threads answer RPC requests.",
        control: Control::User,
    };
    pub(crate) const ADDR: Field = Field {
        section: "rpc",
        key: "listen_addr",
        label: "Listen address",
        kind: Kind::SocketAddr {
            loopback_only: true,
        },
        default: None,
        doc: "Where the RPC server listens.",
        control: Control::Managed { note: "" },
    };
    pub(crate) const PEERS: Field = Field {
        section: "network",
        key: "initial_mainnet_peers",
        label: "Initial Mainnet peers",
        kind: Kind::StringList,
        default: Some("dnsseed.z.cash:8233"),
        doc: "The seeders the node contacts first.",
        control: Control::User,
    };
    pub(crate) const BARS: Field = Field {
        section: "tracing",
        key: "progress_bar",
        label: "Progress bars",
        kind: Kind::Choice(&["summary", "detailed"]),
        default: None,
        doc: "Shows progress bars in the terminal.",
        control: Control::Forbidden { note: "" },
    };

    pub(crate) fn with(values: &[(FieldId, &str)]) -> FormState {
        let mut form = FormState::default();
        for (id, text) in values {
            form.set(*id, Some((*text).to_owned()));
        }
        form
    }
}

#[cfg(test)]
mod tests {
    use super::{fixtures::*, *};

    /// The config editor reads no file for the placeholder node (`zebrad-mainnet`), which no
    /// list holds and the backend refuses; the first node list then hands that state to a first
    /// node, under its id or another one, whose file is read then, once.
    #[test]
    fn only_a_listed_nodes_file_is_read() {
        let mainnet = NodeId::new("zebrad-mainnet").unwrap();
        let testnet = NodeId::new("zebrad-testnet").unwrap();
        let placeholder = (0, mainnet.clone(), false);
        // The page opens before the list: nothing is read.
        assert_eq!(file_read(None, &placeholder), (NodeChange::Same, None));
        // The page opens after it: the file is read.
        let listed = (0, mainnet.clone(), true);
        assert_eq!(
            file_read(None, &listed),
            (NodeChange::Same, Some(FileRead::Replace))
        );
        // The first list holds the placeholder's id, or another one: one read either way.
        assert_eq!(
            file_read(Some(&placeholder), &listed),
            (NodeChange::Same, Some(FileRead::Replace))
        );
        assert_eq!(
            file_read(Some(&placeholder), &(0, testnet.clone(), true)),
            (NodeChange::Renamed, Some(FileRead::Replace))
        );
        // A listed node: as before, nothing for the same one, its draft kept under another
        // id, and another node's file in place of the draft.
        assert_eq!(file_read(Some(&listed), &listed), (NodeChange::Same, None));
        assert_eq!(
            file_read(Some(&listed), &(0, testnet.clone(), true)),
            (NodeChange::Renamed, Some(FileRead::AroundDraft))
        );
        assert_eq!(
            file_read(Some(&listed), &(1, testnet, true)),
            (NodeChange::Other, Some(FileRead::Replace))
        );
        // The website's last node goes: the fresh placeholder is not read.
        assert_eq!(
            file_read(Some(&listed), &(2, mainnet, false)),
            (NodeChange::Other, None)
        );
    }

    /// The first node list hands the placeholder's state to a first node whose id may be
    /// another one.
    #[test]
    fn a_node_that_gets_another_id_has_its_file_read_again() {
        let mainnet = NodeId::new("zebrad-mainnet").unwrap();
        let testnet = NodeId::new("zebrad-testnet").unwrap();
        assert_eq!(
            node_change(&(0, mainnet.clone()), &(0, testnet.clone())),
            NodeChange::Renamed
        );
        assert_eq!(
            node_change(&(0, mainnet.clone()), &(0, mainnet.clone())),
            NodeChange::Same
        );
        assert_eq!(
            node_change(&(0, mainnet.clone()), &(1, testnet)),
            NodeChange::Other
        );
        assert_eq!(
            node_change(&(0, mainnet.clone()), &(1, mainnet)),
            NodeChange::Other
        );
    }

    /// Picking a node whose file cannot be read must not leave the previous node's file, path
    /// and draft on its page, nor let a Retry put that draft on top of its file.
    #[test]
    fn another_nodes_file_is_dropped_before_the_new_one_is_read() {
        let owner = Owner::new();
        owner.with(|| {
            // Node A's file on the page, with an unsaved edit the draft could not take.
            let on_a = || ShownFile {
                document: RwSignal::new(Some(ConfigDocument {
                    text: "[rpc]\nparallel_cpu_threads = 1\n".to_owned(),
                    token: "a".to_owned(),
                    path: "/a/zebrad.toml".to_owned(),
                })),
                load: RwSignal::new(Load::Ready),
                draft: RwSignal::new("[rpc]\nparallel_cpu_threads = 2\n".to_owned()),
                edits: RwSignal::new(with(&[(PORT.id(), "2")])),
                render_error: RwSignal::new(Some("not written".to_owned())),
                draft_epoch: StoredValue::new(3),
            };
            let shown = |file: ShownFile| {
                (
                    file.document.get_untracked(),
                    file.load.get_untracked(),
                    file.draft.get_untracked(),
                    file.edits.get_untracked(),
                    file.render_error.get_untracked(),
                    file.draft_epoch.get_value(),
                )
            };
            // The same node, under its id or another one: its file and draft stay.
            for change in [NodeChange::Same, NodeChange::Renamed] {
                let file = on_a();
                let before = shown(file);
                file.follow(change);
                assert_eq!(shown(file), before, "{change:?}");
            }
            // Node B: nothing of A's file is left, B's is loading, and a save of A's draft
            // under way no longer counts as the page's.
            let file = on_a();
            file.follow(NodeChange::Other);
            assert_eq!(
                shown(file),
                (
                    None,
                    Load::Loading,
                    String::new(),
                    FormState::default(),
                    None,
                    4
                )
            );
        });
    }

    #[test]
    fn normalising_unsets_empty_texts() {
        let edits = with(&[(PORT.id(), ""), (ADDR.id(), "127.0.0.1:8232")]);
        let values = normalised([PORT, ADDR, PEERS].iter(), &edits);
        assert_eq!(values.get(PORT.id()), None);
        assert_eq!(values.get(ADDR.id()), Some("127.0.0.1:8232"));
        assert_eq!(values.get(PEERS.id()), None);
    }

    #[test]
    fn normalising_treats_blank_texts_as_unset_and_trims_the_rest() {
        // A space typed into an unset field, or a list of blank lines, is not a value: the
        // writer drops it too, so counting it as a change would restart zebrad for nothing.
        let edits = with(&[
            (PORT.id(), " "),
            (ADDR.id(), " 127.0.0.1:8232 "),
            (PEERS.id(), "a\n\n b \n"),
        ]);
        let values = normalised([PORT, ADDR, PEERS].iter(), &edits);
        assert_eq!(values.get(PORT.id()), None);
        assert_eq!(values.get(ADDR.id()), Some("127.0.0.1:8232"));
        assert_eq!(values.get(PEERS.id()), Some("a\nb"));
        let blank_list = with(&[(PEERS.id(), "\n  \n")]);
        assert_eq!(
            normalised([PEERS].iter(), &blank_list).get(PEERS.id()),
            None
        );
        // A padded value in the file is the same value, so the loaded state is normalised too
        // and a set list with a trailing blank line added is not a change.
        let loaded = normalised([PEERS].iter(), &with(&[(PEERS.id(), " a\nb ")]));
        let edited = normalised([PEERS].iter(), &with(&[(PEERS.id(), "a\nb\n")]));
        assert!(edited.diff(&loaded).is_empty());
    }

    #[test]
    fn validation_errors_cover_set_user_fields_only() {
        let edits = with(&[(PORT.id(), "abc")]);
        let errors = validation_errors([PORT, ADDR, PEERS].iter(), &edits);
        assert_eq!(errors.keys().collect::<Vec<_>>(), vec![&PORT.id()]);
        // A locked field's value from the file (here a non-loopback address in a managed key,
        // as a hand edit can leave it) is not written, so it does not block Save.
        let edits = with(&[(PORT.id(), "abc"), (ADDR.id(), "0.0.0.0:8232")]);
        let errors = validation_errors([PORT, ADDR].iter(), &edits);
        assert!(errors.contains_key(&PORT.id()));
        assert!(!errors.contains_key(&ADDR.id()));
        assert!(
            validate(&ADDR, "0.0.0.0:8232").is_err(),
            "the test needs a rejected value"
        );
    }

    #[test]
    fn pending_edits_survive_a_fresh_file() {
        let edits = with(&[(PORT.id(), "4")]);
        let pending = pending_edits(&[PORT.id(), PEERS.id()], &edits);
        assert_eq!(
            pending,
            vec![(PORT.id(), Some("4".to_owned())), (PEERS.id(), None)]
        );
        let fresh = with(&[(PEERS.id(), "a\nb"), (ADDR.id(), "127.0.0.1:1")]);
        let merged = reapply(fresh, pending);
        assert_eq!(merged.get(PORT.id()), Some("4"));
        assert_eq!(merged.get(PEERS.id()), None);
        assert_eq!(merged.get(ADDR.id()), Some("127.0.0.1:1"));
    }

    #[test]
    fn forbidden_keys_in_the_file_are_removed_on_save() {
        // The file sets a forbidden key: the save drops it, which is listed as a change even
        // though the edits equal the file, and enables Save.
        let loaded = with(&[(BARS.id(), "summary"), (PORT.id(), "4")]);
        let fields = [PORT, ADDR, PEERS, BARS];
        assert_eq!(removed_on_save(fields.iter(), &loaded), vec![BARS.id()]);
        assert!(normalised(fields.iter(), &loaded).diff(&loaded).is_empty());
        assert_eq!(
            changed_list(&[], &[BARS.id()]),
            "tracing.progress_bar (removed on save)"
        );
        assert_eq!(
            changed_list(&[PORT.id()], &[BARS.id()]),
            "rpc.parallel_cpu_threads, tracing.progress_bar (removed on save)"
        );
        assert_eq!(changed_list(&[PORT.id()], &[]), "rpc.parallel_cpu_threads");
        // A file without the key, or a user field, has nothing to remove.
        let clean = with(&[(PORT.id(), "4")]);
        assert!(removed_on_save(fields.iter(), &clean).is_empty());
        assert_eq!(changed_list(&[], &[]), "");
    }

    #[test]
    fn user_diff_leaves_locked_fields_out() {
        let saved = with(&[
            (ADDR.id(), "127.0.0.1:8232"),
            (BARS.id(), "summary"),
            (PORT.id(), "4"),
        ]);
        // The draft drops the forbidden key, and a managed address differs: neither is the
        // user's change.
        let current = with(&[
            (ADDR.id(), "127.0.0.1:1"),
            (PORT.id(), "8"),
            (PEERS.id(), "a:1"),
        ]);
        assert_eq!(user_diff(&current, &saved), vec![PEERS.id(), PORT.id()]);
        assert!(user_diff(&saved, &saved).is_empty());
    }

    #[test]
    fn invalid_texts_keep_the_drafts_value() {
        let values = with(&[(PORT.id(), "abc"), (PEERS.id(), "a:1")]);
        let errors = validation_errors([PORT, PEERS].iter(), &values);
        assert_eq!(errors.keys().collect::<Vec<_>>(), vec![&PORT.id()]);
        let current = with(&[(PORT.id(), "4")]);
        let rendered = render_values(&values, &errors, &current);
        assert_eq!(rendered.get(PORT.id()), Some("4"));
        assert_eq!(rendered.get(PEERS.id()), Some("a:1"));
        // A field the draft does not set stays unset while its text is invalid.
        let rendered = render_values(&values, &errors, &FormState::default());
        assert_eq!(rendered.get(PORT.id()), None);
        assert_eq!(rendered.get(PEERS.id()), Some("a:1"));
    }

    #[test]
    fn values_of_a_text_are_normalised_or_empty() {
        let values = values_of("[rpc]\nparallel_cpu_threads = 4\n[network]\n");
        assert_eq!(values.get(PORT.id()), Some("4"));
        assert_eq!(values.get(PEERS.id()), None);
        assert_eq!(values_of("not = [toml"), FormState::default());
    }

    #[test]
    fn the_pristine_text_drops_the_files_forbidden_keys_only() {
        // The real schema: `rpc.parallel_cpu_threads` is a user field, `tracing.progress_bar`
        // a forbidden one.
        let plain = "# mine\n\n[rpc]\nparallel_cpu_threads = 4\n";
        assert_eq!(pristine_text(plain), plain);
        let with_forbidden = format!("{plain}\n[tracing]\nprogress_bar = \"summary\"\n");
        assert_eq!(pristine_text(&with_forbidden), plain);
        // Not TOML: the text itself, so a broken file does not count as edited.
        assert_eq!(pristine_text("not = [toml"), "not = [toml");
        // A byte order mark some Windows editors write: kept, so the file is not unsaved.
        let bom = format!("\u{feff}{plain}");
        assert_eq!(pristine_text(&bom), bom);
    }

    #[test]
    fn a_draft_is_form_only_when_it_is_the_file_with_the_values_written_in() {
        let saved = "# Managed\n\n[rpc]\nparallel_cpu_threads = 4\n";
        let mut values = values_of(saved);
        assert!(draft_is_form_only(saved, saved, &values));
        values.set(PORT.id(), Some("8".to_owned()));
        let draft = render_config(saved, &values).expect("renders");
        assert!(draft.contains("parallel_cpu_threads = 8"), "{draft}");
        assert!(draft_is_form_only(saved, &draft, &values));
        // A comment, an unknown key or a forbidden key typed as text is more than the form's
        // values, which setting the changed fields again cannot put back.
        assert!(!draft_is_form_only(
            saved,
            &format!("# tuned for my box\n{draft}"),
            &values
        ));
        assert!(!draft_is_form_only(
            saved,
            &format!("{draft}\n[mining]\nminer_address = \"t1\"\n"),
            &values
        ));
        assert!(!draft_is_form_only(
            saved,
            &format!("{draft}\n[tracing]\nprogress_bar = \"summary\"\n"),
            &values
        ));
        // A forbidden key in the saved file is dropped by the draft and the rendering alike.
        let with_forbidden = format!("{saved}\n[tracing]\nprogress_bar = \"summary\"\n");
        assert!(draft_is_form_only(
            &with_forbidden,
            &pristine_text(&with_forbidden),
            &values_of(&with_forbidden)
        ));
        // A draft that is not TOML is never form-only.
        assert!(!draft_is_form_only(
            "not = [toml",
            "not = [toml",
            &FormState::default()
        ));
    }

    #[test]
    fn a_forbidden_key_typed_as_text_is_found() {
        let fields = [PORT, ADDR, PEERS, BARS];
        let saved = with(&[(PORT.id(), "4")]);
        let typed = with(&[(PORT.id(), "4"), (BARS.id(), "summary")]);
        assert_eq!(
            typed_forbidden(fields.iter(), &saved, &typed),
            Some(BARS.id())
        );
        // One the file already holds is removed on save, not typed.
        assert_eq!(typed_forbidden(fields.iter(), &typed, &typed), None);
        assert_eq!(typed_forbidden(fields.iter(), &saved, &saved), None);
    }

    #[test]
    fn an_invalid_edit_is_rejected_text_the_file_does_not_hold() {
        let saved = with(&[(PORT.id(), "8233")]);
        let typed = with(&[(PORT.id(), "82x")]);
        let errors = BTreeMap::from([(PORT.id(), "Enter a whole number".to_owned())]);
        assert_eq!(invalid_edits(&errors, &typed, &saved), vec![PORT.id()]);
        // The file's own value, untouched: Discard would not change it.
        assert!(invalid_edits(&errors, &saved, &saved).is_empty());
        assert!(invalid_edits(&BTreeMap::new(), &typed, &saved).is_empty());
    }

    #[test]
    fn texts() {
        assert_eq!(changes_text(0, false, true), "No changes");
        assert_eq!(changes_text(0, true, true), "No setting changes");
        assert_eq!(changes_text(1, false, true), "1 change");
        assert_eq!(changes_text(3, true, true), "3 changes");
        assert_eq!(fix_text(1), "1 setting to fix");
        assert_eq!(fix_text(2), "2 settings to fix");
        assert!(text_only_note(0, true, true).is_some_and(|note| note.contains("comments")));
        assert_eq!(text_only_note(0, false, true), None);
        assert_eq!(text_only_note(2, true, true), None);
        assert_eq!(save_label(true, "zakurad"), "Save and restart zakurad");
        assert_eq!(save_label(false, "zebrad"), "Save");
        assert!(saved_message(true, "zebrad").contains("zebrad restarted"));
        assert_eq!(saved_message(false, "zebrad"), "Saved.");
    }

    /// A Zakura node's file, edited as text: a change to a key zebrad's form does not have
    /// counted 0 and read "comments or formatting", and zebrad's validators, run on the keys
    /// both share, kept Save off for values Zakura takes. Its changes are counted by its text,
    /// and the form's fields do not check it.
    #[test]
    fn a_file_edited_as_text_only_is_counted_by_its_text_not_the_forms_fields() {
        let saved = with(&[(PORT.id(), "4")]);
        let typed = with(&[(PORT.id(), "four")]);
        assert!(
            !field_errors(true, &typed).is_empty(),
            "zebrad's form checks it"
        );
        assert!(field_errors(false, &typed).is_empty());
        assert_eq!(field_changes(true, &typed, &saved), vec![PORT.id()]);
        let count = field_changes(false, &typed, &saved).len();
        assert_eq!(count, 0);
        assert_eq!(changes_text(count, true, false), "Unsaved changes");
        assert_eq!(text_only_note(count, true, false), None);
        assert_eq!(changes_text(count, false, false), "No changes");
    }

    /// `ApplyError` of a kind, with a message naming it.
    fn apply_error(kind: ApplyErrorKind) -> ApplyError {
        ApplyError {
            kind,
            message: format!("{kind:?}"),
        }
    }

    #[test]
    fn a_reread_replaces_an_unedited_draft_quietly_and_names_what_it_did_to_an_edited_one() {
        // Nothing to lose: the fresh file replaces the draft and nothing is said. Whether the
        // draft could be rebuilt is not even asked.
        assert_eq!(
            reload_plan(false, || unreachable!("asked for an unedited draft")),
            (Reload::Replace, None)
        );
        // Edited and rebuildable: the field edits go back on top of the fresh file.
        assert_eq!(
            reload_plan(true, || false),
            (
                Reload::ReapplyPending,
                Some(Notice::Conflict { kept: false })
            )
        );
        // Edited as text, or more than the form's values: kept as it is.
        assert_eq!(
            reload_plan(true, || true),
            (Reload::KeepDraft, Some(Notice::Conflict { kept: true }))
        );
    }

    #[test]
    fn a_draft_is_kept_unless_it_is_the_file_with_the_forms_values() {
        // The real schema: `rpc.parallel_cpu_threads` is a user field.
        let saved = "# Managed\n\n[rpc]\nparallel_cpu_threads = 4\n";
        let mut values = values_of(saved);
        values.set(PORT.id(), Some("8".to_owned()));
        let draft = render_config(saved, &values).expect("renders");
        let current = values_of(&draft);
        let no_errors = BTreeMap::new();
        // The file with the form's edits and nothing more: the edits can be set again.
        assert!(!draft_must_be_kept(
            false,
            Some(&current),
            saved,
            &draft,
            &values,
            &no_errors
        ));
        // Edited as text: kept whatever it holds.
        assert!(draft_must_be_kept(
            true,
            Some(&current),
            saved,
            &draft,
            &values,
            &no_errors
        ));
        // Not TOML: kept, there are no values to set again.
        assert!(draft_must_be_kept(
            false,
            None,
            saved,
            "not = [toml",
            &values,
            &no_errors
        ));
        // A comment typed as text is more than the form's values.
        let commented = format!("# tuned for my box\n{draft}");
        assert!(draft_must_be_kept(
            false,
            Some(&values_of(&commented)),
            saved,
            &commented,
            &values,
            &no_errors
        ));
        // A field whose text is invalid holds the draft's value in the file, so the draft is
        // still the file with the form's values: not kept, the edit is set again (and stays
        // invalid in the form).
        let mut typing = values.clone();
        typing.set(PORT.id(), Some("abc".to_owned()));
        let errors = validation_errors([PORT].iter(), &typing);
        assert!(
            errors.contains_key(&PORT.id()),
            "the test needs an invalid text"
        );
        assert!(!draft_must_be_kept(
            false,
            Some(&current),
            saved,
            &draft,
            &typing,
            &errors
        ));
    }

    #[test]
    fn a_reload_replaces_the_draft_only_when_nothing_was_typed_meanwhile() {
        // Nothing typed while the file was read: the reload asked for happens.
        assert_eq!(
            reload_override(Reload::Replace, false, || unreachable!("no plan needed")),
            Reload::Replace
        );
        // Typed meanwhile: a replace would lose it, so the edited draft's plan is used.
        assert_eq!(
            reload_override(Reload::Replace, true, || Reload::ReapplyPending),
            Reload::ReapplyPending
        );
        assert_eq!(
            reload_override(Reload::Replace, true, || Reload::KeepDraft),
            Reload::KeepDraft
        );
        // The reloads that keep the draft are not second-guessed.
        for requested in [Reload::KeepDraft, Reload::ReapplyPending] {
            assert_eq!(
                reload_override(requested, true, || unreachable!("already keeps the draft")),
                requested
            );
        }
    }

    #[test]
    fn a_saves_outcome_decides_the_reload_and_the_notice() {
        for restarted in [false, true] {
            assert_eq!(
                after_apply(Ok(ApplyOutcome::Applied { restarted }), || unreachable!()),
                (Some(Reload::Replace), Notice::Saved { restarted })
            );
        }
        // zebrad was restarted with the kept file but did not start: said so, not "restarted
        // with the new configuration".
        let error = "zebrad exited while starting (Crash)";
        assert_eq!(
            after_apply(
                Ok(ApplyOutcome::NotStarted {
                    error: error.to_owned()
                }),
                || unreachable!()
            ),
            (Some(Reload::Replace), Notice::NotStarted(error.to_owned()))
        );
        assert_eq!(
            not_started_message(error, "zebrad"),
            "Saved, but zebrad has not started with the new configuration: \
             zebrad exited while starting (Crash)."
        );
        assert_eq!(
            after_apply(
                Ok(ApplyOutcome::RolledBack {
                    error: "bad port".to_owned()
                }),
                || unreachable!()
            ),
            (
                Some(Reload::KeepDraft),
                Notice::RolledBack("bad port".to_owned())
            )
        );
        // A conflict re-reads the file around the draft as an edited draft's re-read does.
        assert_eq!(
            after_apply(Err(apply_error(ApplyErrorKind::Conflict)), || true),
            (Some(Reload::KeepDraft), Notice::Conflict { kept: true })
        );
        assert_eq!(
            after_apply(Err(apply_error(ApplyErrorKind::Conflict)), || false),
            (
                Some(Reload::ReapplyPending),
                Notice::Conflict { kept: false }
            )
        );
        // Every other failure wrote nothing: no reload, the message as it is.
        for kind in [
            ApplyErrorKind::InvalidToml,
            ApplyErrorKind::Forbidden,
            ApplyErrorKind::ApplyInProgress,
            ApplyErrorKind::Io,
            ApplyErrorKind::Busy,
            ApplyErrorKind::Closed,
            ApplyErrorKind::NotStarted,
            ApplyErrorKind::Internal,
        ] {
            assert_eq!(
                after_apply(Err(apply_error(kind)), || unreachable!("{kind:?}")),
                (None, Notice::Failed(format!("{kind:?}")))
            );
        }
    }

    /// A conflict on a draft that is the file with the form's edits puts those edits back on
    /// top of the fresh file. When another editor saved that file with a TOML error, they cannot
    /// be put back on it: the draft is kept as it is, and the notice says so rather than "Your
    /// edits were put back on top of it".
    #[test]
    fn a_draft_is_kept_when_the_fresh_file_is_not_toml() {
        // The real schema: `rpc.parallel_cpu_threads` is a user field.
        let saved = "[rpc]\nparallel_cpu_threads = 4\n";
        let values = with(&[(PORT.id(), "8")]);
        let draft = render_config(saved, &values).expect("renders");
        assert!(
            !draft_must_be_kept(
                false,
                Some(&values_of(&draft)),
                saved,
                &draft,
                &values,
                &BTreeMap::new()
            ),
            "the test needs a draft whose edits are put back"
        );
        let (planned, notice) = after_apply(Err(apply_error(ApplyErrorKind::Conflict)), || false);
        assert_eq!(planned, Some(Reload::ReapplyPending));

        let broken = "[rpc]\nparallel_cpu_threads = [\n";
        let done = reload_on(Reload::ReapplyPending, broken);
        assert_eq!(done, Reload::KeepDraft);
        assert_eq!(
            notice_after(notice.clone(), Some(done)),
            Notice::Conflict { kept: true }
        );

        // A fresh file that is TOML takes the edits on top.
        let fresh = "# x\n[rpc]\nparallel_cpu_threads = 2\n";
        assert_eq!(
            reload_on(Reload::ReapplyPending, fresh),
            Reload::ReapplyPending
        );
        assert_eq!(
            notice_after(notice, Some(Reload::ReapplyPending)),
            Notice::Conflict { kept: false }
        );
        // The other reloads, and the other notices, are as planned.
        assert_eq!(reload_on(Reload::Replace, broken), Reload::Replace);
        assert_eq!(reload_on(Reload::KeepDraft, broken), Reload::KeepDraft);
        let rolled_back = Notice::RolledBack("bad port".to_owned());
        assert_eq!(
            notice_after(rolled_back.clone(), Some(Reload::KeepDraft)),
            rolled_back
        );
        let saved_notice = Notice::Saved { restarted: true };
        assert_eq!(
            notice_after(saved_notice.clone(), Some(Reload::Replace)),
            saved_notice
        );
    }

    /// The user saves node A, then picks node B while A's zebrad restarts: A's outcome is not
    /// B's, and B's draft is not the one A's save kept or replaced.
    #[test]
    fn a_saves_outcome_stays_off_another_nodes_page() {
        let a = (0, NodeId::new("zebrad-mainnet").unwrap());
        let b = (1, NodeId::new("zebrad-testnet").unwrap());
        let outcomes = || {
            [
                Ok(ApplyOutcome::Applied { restarted: true }),
                Ok(ApplyOutcome::NotStarted {
                    error: "zebrad is still starting".to_owned(),
                }),
                Ok(ApplyOutcome::RolledBack {
                    error: "bad port".to_owned(),
                }),
                Err(apply_error(ApplyErrorKind::Conflict)),
                Err(apply_error(ApplyErrorKind::Io)),
            ]
        };
        for result in outcomes() {
            assert_eq!(
                outcome_on_page(&a, &b, false, result, || unreachable!(
                    "B's draft is not A's"
                )),
                OnPage::Elsewhere
            );
        }
        // On the saved node's draft, the outcome is treated as usual.
        for result in outcomes() {
            assert_eq!(outcome_on_page(&a, &a, true, result.clone(), || true), {
                let (reload, notice) = after_apply(result, || true);
                OnPage::Draft(reload, notice)
            });
        }
    }

    /// The user saves node A (zebrad rejects the file), picks B, then picks A again while A's
    /// zebrad starts with the restored file: A's draft is now its file as read on the way back,
    /// not the one saved. The rollback holds no "Your draft is kept" over it, nor does any other
    /// outcome treat it as the saved draft; the file is read again, since it may have been read
    /// before the rollback put the previous one back.
    #[test]
    fn a_saves_outcome_stays_off_its_own_page_shown_again_with_another_draft() {
        let a = (0, NodeId::new("zebrad-mainnet").unwrap());
        for result in [
            Ok(ApplyOutcome::Applied { restarted: true }),
            Ok(ApplyOutcome::RolledBack {
                error: "Configuration error: unknown field `bogus`".to_owned(),
            }),
            Err(apply_error(ApplyErrorKind::Conflict)),
            Err(apply_error(ApplyErrorKind::Io)),
        ] {
            assert_eq!(
                outcome_on_page(&a, &a, false, result, || unreachable!(
                    "the draft shown is not the one saved"
                )),
                OnPage::Reread
            );
        }
        // Under another id (a rename), the page reads the file itself; the outcome stays off.
        let renamed = (0, NodeId::new("zebrad-testnet").unwrap());
        assert_eq!(
            outcome_on_page(
                &a,
                &renamed,
                true,
                Ok(ApplyOutcome::Applied { restarted: true }),
                || { unreachable!("the page reads the renamed node's file itself") }
            ),
            OnPage::Elsewhere
        );
    }

    /// A save fails after the long stop and start while another draft is shown (another node, or
    /// the saved node picked again): the failure goes to the saved node's timeline, since the
    /// page did not show it. One the page showed does not, and successes and rollbacks are on
    /// the timeline anyway.
    #[test]
    fn a_failure_the_page_did_not_show_goes_to_the_saved_nodes_timeline() {
        for kind in [
            ApplyErrorKind::Io,
            ApplyErrorKind::Internal,
            ApplyErrorKind::Closed,
            ApplyErrorKind::Conflict,
        ] {
            let result = Err(apply_error(kind));
            assert_eq!(
                failure_for_timeline(&result, false),
                Some(&apply_error(kind)),
                "{kind:?}"
            );
            assert_eq!(failure_for_timeline(&result, true), None, "{kind:?}");
        }
        for result in [
            Ok(ApplyOutcome::Applied { restarted: true }),
            Ok(ApplyOutcome::RolledBack {
                error: "bad port".to_owned(),
            }),
        ] {
            assert_eq!(failure_for_timeline(&result, false), None);
        }
    }

    #[test]
    fn saving_restarts_unless_stopped_stopping_or_failed() {
        assert!(restarts_zebrad(&Phase::Running));
        assert!(restarts_zebrad(&Phase::Starting));
        assert!(restarts_zebrad(&Phase::Backoff {
            until: std::time::UNIX_EPOCH,
            crashes: 1,
        }));
        // The backend refuses a save while zebrad is stopping.
        assert!(!restarts_zebrad(&Phase::Stopping));
        assert!(!restarts_zebrad(&Phase::Stopped));
        assert!(!restarts_zebrad(&Phase::Failed {
            class: launcher_types::ExitClass::ConfigError,
        }));
    }
}

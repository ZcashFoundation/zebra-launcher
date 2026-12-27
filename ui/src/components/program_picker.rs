//! Where a node's program comes from, as the add-node dialog and the node's Settings pick it
//! (docs/MULTI-NODE.md): a bundled Zebra channel, a release that Zeal downloads and verifies
//! (Linux only), or a file the user picks, which the backend runs with `--version` before a
//! node takes it.

use std::time::{Duration, UNIX_EPOCH};

use launcher_types::{NodeKind, NodeProgram, ReleaseInfo, ReleaseState, ZebradChannel};
use leptos::{prelude::*, task::spawn_local};

use crate::{api, backend, clock, components::zebrad_channel::ZebradChannelPicker, format};

/// How often the release list is read again while a release downloads.
const POLL: Duration = Duration::from_secs(2);

/// Where a program comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Bundled,
    Release,
    File,
}

/// A release's state in a few words, beside its tag; `now` in seconds since the Unix epoch.
pub fn release_state_text(state: &ReleaseState, now: u64) -> String {
    match state {
        ReleaseState::Listed => "not downloaded yet".to_owned(),
        ReleaseState::Downloading { done, total } => match total {
            Some(total) => format!(
                "downloading, {} of {}",
                format::bytes(*done),
                format::bytes(*total)
            ),
            None => format!("downloading, {}", format::bytes(*done)),
        },
        ReleaseState::Verified { commit, .. } => match commit {
            // A commit is hexadecimal; `get` refuses to cut inside a character all the same.
            Some(commit) => format!("verified, commit {}", commit.get(..8).unwrap_or(commit)),
            None => "verified".to_owned(),
        },
        ReleaseState::Failed { why, retry_at } => match retry_at {
            Some(at) => format!(
                "download failed: {why}; tried again in {}",
                format::rough_duration(Duration::from_secs(at.saturating_sub(now)))
            ),
            None => format!("download failed: {why}"),
        },
        ReleaseState::Rejected { why } => format!("failed verification, never run: {why}"),
        ReleaseState::Unsupported { why } => format!("does not run here: {why}"),
    }
}

/// Whether a node may take a release in `state`: not one that failed verification or does not
/// run here.
fn runnable(state: &ReleaseState) -> bool {
    !matches!(
        state,
        ReleaseState::Rejected { .. } | ReleaseState::Unsupported { .. }
    )
}

/// A program being picked. Each source keeps its own pick, so going back to it finds it again.
#[derive(Clone, Copy)]
pub struct ProgramChoice {
    source: RwSignal<Source>,
    channel: RwSignal<ZebradChannel>,
    /// The release's tag, picked in the list or typed.
    tag: RwSignal<String>,
    file: RwSignal<Option<String>>,
    /// The program the node runs ([`show`](Self::show)), which it keeps without a new check
    /// ([`keeps`](Self::keeps)).
    runs: RwSignal<Option<NodeProgram>>,
    /// What the check of `file` said: its version, or why it is refused; `None` while it runs.
    check: RwSignal<Option<Result<String, String>>>,
    /// The kind's releases, newest first, as the backend lists them.
    releases: RwSignal<Vec<ReleaseInfo>>,
    /// The number of the latest read of `releases`; an older read stops. The choice owns its
    /// reads, not the picker, so a dialog's go on through its review.
    reads: StoredValue<u64>,
    /// Whether "Download now" waits for its download.
    fetching: RwSignal<bool>,
    /// Why "Look now" did not fetch every kind's list, shown under it while no release is
    /// listed. A list that comes ends it, so another kind's failure does not stay under it.
    unlisted: RwSignal<Option<String>>,
    /// How many times a node's program was shown ([`show`](Self::show)): a file picked for one
    /// is dropped once another is shown.
    shown: StoredValue<u64>,
}

impl ProgramChoice {
    pub fn new() -> Self {
        ProgramChoice {
            source: RwSignal::new(Source::Bundled),
            channel: RwSignal::new(ZebradChannel::Stable),
            tag: RwSignal::new(String::new()),
            file: RwSignal::new(None),
            runs: RwSignal::new(None),
            check: RwSignal::new(None),
            releases: RwSignal::new(Vec::new()),
            reads: StoredValue::new(0),
            fetching: RwSignal::new(false),
            unlisted: RwSignal::new(None),
            shown: StoredValue::new(0),
        }
    }

    /// Starts over for a new node of `kind`: Stable for Zebra off the website, which offers no
    /// bundled zebrad; otherwise the newest release on Linux (picked once the list comes), a
    /// file elsewhere. The releases are not read again until a picker shows.
    pub fn start_over(&self, kind: NodeKind) {
        self.show(&NodeProgram::Bundled);
        self.new_read();
        self.fetching.set(false);
        self.unlisted.set(None);
        self.releases.set(Vec::new());
        self.source.set(if kind.bundled() && bundled_offered() {
            Source::Bundled
        } else if api::releases_offered() {
            Source::Release
        } else {
            Source::File
        });
    }

    /// Shows `program`, the one a node runs, with nothing else picked.
    pub fn show(&self, program: &NodeProgram) {
        let (source, tag, file) = match program {
            NodeProgram::Release { tag } => (Source::Release, tag.clone(), None),
            NodeProgram::File { path } => (Source::File, String::new(), Some(path.clone())),
            _ => (Source::Bundled, String::new(), None),
        };
        self.source.set(source);
        self.channel
            .set(program.channel().unwrap_or(ZebradChannel::Stable));
        self.tag.set(tag);
        self.runs.set(Some(program.clone()));
        self.file.set(file);
        self.check.set(None);
        self.shown
            .update_value(|shown| *shown = shown.wrapping_add(1));
    }

    /// Whether `program` is the one the node runs, which it keeps without a new check: its file
    /// is not run again, and its release is not refused for a state it came to since (it failed
    /// verification, or does not run on this computer), so the node's other settings can be
    /// saved.
    fn keeps(&self, program: &NodeProgram) -> bool {
        self.runs.with(|runs| runs.as_ref() == Some(program))
    }

    /// The program picked for a node of `kind`, or what is still missing, as a sentence.
    pub fn program(&self, kind: NodeKind) -> Result<NodeProgram, String> {
        match self.source.get() {
            Source::Bundled => Ok(NodeProgram::from_channel(self.channel.get())),
            Source::Release => {
                let tag = self.tag.with(|tag| tag.trim().to_owned());
                if tag.is_empty() {
                    return Err("Pick a release, or type its tag.".to_owned());
                }
                let state = self.releases.with(|releases| {
                    (releases.iter().find(|release| release.tag == tag))
                        .map(|release| release.state.clone())
                });
                let program = NodeProgram::Release { tag: tag.clone() };
                match state {
                    Some(state) if !runnable(&state) && !self.keeps(&program) => {
                        Err(format!("Pick another release than {tag}."))
                    }
                    _ => Ok(program),
                }
            }
            Source::File => match (self.file.get(), self.check.get()) {
                (Some(path), _) if self.keeps(&NodeProgram::File { path: path.clone() }) => {
                    Ok(NodeProgram::File { path })
                }
                (None, _) => Err(format!("Choose the {} file.", kind.program())),
                (Some(_), None) => Err("Checking the file…".to_owned()),
                (Some(_), Some(Err(_))) => Err("Choose another file.".to_owned()),
                (Some(path), Some(Ok(_))) => Ok(NodeProgram::File { path }),
            },
        }
    }

    /// Takes `path` as the file for the picker showing `kind`, and has the backend check it.
    /// The system's chooser leaves the window usable, so the picker may have gone (`kind` with
    /// it) by the time the file comes, or shown another node's program since the chooser opened
    /// (`shown`, [`Self::shown`]): the step or the node it was picked for has gone, and so does
    /// the pick.
    fn pick_file(&self, kind: Signal<NodeKind>, path: String, shown: u64) {
        let Some(kind) = kind.try_get_untracked() else {
            return;
        };
        if self.shown.try_get_value() != Some(shown) {
            return;
        }
        self.file.set(Some(path.clone()));
        self.check.set(None);
        let (file, check) = (self.file, self.check);
        spawn_local(async move {
            let answer = api::check_program(kind, path.clone()).await;
            // Unless another file was picked meanwhile.
            if file.try_get_untracked().flatten() == Some(path) {
                check.try_set(Some(answer.map_err(|failure| failure.0)));
            }
        });
    }

    /// A new read's number, which stops any older read; `None` once the choice has gone.
    fn new_read(self) -> Option<u64> {
        self.reads.try_update_value(|reads| {
            *reads = reads.wrapping_add(1);
            *reads
        })
    }

    /// Reads `kind`'s releases, then again every [`POLL`] while one downloads or "Download now"
    /// waits, until a newer read starts, the choice starts over or goes.
    fn read_releases(self, kind: NodeKind) {
        if let Some(mine) = self.new_read() {
            self.poll_releases(kind, mine);
        }
    }

    /// One read of [`read_releases`](Self::read_releases), the read `mine`.
    fn poll_releases(self, kind: NodeKind, mine: u64) {
        spawn_local(async move {
            let Ok(list) = api::list_releases(kind).await else {
                return;
            };
            if self.take_releases(list, mine) {
                set_timeout(move || self.poll_releases(kind, mine), POLL);
            }
        });
    }

    /// Takes the `list` that the read `mine` gave, unless a newer read started. With no tag
    /// picked, it picks the newest release a node can take. A list with releases ends a "Look
    /// now" failure. Whether to read again. A retired release is never picked: Mainnet is the
    /// default network.
    fn take_releases(self, list: Vec<ReleaseInfo>, mine: u64) -> bool {
        if self.reads.try_get_value() != Some(mine) {
            return false;
        }
        if !list.is_empty() {
            self.unlisted.set(None);
        }
        if self.tag.with_untracked(String::is_empty)
            && let Some(newest) = (list.iter())
                .find(|release| release.in_window && !release.retired && runnable(&release.state))
        {
            self.tag.set(newest.tag.clone());
        }
        let downloading =
            (list.iter()).any(|release| matches!(release.state, ReleaseState::Downloading { .. }));
        self.releases.set(list);
        downloading || self.fetching.get_untracked()
    }
}

/// Whether the backend offers the bundled zebrad: the website's server does not run it.
fn bundled_offered() -> bool {
    !backend::is_web()
}

/// Reads `kind`'s releases with `read` each time the picker comes `on_screen`, and while it is
/// on screen, when the kind changes or a start of the node begins or ends the download of its
/// release (`downloading`). The node's Settings stays mounted ([`crate::app::Tab::stays_mounted`]):
/// its picker's first read, while Zeal opens, would otherwise be its last.
fn read_on_screen(
    kind: Signal<NodeKind>,
    on_screen: Signal<bool>,
    downloading: Signal<Option<String>>,
    read: impl Fn(NodeKind) + 'static,
) {
    Effect::new(move |_| {
        let kind = kind.get();
        downloading.track();
        if on_screen.get() {
            read(kind);
        }
    });
}

/// The program picker: the sources a node of `kind` may take, and the pick of the one chosen.
/// The release list is read each time the picker comes on screen, and while it is, when the
/// kind changes or a start of the node begins or ends a download ([`read_on_screen`]); then every
/// 2 s while a release downloads, till the picker leaves the screen or the choice starts over.
/// While it lists none, "Look now" fetches the lists and says why one was not. Off Linux there
/// are no releases to pick.
#[component]
pub fn ProgramPicker(
    choice: ProgramChoice,
    #[prop(into)] kind: Signal<NodeKind>,
    /// Whether the picker is on screen: in a shown window, and on a page that stays mounted,
    /// while its tab is on screen.
    #[prop(into)]
    on_screen: Signal<bool>,
    /// The release a start of the node downloads first ([`launcher_types::Status::downloading`]),
    /// for a picker that shows a node's program.
    #[prop(into, optional)]
    downloading: Signal<Option<String>>,
    beta_unavailable: bool,
    /// Whether the picker shows an existing node's program, whose channel a pick may change:
    /// only then does the channel choice warn about the database.
    #[prop(optional)]
    existing: bool,
    /// Whether headless.toml sets the program: the picker reads as it is, with no "Choose…".
    #[prop(into, optional)]
    locked: Signal<bool>,
) -> impl IntoView {
    let offered = api::releases_offered();
    let runs = Signal::derive(move || {
        existing
            .then(|| {
                choice
                    .runs
                    .with(|runs| runs.as_ref().and_then(NodeProgram::channel))
            })
            .flatten()
    });
    let picking = RwSignal::new(false);
    let failure = RwSignal::new(None::<String>);
    // A download or refresh may end after the picker went: it reads nothing then, and the
    // choice's own reads go on.
    let read = move || {
        if let Some(kind) = kind.try_get_untracked() {
            choice.read_releases(kind);
        }
    };
    if offered {
        read_on_screen(kind, on_screen, downloading, move |kind| {
            choice.read_releases(kind)
        });
        // Off screen, a new read ends a download's polls; back on screen, a read starts them.
        Effect::new(move |_| (!on_screen.get()).then(|| choice.new_read()));
    }
    let picked = move || {
        let tag = choice.tag.with(|tag| tag.trim().to_owned());
        let state = choice.releases.with(|releases| {
            (releases.iter().find(|release| release.tag == tag))
                .map(|release| release.state.clone())
        });
        (tag, state)
    };
    let fetch = move |_| {
        let (tag, kind) = (untrack(picked).0, kind.get_untracked());
        choice.fetching.set(true);
        failure.set(None);
        spawn_local(async move {
            let fetched = api::fetch_release(kind, tag.clone()).await;
            choice.fetching.try_set(false);
            if let Err(why) = fetched {
                failure.try_set(Some(format!("Could not download {tag}: {why}")));
            }
            read();
        });
        // After the download starts, and every 2 s while it runs.
        read();
    };
    let refresh = move |_| {
        choice.unlisted.set(None);
        spawn_local(async move {
            if let Err(why) = api::refresh_releases().await {
                let why = format!("Could not list the releases: {why}");
                choice.unlisted.try_set(Some(why));
            }
            read();
        });
    };
    let pick = move |_| {
        picking.set(true);
        failure.set(None);
        let shown = choice.shown.get_value();
        spawn_local(async move {
            match api::pick_program().await {
                Ok(Some(path)) => choice.pick_file(kind, path, shown),
                Ok(None) => {}
                Err(why) => {
                    failure.try_set(Some(format!("Could not open the file picker: {why}")));
                }
            }
            picking.try_set(false);
        });
    };

    let release_view = move || {
        let now = (clock::now().duration_since(UNIX_EPOCH)).map_or(0, |since| since.as_secs());
        let rows = choice.releases.get().into_iter().map(move |release| {
            let tag = release.tag.clone();
            let mine = tag.clone();
            view! {
                <label class="radio">
                    <input
                        type="radio"
                        name="program-release"
                        prop:checked=move || choice.tag.with(|picked| picked.trim() == mine)
                        disabled=!runnable(&release.state)
                        on:change=move |_| choice.tag.set(tag.clone())
                    />
                    <code>{release.tag.clone()}</code>
                    <span class="muted">{release_state_text(&release.state, now)}</span>
                </label>
            }
        });
        view! {
            <div role="radiogroup" aria-label="Release">{rows.collect_view()}</div>
            {choice.releases.with(Vec::is_empty).then(|| view! {
                <p class="muted form-note">
                    "Zeal has not listed any releases yet. "
                    {backend::can_write().then(|| view! { <button type="button" on:click=refresh>"Look now"</button> })}
                </p>
                {move || choice.unlisted.get().map(|text| view! { <p class="error" role="alert">{text}</p> })}
            })}
        }
    };
    let can_fetch = move || match picked() {
        (tag, _) if tag.is_empty() => false,
        (_, Some(ReleaseState::Verified { .. } | ReleaseState::Downloading { .. })) => false,
        _ => !choice.fetching.get(),
    };
    let release_pick = move || {
        view! {
            {release_view}
            <div class="form-row">
                <input
                    type="text"
                    class="cfg-mono"
                    spellcheck="false"
                    aria-label="Release tag"
                    placeholder="Another tag, such as v1.2.3"
                    prop:value=move || choice.tag.get()
                    on:input=move |event| choice.tag.set(event_target_value(&event))
                />
                {backend::can_write().then(|| view! {
                    <button type="button" disabled=move || !can_fetch() on:click=fetch>"Download now"</button>
                })}
            </div>
            <p class="muted form-note">
                "Verified with its project's signature. Zeal downloads it when the node starts, unless it has it already."
            </p>
        }
    };
    let file_note = move || {
        let program = kind.get().program();
        match (choice.file.get(), choice.check.get()) {
            (None, _) => None,
            (Some(path), None) if choice.keeps(&NodeProgram::File { path: path.clone() }) => Some(view! {
                <p class="muted form-note">
                    {move || match locked.get() {
                        true => "The node runs this file. Unverified: named in headless.toml.",
                        false => "The node runs this file. Unverified: picked by you.",
                    }}
                </p>
            }.into_any()),
            (Some(_), None) => Some(view! { <p class="muted form-note">"Checking it with --version…"</p> }.into_any()),
            (Some(_), Some(Ok(version))) => Some(view! {
                <p class="muted form-note">
                    {format!("{program} {version}. Unverified: Zeal checked only that it names itself {program}, and runs it with your rights.")}
                </p>
            }.into_any()),
            (Some(_), Some(Err(why))) => Some(view! { <p class="form-note warn">{format!("Refused: {why}.")}</p> }.into_any()),
        }
    };
    let file_pick = move || {
        view! {
            <div class="form-row">
                <code>{move || choice.file.get().unwrap_or_else(|| "No file chosen".to_owned())}</code>
                {move || (backend::can_write() && !locked.get()).then(|| view! { <button type="button" disabled=move || picking.get() on:click=pick>"Choose…"</button> })}
            </div>
            {file_note}
        }
    };
    let sources = move || {
        let kind = kind.get();
        [Source::Bundled, Source::Release, Source::File]
            .into_iter()
            .filter(move |source| match source {
                Source::Bundled => kind.bundled() && bundled_offered(),
                Source::Release => offered,
                Source::File => true,
            })
            .map(|source| {
                let label = match source {
                    Source::Bundled => "Bundled",
                    Source::Release => "Release",
                    Source::File => "File",
                };
                view! {
                    <button
                        type="button"
                        role="radio"
                        class:active=move || choice.source.get() == source
                        aria-checked=move || (choice.source.get() == source).to_string()
                        on:click=move |_| choice.source.set(source)
                    >
                        {label}
                    </button>
                }
            })
            .collect_view()
    };
    view! {
        <div class="form-value program-picker">
            <div class="dash-segmented" role="radiogroup" aria-label="Where the program comes from">
                {sources}
            </div>
            {(!offered).then(|| view! {
                <p class="muted form-note">"Zebra and Zakura publish Linux binaries only."</p>
            })}
            {move || match choice.source.get() {
                Source::Bundled => view! {
                    <ZebradChannelPicker selected=choice.channel beta_unavailable=beta_unavailable runs />
                }
                .into_any(),
                Source::Release => release_pick().into_any(),
                Source::File => file_pick().into_any(),
            }}
            {move || failure.get().map(|text| view! { <p class="error" role="alert">{text}</p> })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The states whose words are worked out: sizes, a commit cut to 8 digits, a retry's wait.
    #[test]
    fn every_release_state_reads_as_words() {
        let now = 1_000_000;
        let cases = [
            (
                ReleaseState::Downloading {
                    done: 12_300_000,
                    total: Some(50_000_000),
                },
                "downloading, 12.3 MB of 50.0 MB",
            ),
            (
                ReleaseState::Verified {
                    sha256: "0".repeat(64),
                    commit: Some("a1b2c3d4e5f6".into()),
                },
                "verified, commit a1b2c3d4",
            ),
            (
                ReleaseState::Failed {
                    why: "the server timed out".into(),
                    retry_at: Some(now + 300),
                },
                "download failed: the server timed out; tried again in 5 min",
            ),
        ];
        for (state, text) in cases {
            assert_eq!(release_state_text(&state, now), text, "{state:?}");
        }
    }

    /// Sweep 2's T15: The node's Settings stays mounted, so its picker read the releases once, while
    /// Zeal opened. A release that a start of the node downloaded still said "not downloaded
    /// yet", and the releases listed since never showed.
    #[test]
    fn the_releases_are_read_each_time_the_picker_comes_on_screen() {
        use crate::app::tests::{run_tasks, test_tasks};

        test_tasks();
        let owner = Owner::new();
        owner.with(|| {
            let kind = RwSignal::new(NodeKind::Zakura);
            let (on_screen, downloading) = (RwSignal::new(true), RwSignal::new(None));
            let reads = StoredValue::new(Vec::new());
            let read = move |kind| reads.update_value(|reads| reads.push(kind));
            read_on_screen(kind.into(), on_screen.into(), downloading.into(), read);
            run_tasks();
            assert_eq!(reads.get_value(), [NodeKind::Zakura], "the page shows");
            // The Dashboard, then the node's Settings again.
            on_screen.set(false);
            run_tasks();
            on_screen.set(true);
            run_tasks();
            assert_eq!(reads.get_value().len(), 2, "the page shows again");
            // "Restart now": the start downloads the node's release, then runs it.
            downloading.set(Some("v1.9.2".to_owned()));
            run_tasks();
            downloading.set(None);
            run_tasks();
            assert_eq!(reads.get_value().len(), 4, "the download begins and ends");
            // Hidden, a node of the other kind is picked and starts a download: nothing is
            // read until the page shows again, then the releases of the kind it shows.
            on_screen.set(false);
            kind.set(NodeKind::Zebrad);
            downloading.set(Some("v7.3.0".to_owned()));
            run_tasks();
            assert_eq!(reads.get_value().len(), 4, "a hidden page reads nothing");
            on_screen.set(true);
            run_tasks();
            assert_eq!(reads.get_value()[4..], [NodeKind::Zebrad]);
        });
    }

    #[test]
    fn the_releases_are_read_past_the_picker_until_the_choice_starts_over() {
        let owner = Owner::new();
        let choice = owner.with(ProgramChoice::new);
        choice.source.set(Source::Release);
        let zakura = |state| {
            vec![ReleaseInfo {
                kind: NodeKind::Zakura,
                tag: "v1.9.1".into(),
                published_at: 1,
                in_window: true,
                retired: false,
                state,
            }]
        };
        let downloading = || {
            zakura(ReleaseState::Downloading {
                done: 1,
                total: None,
            })
        };
        let mine = choice.new_read().expect("the choice lives");
        // "Download now", then Review at once: the picker goes, and the choice reads on while
        // the download is not listed yet, then while it runs.
        choice.fetching.set(true);
        assert!(choice.take_releases(zakura(ReleaseState::Listed), mine));
        assert!(choice.take_releases(downloading(), mine));
        choice.fetching.set(false);
        let rejected = ReleaseState::Rejected {
            why: "the signature does not match".into(),
        };
        assert!(!choice.take_releases(zakura(rejected), mine));
        // So Add sees the release it would add fail verification.
        assert_eq!(
            choice.program(NodeKind::Zakura),
            Err("Pick another release than v1.9.1.".into())
        );
        // The dialog closes: a read under way is dropped and not repeated.
        choice.start_over(NodeKind::Zebrad);
        assert!(!choice.take_releases(downloading(), mine));
        assert!(choice.releases.with_untracked(Vec::is_empty));
    }

    /// Sweep 3 U6 review: "Look now" fails when any kind's list is not fetched. A Zebra picker
    /// whose "Look now" listed Zebra's releases while GitHub refused Zakura's kept "Could not
    /// list the releases: Zakura: ... 403" under them until "Download now" or "Choose…".
    #[test]
    fn a_look_now_failure_ends_once_the_releases_are_listed() {
        let owner = Owner::new();
        let choice = owner.with(ProgramChoice::new);
        choice.source.set(Source::Release);
        let refused = || Some("Could not list the releases: Zakura: 403 Forbidden".to_owned());
        let mine = choice.new_read().expect("the choice lives");
        choice.unlisted.set(refused());
        // Nothing listed yet: the failure says why.
        choice.take_releases(Vec::new(), mine);
        assert_eq!(choice.unlisted.get_untracked(), refused());
        let zebra = ReleaseInfo {
            kind: NodeKind::Zebrad,
            tag: "v7.3.0".into(),
            published_at: 1,
            in_window: true,
            retired: false,
            state: ReleaseState::Listed,
        };
        choice.take_releases(vec![zebra], mine);
        assert_eq!(choice.unlisted.get_untracked(), None);
        // The add-node dialog keeps its choice: a failure does not show again when it reopens.
        choice.unlisted.set(refused());
        choice.start_over(NodeKind::Zebrad);
        assert_eq!(choice.unlisted.get_untracked(), None);
    }

    #[test]
    fn the_release_a_node_runs_is_kept_whatever_its_state() {
        let owner = Owner::new();
        let choice = owner.with(ProgramChoice::new);
        let own = NodeProgram::Release {
            tag: "v1.9.1".into(),
        };
        choice.show(&own);
        let unsupported = |tag: &str| ReleaseInfo {
            kind: NodeKind::Zakura,
            tag: tag.into(),
            published_at: 1,
            in_window: true,
            retired: false,
            state: ReleaseState::Unsupported {
                why: "this CPU lacks BMI2".into(),
            },
        };
        let mine = choice.new_read().expect("the choice lives");
        choice.take_releases(vec![unsupported("v1.9.1"), unsupported("v1.9.0")], mine);
        // The node's Settings saves the node's other fields: its release is not sent again.
        assert_eq!(choice.program(NodeKind::Zakura), Ok(own));
        choice.tag.set("v1.9.0".into());
        assert_eq!(
            choice.program(NodeKind::Zakura),
            Err("Pick another release than v1.9.0.".into())
        );
    }

    #[test]
    fn a_file_picked_after_the_picker_went_is_dropped() {
        let owner = Owner::new();
        let (choice, kind) = owner.with(|| (ProgramChoice::new(), RwSignal::new(NodeKind::Zakura)));
        let picker = owner.child();
        let shown = picker.with(|| Signal::from(kind));
        // The chooser is still open when the dialog goes Back, or closes.
        let at = choice.shown.get_value();
        picker.cleanup();
        choice.pick_file(shown, "/usr/local/bin/zakurad".into(), at);
        assert_eq!(choice.file.get_untracked(), None);
    }

    /// M4 review: the node's Settings keeps its choice across nodes, so a file chosen after another
    /// node was picked became that node's edit, checked against its kind.
    #[test]
    fn a_file_picked_after_another_node_was_shown_is_dropped() {
        let owner = Owner::new();
        let (choice, kind) = owner.with(|| (ProgramChoice::new(), RwSignal::new(NodeKind::Zakura)));
        let on = |path: &str| NodeProgram::File { path: path.into() };
        owner.with(|| choice.show(&on("/opt/a/zebrad")));
        let at = choice.shown.get_value();
        owner.with(|| choice.show(&on("/opt/b/zakurad")));
        choice.pick_file(Signal::from(kind), "/opt/zebrad".into(), at);
        assert_eq!(
            choice.file.get_untracked().as_deref(),
            Some("/opt/b/zakurad")
        );
    }
}

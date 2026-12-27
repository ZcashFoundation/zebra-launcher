//! The status card: the health verdict with its actions, one line of the node's figures (sync,
//! peers, uptime, chain size) and the sync progress: a bar while the node is behind, and the
//! line with the pace, the time left and the last block. The verdict itself comes from
//! [`crate::health::health_verdict`]; this card maps its level to an icon, a word and a colour
//! class, and its actions to the backend calls. The pure parts are tested natively.

use std::time::{Duration, SystemTime};

use launcher_types::{NodeId, NodeKind, OpenTarget};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::Tab,
    backend,
    charts::{phase_note, sync_summary, uptime_text, widgets::Meter},
    clipboard::copy_to_clipboard,
    components::{
        node_commands::NodeCommands, reset_config::ResetConfigButton, transient::Transient,
        updates::CheckForUpdate,
    },
    format::{bytes, local_when_short, named},
    health::{Action, Level, last_block_text, summary_text},
    insights::{SyncSnapshot, SyncStage},
    log_view::LogRequest,
    stats_history::{HERO_RATE_WINDOW, StatsHistory},
};
use launcher_types::thousands;

use super::{Dash, Icon, with_health_input};

/// How long "Copied" stays beside the Copy summary button.
const COPIED_FOR: Duration = Duration::from_secs(2);

/// The class that colours the card's edge and the chip's icon: `dash-level-` plus the
/// level's tone (`good`, `neutral`, `warning`, `serious`, `critical`).
pub fn level_class(level: Level) -> String {
    format!("dash-level-{}", level.tone())
}

pub fn level_icon(level: Level) -> Icon {
    match level {
        Level::Healthy => Icon::Check,
        Level::Neutral => Icon::Clock,
        Level::Attention | Level::Urgent => Icon::Warning,
        Level::Problem => Icon::Cross,
    }
}

/// What the chip says: the level's word (`Healthy`, `Attention`, `Problem`), or the headline
/// itself for a neutral verdict (`Syncing`, `Stopped`), which has no word of its own.
pub fn chip_word(level: Level, headline: &str) -> String {
    level
        .word()
        .map_or_else(|| headline.to_owned(), str::to_owned)
}

/// What follows the chip: the headline, unless the chip already is the headline.
pub fn chip_rest(level: Level, headline: &str) -> Option<String> {
    level.word().map(|_| headline.to_owned())
}

/// The verb in "Could not …" when an action on a node of `kind` fails, naming its program.
pub fn action_verb(action: &Action, kind: NodeKind) -> String {
    let verb = match action {
        Action::Start | Action::StartNow => "start zebrad",
        Action::StartKillingStale => "stop the earlier zebrad and start",
        Action::Restart => "restart zebrad",
        Action::Install => "install the update",
        Action::CancelUpdate => "cancel the update",
        Action::OpenLogsFolder => "open the logs folder",
        Action::OpenReleases => "open the releases page",
        Action::OpenDataFolder => "open the data folder",
        Action::ShowInLogs(_)
        | Action::OpenConfigure
        | Action::OpenNodeSettings
        | Action::ResetConfig
        | Action::CheckForUpdates => "do that",
    };
    named(verb, kind)
}

/// The hero's pace on the fixed [`HERO_RATE_WINDOW`]: blocks per minute and the time left to
/// the tip, for the run that began at `started_at`.
pub fn hero_pace(
    history: &StatsHistory,
    started_at: Option<SystemTime>,
    now: SystemTime,
) -> (Option<f64>, Option<Duration>) {
    (
        history.block_rate_from(Some(HERO_RATE_WINDOW), started_at, now),
        history.eta_to_tip_from(Some(HERO_RATE_WINDOW), started_at, now),
    )
}

/// The hero's last block age, for the run that began at `started_at`: the verdict's
/// [`last_block_text`], so the two never disagree.
pub fn hero_last_block(
    history: &StatsHistory,
    sync: Option<&SyncSnapshot>,
    started_at: Option<SystemTime>,
    now: SystemTime,
) -> Option<String> {
    last_block_text(history, sync, started_at, now)
}

/// The stage words zebrad's progress log adds to the hero line, when the report belongs to
/// this run. Syncing and at the tip are what the line already says; a slow or stalled stage is
/// the verdict's job, so the line carries no warning.
pub fn stage_prefix(
    stage: SyncStage,
    snapshot_at: SystemTime,
    started_at: Option<SystemTime>,
) -> Option<&'static str> {
    if !started_at.is_some_and(|started| snapshot_at >= started) {
        return None;
    }
    match stage {
        SyncStage::NearTip | SyncStage::WaitingForGenesis => Some(stage.stage_text()),
        SyncStage::Syncing
        | SyncStage::AtTip
        | SyncStage::Slow
        | SyncStage::Stalled
        | SyncStage::GenesisStalled => None,
    }
}

/// The hero's line: the stage words, the percentage while behind the tip (`synced`), the
/// summary's own line and the last block's age, with middle dots between them. A waiting line
/// (no sample yet) stands alone.
pub fn hero_line(
    line: &str,
    waiting: bool,
    stage: Option<&str>,
    synced: Option<&str>,
    last_block: Option<&str>,
) -> String {
    if waiting {
        return line.to_owned();
    }
    let mut parts = Vec::with_capacity(4);
    parts.extend(stage);
    parts.extend(synced);
    parts.push(line);
    parts.extend(last_block);
    parts.join(" · ")
}

/// The hero's muted second line: `Checkpoints · verified to 2,500,000` while the checkpoint
/// verifier is at work (`checkpoint`, from [`super::MetricsFacts::checkpoint_at_work`]), else
/// `Full validation since 14:02` when the log said so (`11 Dec, 14:02` on an earlier day,
/// [`local_when_short`]), else nothing.
pub fn verification_note(checkpoint: Option<u64>, full_since: Option<&str>) -> Option<String> {
    match checkpoint {
        Some(checkpoint) => Some(format!(
            "Checkpoints · verified to {}",
            thousands(checkpoint)
        )),
        None => full_since.map(|since| format!("Full validation since {since}")),
    }
}

/// The card's figures line: `8 peers · up 2 h 14 min · chain 245.3 GB`, each part left out
/// while it is unknown: `peers` and `uptime` while the node runs, `chain` once the metrics or
/// the RPC gave the state's size. The sync figures are on the hero line, beside the meter.
pub fn facts_line(peers: Option<u32>, uptime: Option<Duration>, chain: Option<u64>) -> String {
    let mut parts = Vec::with_capacity(3);
    match peers {
        Some(1) => parts.push("1 peer".to_owned()),
        Some(peers) => parts.push(format!("{peers} peers")),
        None => {}
    }
    if let Some(uptime) = uptime {
        parts.push(format!("up {}", uptime_text(uptime)));
    }
    if let Some(chain) = chain {
        parts.push(format!("chain {}", bytes(chain)));
    }
    parts.join(" · ")
}

/// Ends `id`'s command in the card's `commands`, with `failure` as its outcome. The card may
/// have gone while the command was under way (the Dashboard is mounted only while it is shown,
/// M3 §2.7), and `commands` with it: the failure is then handed back, to be shown elsewhere.
fn end_command(
    commands: RwSignal<NodeCommands<String>>,
    id: &NodeId,
    failure: Option<String>,
) -> Option<String> {
    if commands.is_disposed() {
        return failure;
    }
    commands.update(|commands| commands.end(id, failure));
    None
}

/// Runs an action: the tab switches at once, the backend calls as a command of the selected
/// node in `commands`, a failure as its outcome, or in the banner once the card went.
fn run_action(dash: Dash, action: Action, commands: RwSignal<NodeCommands<String>>) {
    let state = dash.state;
    match &action {
        Action::ShowInLogs(filter) => {
            state
                .log_request
                .set(Some(LogRequest::Text(filter.clone())));
            state.tab.set(Tab::Logs);
            return;
        }
        Action::OpenConfigure => {
            state.open_config();
            return;
        }
        Action::OpenNodeSettings => {
            state.tab.set(Tab::NodeSettings);
            return;
        }
        _ => {}
    }
    let node = state.node_untracked();
    let id = node.id();
    let kind = node.status.with_untracked(|status| status.kind);
    commands.update(|commands| commands.begin(&id));
    spawn_local(async move {
        let result = match &action {
            Action::Start | Action::StartNow => node.start().await,
            Action::StartKillingStale => api::start_node_killing_stale(&id).await,
            Action::Restart => node.restart().await,
            Action::Install => api::install_update().await,
            Action::CancelUpdate => api::cancel_update().await,
            Action::OpenLogsFolder => api::open_path(OpenTarget::LogDir, None).await,
            Action::OpenReleases => api::open_path(OpenTarget::ReleasesPage, None).await,
            Action::OpenDataFolder => api::open_path(OpenTarget::DataDir, Some(&id)).await,
            Action::ShowInLogs(_)
            | Action::OpenConfigure
            | Action::OpenNodeSettings
            | Action::ResetConfig
            | Action::CheckForUpdates => Ok(()),
        };
        let failure = result
            .err()
            .map(|error| format!("Could not {}: {error}", action_verb(&action, kind)));
        if let Some(failure) = end_command(commands, &id, failure) {
            state.backend_error.set(Some(failure));
        }
    });
}

/// One action as a control: the reset and the update check bring their own components (a
/// confirmation, a blocked state); the rest are plain buttons.
fn action_view(dash: Dash, action: Action, commands: RwSignal<NodeCommands<String>>) -> AnyView {
    match action {
        Action::ResetConfig => view! { <ResetConfigButton /> }.into_any(),
        Action::CheckForUpdates => view! { <CheckForUpdate show_result=false /> }.into_any(),
        action => {
            let label = action.label();
            view! {
                <button
                    type="button"
                    disabled=move || {
                        commands.with(|commands| commands.is_busy(&dash.state.node().id()))
                    }
                    on:click=move |_| run_action(dash, action.clone(), commands)
                >
                    {label}
                </button>
            }
            .into_any()
        }
    }
}

#[component]
pub(super) fn StatusCard(dash: Dash) -> impl IntoView {
    let state = dash.state;
    let verdict = dash.verdict;
    // The parts that rarely change are memos, so a reason that counts seconds does not rebuild
    // the chip or the buttons under the pointer.
    let level = Memo::new(move |_| verdict.with(|verdict| verdict.level));
    let headline = Memo::new(move |_| verdict.with(|verdict| verdict.headline.clone()));
    // The actions the backend and the session allow ([`Action::shown`]).
    let (backend, can_write) = (backend::get(), backend::can_write());
    let actions = Memo::new(move |_| {
        let mut actions = verdict.with(|verdict| verdict.actions.clone());
        actions.retain(|action| action.shown(backend, can_write));
        actions
    });
    // Per node: the card stays mounted while the user picks another node.
    let commands = RwSignal::new(NodeCommands::<String>::default());

    let copied = Transient::<()>::new();
    let copy = move |_| {
        let now = state.now.get_untracked();
        let node = state.node_untracked();
        let id = node.id();
        let phase_since = node.phase_since.get_untracked();
        let text = verdict.with_untracked(|verdict| {
            with_health_input(state, now, phase_since, |input| {
                summary_text(input, verdict)
            })
        });
        spawn_local(async move {
            match copy_to_clipboard(&text).await {
                Ok(()) => copied.show_for((), COPIED_FOR),
                // A failure is a sentence: it goes under the actions, not into the head line.
                Err(error) => commands.update(|commands| {
                    commands.hold(&id, format!("Could not copy the summary: {error}"));
                }),
            }
        });
    };

    // The sync hero: this run's pace on the fixed `HERO_RATE_WINDOW` and this run's last
    // block (the verdict reads the same figures), stage words from this run's progress log
    // and the checkpoint or full-validation note from the metrics and the log.
    let pace = Memo::new(move |_| {
        let now = state.now.get();
        let started = state.node().status.with(|status| status.started_at);
        state
            .node()
            .history
            .with(|history| hero_pace(history, started, now))
    });
    let hero = Memo::new(move |_| {
        let (note, kind) = (state.node().status).with(|s| (phase_note(&s.phase), s.kind));
        let (rate, eta) = pace.get();
        let mut summary = sync_summary(dash.latest.get().as_ref(), rate, eta, note);
        summary.line = named(&summary.line, kind);
        summary
    });
    let last_block = Memo::new(move |_| {
        let now = state.now.get();
        let started = state.node().status.with(|status| status.started_at);
        let node = state.node();
        node.history.with(|history| {
            node.insights
                .with(|insights| hero_last_block(history, insights.sync(), started, now))
        })
    });
    let stage = Memo::new(move |_| {
        let started = state.node().status.with(|status| status.started_at);
        state.node().insights.with(|insights| {
            insights
                .sync()
                .and_then(|sync| stage_prefix(sync.stage, sync.at, started))
        })
    });
    let line = Memo::new(move |_| {
        hero.with(|hero| {
            let synced = (!hero.at_tip).then_some(hero.figure.as_str());
            hero_line(
                &hero.line,
                hero.waiting,
                stage.get(),
                synced,
                last_block.get().as_deref(),
            )
        })
    });
    // Dated once the day it began is over: the clock is read only here, so the note is not
    // built again every second.
    let full_since = Memo::new(move |_| {
        let now = state.now.get();
        state.node().insights.with(|insights| {
            insights
                .checkpoints()
                .final_reached
                .map(|at| local_when_short(at, now))
        })
    });
    let note = Memo::new(move |_| {
        let height = dash.latest.get()?.height;
        let checkpoint = dash.metrics.get().and_then(|facts| {
            state
                .node()
                .history
                .with(|history| facts.checkpoint_at_work(history, height))
        });
        full_since.with(|since| verification_note(checkpoint, since.as_deref()))
    });
    let muted_hero = move || hero.with(|hero| hero.waiting) || !dash.running();
    // The figures line: peers and uptime while running, the chain's size.
    let facts = Memo::new(move |_| {
        let running = dash.running();
        let peers = dash
            .latest
            .get()
            .filter(|_| running)
            .map(|sample| sample.peers);
        let uptime = state
            .node()
            .status
            .with(|status| status.started_at)
            .filter(|_| running)
            .map(|started| state.now.get().duration_since(started).unwrap_or_default());
        let chain = dash
            .metrics
            .get()
            .and_then(|facts| facts.disk_bytes)
            .or_else(|| dash.details.with(|details| details.as_ref()?.size_on_disk));
        facts_line(peers, uptime, chain)
    });

    view! {
        <section
            class=move || format!("card dash-status {}", level_class(level.get()))
            aria-label="Status"
        >
            <div class="dash-verdict-head">
                // Only the level and the headline are live: the reason counts seconds.
                <span class="dash-verdict-state" role="status">
                    <span class="dash-chip">
                        {move || level_icon(level.get()).view()}
                        <strong>{move || chip_word(level.get(), &headline.get())}</strong>
                    </span>
                    {move || {
                        chip_rest(level.get(), &headline.get())
                            .map(|rest| view! { <span class="dash-verdict-headline">" · " {rest}</span> })
                    }}
                </span>
                <span class="dash-copy">
                    <button class="link" type="button" on:click=copy>
                        "Copy summary"
                    </button>
                    <span class="dash-copy-note" role="status">
                        {move || copied.get().map(|()| "Copied")}
                    </span>
                </span>
            </div>
            // A reason that is only the sync figures would repeat the hero line.
            <Show when=move || verdict.with(|verdict| !verdict.reason_is_sync_figures())>
                <p class="dash-verdict-reason">
                    {move || verdict.with(|verdict| verdict.reason.clone())}
                </p>
            </Show>
            <p class="dash-facts" class:muted=move || !dash.running()>{move || facts.get()}</p>
            // At the tip the bar would be full: the line says so instead.
            <Show when=move || hero.with(|hero| !hero.at_tip && !hero.waiting)>
                <Meter
                    fraction=Signal::derive(move || hero.with(|hero| hero.fraction))
                    label="Sync progress"
                />
            </Show>
            <p class=move || {
                if muted_hero() { "dash-hero-line muted" } else { "dash-hero-line" }
            }>
                {move || hero.with(|hero| hero.at_tip).then(|| Icon::Check.view())}
                <span>{move || line.get()}</span>
            </p>
            {move || note.get().map(|note| view! { <p class="dash-hero-sub muted">{note}</p> })}
            <div class="buttons dash-verdict-actions">
                {move || {
                    actions
                        .get()
                        .into_iter()
                        .map(|action| action_view(dash, action, commands))
                        .collect_view()
                }}
            </div>
            {move || {
                commands
                    .with(|commands| commands.outcome(&state.node().id()).cloned())
                    .map(|text| view! { <p class="error dash-verdict-failure" role="alert">{text}</p> })
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use launcher_types::NodeStats;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// A command's failure is the card's outcome while the card is there; once the Dashboard
    /// went (it is mounted only while shown), it is handed back for the banner, not lost.
    #[test]
    fn a_failure_after_the_card_went_is_handed_back() {
        let id = NodeId::new("zebrad-mainnet").expect("a lowercase slug is a node id");
        let failure = || Some("Could not restart: the node did not stop".to_owned());
        let card = Owner::new();
        let commands = card.with(|| RwSignal::new(NodeCommands::<String>::default()));
        commands.update(|commands| commands.begin(&id));
        assert_eq!(end_command(commands, &id, failure()), None);
        assert_eq!(
            commands
                .with_untracked(|commands| (commands.is_busy(&id), commands.outcome(&id).cloned())),
            (false, failure())
        );
        card.cleanup();
        assert_eq!(end_command(commands, &id, failure()), failure());
        assert_eq!(end_command(commands, &id, None), None);
    }

    #[test]
    fn chip_words_and_classes() {
        assert_eq!(chip_word(Level::Healthy, "At the chain tip"), "Healthy");
        assert_eq!(
            chip_rest(Level::Healthy, "At the chain tip"),
            Some("At the chain tip".into())
        );
        assert_eq!(chip_word(Level::Neutral, "Syncing"), "Syncing");
        assert_eq!(chip_rest(Level::Neutral, "Syncing"), None);
        assert_eq!(chip_word(Level::Attention, "Few peers"), "Attention");
        assert_eq!(
            chip_word(Level::Urgent, "End of support in 2 days"),
            "Attention"
        );
        assert_eq!(chip_word(Level::Problem, "Sync stalled"), "Problem");
        assert_eq!(level_class(Level::Healthy), "dash-level-good");
        assert_eq!(level_class(Level::Neutral), "dash-level-neutral");
        assert_eq!(level_class(Level::Attention), "dash-level-warning");
        assert_eq!(level_class(Level::Urgent), "dash-level-serious");
        assert_eq!(level_class(Level::Problem), "dash-level-critical");
        assert_eq!(level_icon(Level::Healthy), Icon::Check);
        assert_eq!(level_icon(Level::Neutral), Icon::Clock);
        assert_eq!(level_icon(Level::Urgent), Icon::Warning);
        assert_eq!(level_icon(Level::Problem), Icon::Cross);
    }

    #[test]
    fn action_verbs() {
        let zebrad = NodeKind::Zebrad;
        assert_eq!(action_verb(&Action::Start, zebrad), "start zebrad");
        assert_eq!(action_verb(&Action::StartNow, zebrad), "start zebrad");
        assert_eq!(
            action_verb(&Action::StartKillingStale, zebrad),
            "stop the earlier zebrad and start"
        );
        assert_eq!(action_verb(&Action::Install, zebrad), "install the update");
        assert_eq!(
            action_verb(&Action::OpenReleases, zebrad),
            "open the releases page"
        );
    }

    /// Sweep 4 V19: a failed Start or Restart of a Zakura node read "Could not start zebrad: …"
    /// under a verdict that names zakurad.
    #[test]
    fn a_zakura_nodes_action_verbs_name_zakurad() {
        let zakura = NodeKind::Zakura;
        assert_eq!(action_verb(&Action::Start, zakura), "start zakurad");
        assert_eq!(action_verb(&Action::StartNow, zakura), "start zakurad");
        assert_eq!(action_verb(&Action::Restart, zakura), "restart zakurad");
        assert_eq!(
            action_verb(&Action::StartKillingStale, zakura),
            "stop the earlier zakurad and start"
        );
        assert_eq!(action_verb(&Action::Install, zakura), "install the update");
    }

    #[test]
    fn the_hero_reads_this_runs_pace_like_the_verdict() {
        let stats = |secs: u64, height: u64| NodeStats {
            best: None,
            height,
            estimated_height: 3_120_000,
            verification_progress: height as f64 / 3_120_000.0,
            peers: 12,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "7.0.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: at(secs),
        };
        // A run at 96 blocks/min until 60 s, five minutes down, then a run since 355 s at
        // 3,000 blocks/min: the scene of the verdict's rule 17 test.
        let mut history = StatsHistory::default();
        for secs in (5..=60).step_by(5) {
            history.push(&stats(secs, 2_950_000 + (secs - 5) / 5 * 8));
        }
        for secs in (360..=420).step_by(5) {
            history.push(&stats(secs, 2_950_088 + (secs - 360) / 5 * 250));
        }
        let (started, now) = (Some(at(355)), at(420));
        let (rate, eta) = hero_pace(&history, started, now);
        assert_eq!(rate, Some(3000.0));
        assert_eq!(
            eta,
            history.eta_to_tip_from(Some(HERO_RATE_WINDOW), started, now)
        );
        let latest = history.latest().copied();
        let line = sync_summary(latest.as_ref(), rate, eta, None).line;
        assert!(
            line.contains("3,000 blocks/min · about 55 min left"),
            "{line}"
        );
        // Too little of the run for a rate: estimating, not the earlier run's pace.
        assert_eq!(hero_pace(&history, Some(at(400)), now), (None, None));
        // The only height rise of this run is at 365 s; one before the restart is not this
        // run's last block.
        let mut history = StatsHistory::default();
        history.push(&stats(5, 2_950_000));
        history.push(&stats(10, 2_950_008));
        history.push(&stats(360, 2_950_008));
        history.push(&stats(365, 2_950_008));
        assert_eq!(hero_last_block(&history, None, started, at(370)), None);
        assert_eq!(
            hero_last_block(&history, None, started, at(370)),
            last_block_text(&history, None, started, at(370))
        );
    }

    #[test]
    fn stage_words_only_from_this_run() {
        let started = Some(at(100));
        assert_eq!(
            stage_prefix(SyncStage::NearTip, at(200), started),
            Some("Close to the chain tip")
        );
        assert_eq!(
            stage_prefix(SyncStage::WaitingForGenesis, at(100), started),
            Some("Waiting for the genesis block")
        );
        // An older report, or no run start: nothing.
        assert_eq!(stage_prefix(SyncStage::NearTip, at(99), started), None);
        assert_eq!(stage_prefix(SyncStage::NearTip, at(200), None), None);
        // The line says these already, or the verdict does.
        for stage in [
            SyncStage::Syncing,
            SyncStage::AtTip,
            SyncStage::Slow,
            SyncStage::Stalled,
            SyncStage::GenesisStalled,
        ] {
            assert_eq!(stage_prefix(stage, at(200), started), None, "{stage:?}");
        }
    }

    #[test]
    fn hero_lines() {
        assert_eq!(
            hero_line(
                "Waiting for zebrad's RPC…",
                true,
                Some("x"),
                Some("z"),
                Some("y")
            ),
            "Waiting for zebrad's RPC…"
        );
        assert_eq!(
            hero_line(
                "2,952,680 of 3,120,000 blocks · 3,747 blocks/min · about 44 min left",
                false,
                None,
                Some("94.6 %"),
                Some("last block 5 s ago")
            ),
            "94.6 % · 2,952,680 of 3,120,000 blocks · 3,747 blocks/min · about 44 min left · last block 5 s ago"
        );
        assert_eq!(
            hero_line(
                "At the chain tip · height 3,120,012",
                false,
                None,
                None,
                Some("last block 48 s ago")
            ),
            "At the chain tip · height 3,120,012 · last block 48 s ago"
        );
        assert_eq!(
            hero_line(
                "2,952,680 of 3,120,000 blocks · estimating…",
                false,
                Some("Close to the chain tip"),
                Some("99.9 %"),
                None
            ),
            "Close to the chain tip · 99.9 % · 2,952,680 of 3,120,000 blocks · estimating…"
        );
    }

    #[test]
    fn the_facts_line_leaves_out_what_is_unknown() {
        assert_eq!(
            facts_line(
                Some(8),
                Some(Duration::from_secs(2 * 3600 + 14 * 60)),
                Some(245_300_000_000)
            ),
            "8 peers · up 2 h 14 min · chain 245.3 GB"
        );
        // Stopped: only the chain's size.
        assert_eq!(
            facts_line(None, None, Some(245_300_000_000)),
            "chain 245.3 GB"
        );
        assert_eq!(facts_line(Some(1), None, None), "1 peer");
        assert_eq!(facts_line(None, None, None), "");
    }

    #[test]
    fn verification_notes() {
        // The verifier at work: its height, whatever the log said.
        assert_eq!(
            verification_note(Some(2_500_000), Some("14:02")),
            Some("Checkpoints · verified to 2,500,000".into())
        );
        assert_eq!(
            verification_note(None, Some("14:02")),
            Some("Full validation since 14:02".into())
        );
        assert_eq!(verification_note(None, None), None);
    }
}

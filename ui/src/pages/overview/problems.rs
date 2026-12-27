//! The Overview's problems strip (docs/MULTI-NODE.md, "Overview"): each node that is not
//! healthy, with the cause first (a crash loop, a full disk, no peers, a stalled sync), the
//! herd's disagreement and its splits, then the alerts still open (docs/ALERTS.md), each by its
//! node's display name; or one line that all is well. Past alerts sit behind History.

use std::time::{Duration, UNIX_EPOCH};

use launcher_types::{
    NO_PEERS_FOR, Network, NodeId, NodeStats, Phase, Status,
    alerts::{Alert, AlertKind},
    status::StatusDoc,
};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    app::{AppState, Tab},
    components::{outcome_note::OutcomeNote, transient::Transient},
    format::{bytes, local_datetime_short},
    health::{
        CRASH_LOOP, Level,
        resources::{DISK_FULL, DISK_LOW},
    },
    herd_view,
    machine_history::volume_fresh,
    node_state::NodeState,
    node_summary::{Summary, Tone, summarize},
};

/// What is wrong with a node, in a few words, and whether it only wants a look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub text: String,
    pub warning: bool,
}

impl Problem {
    /// The CSS class of its status dot.
    pub fn class(&self) -> &'static str {
        if self.warning {
            "tone-warn"
        } else {
            Tone::Problem.class()
        }
    }
}

/// The free space on a node's volume while it is low: under 2 GB (`full`), or under the
/// verdict's warning threshold for a minute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskFree {
    pub free: u64,
    pub full: bool,
}

/// What the problems strip reads of a node.
pub struct NodeFacts<'a> {
    pub status: &'a Status,
    pub summary: &'a Summary,
    pub stats: Option<&'a NodeStats>,
    /// Its STALLED alert is open (the status document's `stalled`).
    pub stalled: bool,
    pub disk: Option<DiskFree>,
    /// How long it has been in its phase.
    pub in_phase: Duration,
}

/// A node's problem, cause before symptom, as the Dashboard's verdict orders them: a crash
/// loop, a failure, a full disk, a silent RPC, no peers, a stalled sync, then a disk running
/// low. `None` while it is healthy, busy or stopped by choice.
pub fn node_problem(f: &NodeFacts) -> Option<Problem> {
    let problem = |text: String| {
        Some(Problem {
            text,
            warning: false,
        })
    };
    let warning = |text: String| {
        Some(Problem {
            text,
            warning: true,
        })
    };
    if let Phase::Backoff { crashes, .. } = f.status.phase
        && crashes >= CRASH_LOOP
    {
        return problem(format!("Crash loop · {crashes} crashes in a row"));
    }
    if let Some(disk) = f.disk.filter(|disk| disk.full) {
        return problem(format!("Disk almost full · {} free", bytes(disk.free)));
    }
    if f.summary.tone == Tone::Problem {
        return problem(f.summary.text.clone());
    }
    let running = f.status.phase == Phase::Running;
    if running && f.stats.is_some_and(|s| s.peers == 0) && f.in_phase >= NO_PEERS_FOR {
        return problem("No peers".to_owned());
    }
    if f.stalled {
        return problem("Sync stalled".to_owned());
    }
    if let Some(disk) = f.disk {
        return warning(format!("Disk space low · {} free", bytes(disk.free)));
    }
    None
}

/// `node`'s problem, tracked, with its entry in `doc`.
pub fn problem_of(state: AppState, node: NodeState, doc: Option<&StatusDoc>) -> Option<Problem> {
    let (now, woke_at) = (state.now.get(), state.woke_at.get());
    let id = node.id();
    let stalled = doc
        .and_then(|doc| doc.nodes.iter().find(|n| n.id == id))
        .is_some_and(|n| n.stalled);
    let disk = state.machine_history.with(|history| {
        let newest = *history.current_volume_readings(&id).last()?;
        if !volume_fresh(newest, now) {
            return None;
        }
        let full = history.free_episode(&id, DISK_FULL).is_some();
        let low = full || history.free_episode(&id, DISK_LOW).is_some();
        low.then_some(DiskFree {
            free: newest.free_bytes,
            full,
        })
    });
    let in_phase = now
        .duration_since(node.phase_since.get())
        .unwrap_or_default();
    node.status.with(|status| {
        node.stats.with(|stats| {
            let summary = summarize(status, stats.as_ref(), now, woke_at);
            node_problem(&NodeFacts {
                status,
                summary: &summary,
                stats: stats.as_ref(),
                stalled,
                disk,
                in_phase,
            })
        })
    })
}

/// A kind's name in words: its label in the alert's text ("CHAIN SPLIT") in sentence case.
pub fn kind_label(kind: AlertKind) -> &'static str {
    use AlertKind::*;
    match kind {
        ChainSplit => "Chain split",
        SplitResolved => "Split resolved",
        ChainStalled => "Chain stalled",
        ChainResumed => "Chain resumed",
        Stalled => "Stalled",
        Recovered => "Recovered",
        Synced => "Synced",
        SyncTimeout => "Sync timeout",
        EndOfSupport => "End of support",
        Retired => "Retired",
        GaveUp => "Gave up",
        DiskLow => "Disk low",
        DiskOk => "Disk OK",
        VerifyFailed => "Verify failed",
        ZealError => "Zeal error",
        NoOutbound => "No outbound",
        PeersOk => "Peers OK",
        Concentrated => "Concentrated",
        Spread => "Spread",
        Unreachable => "Unreachable",
        Reachable => "Reachable",
        Versions => "Versions",
        Digest => "Digest",
        Test => "Test",
    }
}

/// The alert that closes `kind`, for a kind that stays open until then.
fn closed_by(kind: AlertKind) -> Option<AlertKind> {
    use AlertKind::*;
    Some(match kind {
        ChainSplit => SplitResolved,
        ChainStalled => ChainResumed,
        Stalled => Recovered,
        DiskLow => DiskOk,
        NoOutbound => PeersOk,
        Concentrated => Spread,
        Unreachable => Reachable,
        _ => return None,
    })
}

/// An alert as a row: its time, kind, who it is about by display name, and what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertRow {
    pub at: String,
    pub kind: &'static str,
    /// The node, by `name`; `None` for an alert about no node.
    pub node: Option<(NodeId, String)>,
    pub detail: String,
}

/// `alert`'s text after its kind's label, and after its node's id when it names one.
fn rest(alert: &Alert) -> &str {
    let label = kind_label(alert.kind).to_uppercase();
    let text = alert
        .text
        .strip_prefix(&label)
        .unwrap_or(&alert.text)
        .trim_start();
    let text = match &alert.node {
        Some(id) => text.strip_prefix(id.as_str()).unwrap_or(text),
        None => text,
    };
    text.trim_start_matches(':').trim()
}

/// What an alert is about besides its node: the volume or nodes before the colon of an alert
/// about no node (DISK LOW's), so DISK OK closes the DISK LOW of its volume only.
fn subject(alert: &Alert) -> &str {
    match alert.node {
        Some(_) => "",
        None => rest(alert).split(':').next().unwrap_or(""),
    }
}

/// `text` with every word that is the id of a node `name` knows replaced by its name, so that an
/// alert names nodes as the rest of the page does: the volume's nodes of DISK LOW, the sides of
/// CHAIN SPLIT. A word is a run of letters, digits, `-` and `_`.
fn named_ids(text: &str, name: &impl Fn(&NodeId) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let named = NodeId::new(word.as_str()).and_then(|id| name(&id));
        out.push_str(named.as_deref().unwrap_or(word));
        word.clear();
    };
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// `alert` as a row, its node and any node ids in its text named by `name`, which knows the
/// nodes Zeal has; a node it does not know (removed since) keeps its id.
pub fn alert_row(alert: &Alert, name: impl Fn(&NodeId) -> Option<String>) -> AlertRow {
    let at = UNIX_EPOCH.checked_add(Duration::from_secs(alert.at));
    AlertRow {
        at: local_datetime_short(at.unwrap_or(UNIX_EPOCH)),
        kind: kind_label(alert.kind),
        node: (alert.node.as_ref())
            .map(|id| (id.clone(), name(id).unwrap_or_else(|| id.to_string()))),
        detail: named_ids(rest(alert), &name),
    }
}

/// The alerts about `network` or about none (Zeal, a volume), newest first.
pub fn about(alerts: &[Alert], network: Network) -> Vec<&Alert> {
    let about = |alert: &&Alert| alert.network.is_none_or(|of| of == network);
    alerts.iter().rev().filter(about).collect()
}

/// The alerts of `alerts` (newest first) still open: raised, and not closed since by the alert
/// that closes them for the same node, network and volume. Newest first.
pub fn open(alerts: &[&Alert]) -> Vec<Alert> {
    let mut open: Vec<&Alert> = Vec::new();
    let same = |a: &Alert, b: &Alert, kind| {
        a.kind == kind && a.node == b.node && a.network == b.network && subject(a) == subject(b)
    };
    for alert in alerts.iter().rev() {
        if closed_by(alert.kind).is_some() {
            open.retain(|held| !same(held, alert, alert.kind));
            open.push(alert);
        } else if let Some(raised) = (open.iter())
            .find(|held| closed_by(held.kind) == Some(alert.kind) && same(held, alert, held.kind))
            .map(|held| held.kind)
        {
            open.retain(|held| !same(held, alert, raised));
        }
    }
    open.into_iter().rev().cloned().collect()
}

/// What the live region says of `next`, the herd's announcement, after `previous` and what it
/// said then: nothing until the herd has been seen (the header shows its state), then the new
/// sentence each time the network, the herd's state or its level changes.
pub fn spoken(
    previous: Option<&(Option<herd_view::Announcement>, Option<String>)>,
    next: Option<herd_view::Announcement>,
) -> (Option<herd_view::Announcement>, Option<String>) {
    let said = match previous {
        Some((Some(before), said)) if Some(before) == next.as_ref() => said.clone(),
        Some((Some(_), _)) => next.as_ref().map(|said| said.text.clone()),
        _ => None,
    };
    (next, said)
}

/// The strip: the problems, or that all is well, and the alerts' history.
#[component]
pub fn Problems(doc: RwSignal<Option<StatusDoc>>) -> impl IntoView {
    let state = AppState::get();
    let name = move |id: &NodeId| {
        let node = state
            .nodes
            .with(|nodes| nodes.iter().find(|n| n.id() == *id).copied());
        node.map(|node| node.info.with(|info| info.name.clone()))
    };
    let nodes = Memo::new(move |_| {
        let nodes = state.scoped_nodes();
        doc.with(|doc| {
            (nodes.iter())
                .filter_map(|&node| Some((node, problem_of(state, node, doc.as_ref())?)))
                .collect::<Vec<_>>()
        })
    });
    let herd = move || state.herd_of(state.network.get());
    let herd_problem = move || {
        let herd = herd();
        let (text, tone) = herd_view::sentence(herd.as_ref())?;
        (herd.as_ref()?.level >= Level::Attention).then_some((text, tone))
    };
    let splits = Memo::new(move |_| herd().as_ref().map_or(vec![], herd_view::split_lines));
    let alerts = Memo::new(move |_| {
        let network = state.network.get();
        doc.with(|doc| {
            let alerts = doc.as_ref().map_or(&[][..], |doc| doc.alerts.as_slice());
            let about = about(alerts, network);
            let history: Vec<AlertRow> = about.iter().map(|a| alert_row(a, name)).collect();
            (open(&about), history)
        })
    });
    // An open alert about a node already listed, or a DISK LOW beside a disk listed, adds
    // nothing.
    let open_rows = Memo::new(move |_| {
        let listed = nodes.get();
        let disk = listed.iter().any(|(_, p)| p.text.starts_with("Disk"));
        alerts.with(|(open, _)| {
            (open.iter())
                .filter(|alert| {
                    let about_listed = alert
                        .node
                        .as_ref()
                        .is_some_and(|id| listed.iter().any(|(n, _)| n.id() == *id));
                    !about_listed && !(disk && alert.kind == AlertKind::DiskLow)
                })
                .map(|alert| alert_row(alert, name))
                .collect::<Vec<_>>()
        })
    });
    let healthy = move || {
        nodes.with(Vec::is_empty)
            && herd_problem().is_none()
            && splits.with(Vec::is_empty)
            && open_rows.with(Vec::is_empty)
    };
    let all_well = move || {
        let scoped = state.scoped_nodes();
        let running = (scoped.iter())
            .filter(|n| n.status.with(|s| s.phase == Phase::Running))
            .count();
        match (scoped.len(), running) {
            (1, 1) => "Healthy".to_owned(),
            (n, r) if n == r => format!("All {n} nodes healthy"),
            _ => "No problems".to_owned(),
        }
    };
    let node_item = move |(node, problem): (NodeState, Problem)| {
        let open = move |_| {
            state.selected.set(node);
            state.tab.set(Tab::Dashboard);
        };
        view! {
            <li class="problem">
                <span class=format!("status-dot {}", problem.class()) aria-hidden="true"></span>
                <button type="button" class="link" on:click=open>{move || node.info.with(|i| i.name.clone())}</button>
                <span>{problem.text}</span>
            </li>
        }
    };
    let alert_item = move |row: AlertRow| {
        let who = row.node.map(|(id, name)| {
            let open = move |_| {
                let node = state
                    .nodes
                    .with_untracked(|nodes| nodes.iter().find(|n| n.id() == id).copied());
                if let Some(node) = node {
                    state.selected.set(node);
                    state.tab.set(Tab::Dashboard);
                }
            };
            view! { <button type="button" class="link" on:click=open>{name}</button> }
        });
        view! {
            <li class="alert-row">
                <span class="muted">{row.at}</span>
                <span class="chip">{row.kind}</span>
                {who}
                <span>{row.detail}</span>
            </li>
        }
    };
    view! {
        <section class="card overview-problems" aria-labelledby="overview-problems">
            <h3 id="overview-problems" class="visually-hidden">"Problems"</h3>
            <Show
                when=healthy
                fallback=move || view! {
                    <ul class="problem-list">
                        {move || nodes.get().into_iter().map(node_item).collect_view()}
                        {move || herd_problem().map(|(text, tone)| view! {
                            <li class=format!("problem {}", tone.class())>{text}</li>
                        })}
                        <For each=move || 0..splits.with(Vec::len) key=|i| *i let:i>
                            <SplitLine line=line_at(splits, i) />
                        </For>
                        {move || open_rows.get().into_iter().map(alert_item).collect_view()}
                    </ul>
                }
            >
                <p class="problems-ok"><span class="herd-tone-ok" aria-hidden="true">"✓ "</span>{all_well}</p>
            </Show>
            {move || {
                let rows = alerts.with(|(_, history)| history.clone());
                (!rows.is_empty()).then(|| view! {
                    <details class="alert-history">
                        <summary>{format!("History ({})", rows.len())}</summary>
                        <ul>{rows.into_iter().map(alert_item).collect_view()}</ul>
                    </details>
                })
            }}
        </section>
    }
}

/// Line `i` of `lines`, following its text; empty once it is gone.
fn line_at(lines: Memo<Vec<(String, String)>>, i: usize) -> Signal<(String, String)> {
    Signal::derive(move || lines.with(|lines| lines.get(i).cloned().unwrap_or_default()))
}

/// A split's line, cut, its hashes whole in its title and in what its Copy button copies.
#[component]
fn SplitLine(line: Signal<(String, String)>) -> impl IntoView {
    let copied = Transient::new();
    let copy = move |_| {
        let text = line.with_untracked(|(_, whole)| whole.clone());
        spawn_local(async move {
            copied.report(match crate::clipboard::copy_to_clipboard(&text).await {
                Ok(()) => Ok("Copied".to_owned()),
                Err(error) => Err(format!("Copy failed: {error}")),
            });
        })
    };
    view! {
        <li class="problem herd-tone-problem">
            <span title=move || line.with(|(_, whole)| whole.clone())>{move || line.with(|(cut, _)| cut.clone())}</span>
            <button class="link" type="button" on:click=copy>"Copy"</button>
            <OutcomeNote outcome=copied.signal() />
        </li>
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::{ExitClass, NodeInfo};

    use super::*;

    fn summary(tone: Tone, text: &str) -> Summary {
        Summary {
            tone,
            text: text.into(),
            short: String::new(),
            progress: None,
        }
    }

    fn status(phase: Phase) -> Status {
        Status {
            phase,
            ..Status::default()
        }
    }

    /// Cause before symptom: a crash loop before the restart, a full disk before a failure,
    /// no peers before a stalled sync; a busy or stopped node has none.
    #[test]
    fn a_nodes_problem_names_its_cause_first() {
        let facts = |status: &Status, summary: &Summary, disk, stalled| {
            node_problem(&NodeFacts {
                status,
                summary,
                stats: None,
                stalled,
                disk,
                in_phase: Duration::from_secs(600),
            })
        };
        let looping = status(Phase::Backoff {
            until: UNIX_EPOCH,
            crashes: CRASH_LOOP,
        });
        let restarting = summary(Tone::Problem, "Restarting after a crash");
        let full = DiskFree {
            free: 1_400_000_000,
            full: true,
        };
        assert_eq!(
            facts(&looping, &restarting, Some(full), true).map(|p| p.text),
            Some("Crash loop · 3 crashes in a row".to_owned())
        );
        let failed = status(Phase::Failed {
            class: ExitClass::Crash,
        });
        let crashed = summary(Tone::Problem, "zebrad crashed");
        assert_eq!(
            facts(&failed, &crashed, Some(full), false).map(|p| p.text),
            Some("Disk almost full · 1.4 GB free".to_owned())
        );
        assert_eq!(
            facts(&failed, &crashed, None, false).map(|p| p.text),
            Some("zebrad crashed".to_owned())
        );
        let running = status(Phase::Running);
        let syncing = summary(Tone::Busy, "Syncing 94.5 %");
        assert_eq!(
            facts(&running, &syncing, None, true),
            Some(Problem {
                text: "Sync stalled".into(),
                warning: false
            })
        );
        let low = DiskFree {
            free: 12_000_000_000,
            full: false,
        };
        assert_eq!(
            facts(&running, &syncing, Some(low), false).map(|p| p.warning),
            Some(true)
        );
        assert_eq!(facts(&running, &syncing, None, false), None);
        let stopped = summary(Tone::Idle, "Stopped");
        assert_eq!(facts(&status(Phase::Stopped), &stopped, None, false), None);
    }

    /// The mock's alerts: about the network shown and about none, newest first; RECOVERED
    /// closes STALLED, so only UNREACHABLE and DISK LOW stay open; a row names its node by its
    /// display name and keeps what follows the kind and the id.
    #[test]
    fn open_alerts_are_those_not_closed_since() {
        let info = |id: &str, network| NodeInfo {
            id: NodeId::new(id).expect("a valid slug"),
            name: format!("Name of {id}"),
            network,
            ..crate::node_state::placeholder()
        };
        let nodes = [
            info("zebrad-mainnet", Network::Mainnet),
            info("zakura-mainnet", Network::Mainnet),
            info("zebrad-testnet", Network::Testnet),
            info("zakura-testnet", Network::Testnet),
        ];
        let now = UNIX_EPOCH + Duration::from_secs(1_765_000_000);
        let mut doc = crate::mock::nodes::status_doc(&nodes, now);
        let disk = Alert {
            kind: AlertKind::DiskLow,
            network: None,
            node: None,
            text: "DISK LOW zebrad-testnet, zakura-testnet: 4 GB free of 500 GB".into(),
            ..doc.alerts[0].clone()
        };
        doc.alerts.push(disk);
        let name =
            |id: &NodeId| (nodes.iter().any(|n| n.id == *id)).then(|| format!("Name of {id}"));
        let kinds = |alerts: &[Alert]| alerts.iter().map(|a| a.kind).collect::<Vec<_>>();

        let mainnet = about(&doc.alerts, Network::Mainnet);
        assert_eq!(mainnet.len(), 3);
        assert_eq!(kinds(&open(&mainnet)), [AlertKind::DiskLow]);
        let testnet = about(&doc.alerts, Network::Testnet);
        assert_eq!(
            kinds(&open(&testnet)),
            [
                AlertKind::DiskLow,
                AlertKind::Unreachable,
                AlertKind::Unreachable
            ]
        );

        let stalled = alert_row(mainnet[2], name);
        assert_eq!(
            stalled,
            AlertRow {
                at: local_datetime_short(now - Duration::from_secs(7_200)),
                kind: "Stalled",
                node: Some((nodes[0].id.clone(), "Name of zebrad-mainnet".into())),
                detail: "no progress for 30m (running, block 3,160,000, 0 automatic restarts)"
                    .into(),
            }
        );
        assert_eq!(alert_row(mainnet[1], name).detail, "(block 3,160,000)");
        assert_eq!(
            alert_row(mainnet[0], name).detail,
            "Name of zebrad-testnet, Name of zakura-testnet: 4 GB free of 500 GB"
        );

        // DISK OK closes the DISK LOW of its volume.
        let ok = Alert {
            kind: AlertKind::DiskOk,
            text: "DISK OK zebrad-testnet, zakura-testnet: 90 GB free of 500 GB".into(),
            ..doc.alerts.last().unwrap().clone()
        };
        doc.alerts.push(ok);
        assert!(open(&about(&doc.alerts, Network::Mainnet)).is_empty());
    }

    /// The live region says nothing at first, nor when the herd's first view arrives (the
    /// header shows it), and the new sentence once the herd's state changes, which it keeps
    /// until the next change.
    #[test]
    fn the_live_region_speaks_only_of_a_change() {
        use launcher_types::herd::{HerdState, HerdView};
        let view = |state, level| HerdView {
            state,
            level,
            headline: format!("{state:?}"),
            ..HerdView::off(Network::Mainnet, UNIX_EPOCH)
        };
        let agreed = view(HerdState::Agreed, Level::Healthy);
        let unseen = spoken(None, None);
        let first = spoken(Some(&unseen), herd_view::announcement(None, Some(&agreed)));
        assert_eq!(first.1, None, "the herd's first view is no change");
        let same = spoken(
            Some(&first),
            herd_view::announcement(first.0.as_ref(), Some(&agreed)),
        );
        assert_eq!(same.1, None);
        let split = view(HerdState::Split, Level::Problem);
        let changed = spoken(
            Some(&same),
            herd_view::announcement(same.0.as_ref(), Some(&split)),
        );
        assert_eq!(changed.1.as_deref(), Some("Split"));
        let kept = spoken(
            Some(&changed),
            herd_view::announcement(changed.0.as_ref(), Some(&split)),
        );
        assert_eq!(kept.1.as_deref(), Some("Split"));
    }

    /// S11 review: a new tip changes a split line's text, which rebuilt the line and threw away
    /// its "Copied" note, a held "Copy failed" and an open tooltip. The lines are keyed by
    /// place now, and each follows its text; one that is gone reads empty.
    #[test]
    fn a_split_line_follows_its_text_in_place() {
        Owner::new().with(|| {
            let split = |tip: &str| (format!("A (tip {tip}) and B"), format!("whole {tip}"));
            let lines = RwSignal::new(vec![split("1")]);
            let line = line_at(Memo::new(move |_| lines.get()), 0);
            assert_eq!(line.get_untracked(), split("1"));
            lines.set(vec![split("2")]);
            assert_eq!(line.get_untracked(), split("2"));
            lines.set(vec![]);
            assert_eq!(line.get_untracked(), Default::default());
        });
    }

    /// Step 10: an alert names every node it mentions by its display name, as the herd's split
    /// lines do, and leaves other words and unknown ids alone.
    #[test]
    fn an_alert_names_every_node_it_mentions() {
        let name = |id: &NodeId| match id.as_str() {
            "zakura-a" => Some("Zakura · Mainnet".to_owned()),
            "zebrad-b" => Some("Zebra · Mainnet".to_owned()),
            _ => None,
        };
        assert_eq!(
            named_ids(
                "Mainnet: zakura-a (tip 3,551,204 1a2b3c4d) vs zebrad-b, gone-node (tip 7): \
                 first divergent block 9: zakura-a=ab",
                &name
            ),
            "Mainnet: Zakura · Mainnet (tip 3,551,204 1a2b3c4d) vs Zebra · Mainnet, gone-node \
             (tip 7): first divergent block 9: Zakura · Mainnet=ab"
        );
    }
}

//! The tray icon: Show, Start and Stop, Quit, and a tooltip with what the
//! nodes are doing. With one node they name its program ("Start zebrad",
//! "Zeal: zebrad running", or zakurad for a Zakura node); with several, Start
//! all and Stop all act on every node and the tooltip counts them ("Zeal: 2
//! running, 1 stopped").
//! A node that a zebrad from an earlier Zeal run still holds is blocked: the
//! tooltip counts it on its own, and Start all leaves it.
//! Submenus per node come later.
//!
//! Platform notes: on Linux the icon goes through libayatana-appindicator,
//! which delivers no click events (only the menu works) and ignores the
//! tooltip; GNOME shows nothing without an AppIndicator extension. When the
//! library is missing the tray cannot be created at all, which
//! [`AppState::tray_ready`] records so closing the window quits instead of
//! hiding it. Closing quits too without a session D-Bus (WSL without
//! systemd): the icon is created, but no desktop may draw it, and a second
//! launch cannot reach this Zeal to show the window.

use std::{panic::AssertUnwindSafe, sync::atomic::Ordering};

use launcher_core::{
    firstrun::start_allowed, instance, panics::catch_expected, registry::NodeSummary,
};
use launcher_types::{NodeKind, Phase};
use tauri::{
    AppHandle, Wry,
    menu::{Menu, MenuEvent, MenuItem},
    tray::{TrayIcon, TrayIconBuilder},
};
use tokio::sync::watch;

use crate::app_state::AppState;

const SHOW: &str = "show";
const START: &str = "start";
const STOP: &str = "stop";
const QUIT: &str = "quit";

/// Creates the tray icon and keeps its tooltip and menu in step with the
/// supervisor. Failure is logged, not fatal.
pub fn install(app: &AppHandle, state: &AppState) {
    let summaries = state.registry.watch_summaries();
    let kind = one_kind(&summaries.borrow());
    // libappindicator panics instead of failing when its library is missing.
    match catch_expected(AssertUnwindSafe(|| build(app, kind))) {
        Ok(Ok((tray, items))) => {
            // A Linux desktop may draw no icon, and then only a second launch
            // shows a hidden window, which needs a session D-Bus.
            let ready = state.tray_ready.clone();
            tauri::async_runtime::spawn(async move {
                if instance::relaunch_reaches_this_zeal().await {
                    ready.store(true, Ordering::SeqCst);
                } else {
                    tracing::warn!(
                        "a second launch cannot show a hidden window, and the tray icon may not be drawn; closing the window quits"
                    );
                }
            });
            tauri::async_runtime::spawn(follow_nodes(
                tray,
                items,
                summaries,
                state.settings.watch(),
            ));
        }
        Ok(Err(err)) => {
            tracing::warn!(%err, "could not create the tray icon; closing the window quits")
        }
        Err(panic) => tracing::warn!(
            %panic,
            "could not create the tray icon (is libayatana-appindicator3 installed?); closing the window quits"
        ),
    }
}

/// The menu items whose state follows the nodes' phases.
#[derive(Clone)]
struct Items {
    start: MenuItem<Wry>,
    stop: MenuItem<Wry>,
}

/// Builds the icon as one stopped node of `kind` shows it, until [`follow_nodes`] updates it.
fn build(app: &AppHandle, kind: NodeKind) -> tauri::Result<(TrayIcon, Items)> {
    let (start_text, stop_text) = menu_text(1, kind);
    let show = MenuItem::with_id(app, SHOW, "Show Zeal", true, None::<&str>)?;
    let start = MenuItem::with_id(app, START, start_text, true, None::<&str>)?;
    let stop = MenuItem::with_id(app, STOP, stop_text, false, None::<&str>)?;
    let quit = MenuItem::with_id(app, QUIT, "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &start, &stop, &quit])?;
    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip(tooltip(&[Phase::Stopped], 0, kind))
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(on_menu_event);
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    let tray = builder.build(app)?;
    Ok((tray, Items { start, stop }))
}

fn on_menu_event(app: &AppHandle, event: MenuEvent) {
    match event.id.as_ref() {
        SHOW => crate::show_main_window(app),
        // Every node that is stopped or failed starts, unless it is blocked
        // ([`is_blocked`]): its start would be refused again. The others are
        // left.
        START => {
            if let Some(state) = crate::try_state(app) {
                for node in state.registry.nodes().iter() {
                    let status = node.supervisor.status();
                    if shown_phase(&status.phase, status.downloading.is_some()).is_settled()
                        && status.stale.is_none()
                    {
                        tauri::async_runtime::spawn(crate::start_in_background(
                            state.clone(),
                            node.clone(),
                        ));
                    }
                }
            }
        }
        STOP => {
            if let Some(state) = crate::try_state(app) {
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = state.registry.stop_all().await {
                        tracing::warn!(%err, "could not stop the nodes from the tray");
                    }
                });
            }
        }
        // Runs the exit flow in `exit.rs`: stop zebrad, then exit.
        QUIT => app.exit(0),
        _ => {}
    }
}

/// Updates the tooltip and the Start/Stop items on every change of a node's
/// phase, of the node list or of the settings, until the registry or the
/// settings store ends. Start stays disabled until the first run is done.
async fn follow_nodes(
    tray: TrayIcon,
    items: Items,
    mut summaries: watch::Receiver<Vec<NodeSummary>>,
    mut settings: watch::Receiver<launcher_types::Settings>,
) {
    loop {
        // The phases of the nodes Start and Stop act on, how many others are
        // blocked, and the kind whose program the texts for one node name.
        let (mut phases, mut blocked) = (Vec::new(), 0);
        let kind = {
            let summaries = summaries.borrow_and_update();
            for summary in summaries.iter() {
                if is_blocked(&summary.phase, summary.downloading, summary.stale) {
                    blocked += 1;
                } else {
                    phases.push(shown_phase(&summary.phase, summary.downloading));
                }
            }
            one_kind(&summaries)
        };
        let may_start = start_allowed(&settings.borrow_and_update()).is_ok();
        let text = tooltip(&phases, blocked, kind);
        let (start, stop) = menu_state(&phases, may_start);
        let (start_text, stop_text) = menu_text(phases.len() + blocked, kind);
        // Queued for the main thread, not waited for: during the exit flow it sits in
        // `block_on(shutdown)`, and a setter called here would wait for it, holding this
        // Tokio worker (on one CPU, the only one) until the shutdown it blocks ends. On the
        // main thread the setters run at once.
        let (shown, shown_items) = (tray.clone(), items.clone());
        let queued = tray.app_handle().run_on_main_thread(move || {
            if let Err(err) = shown.set_tooltip(Some(text)) {
                tracing::debug!(%err, "could not update the tray tooltip");
            }
            let _ = shown_items.start.set_enabled(start);
            let _ = shown_items.stop.set_enabled(stop);
            let _ = shown_items.start.set_text(start_text);
            let _ = shown_items.stop.set_text(stop_text);
        });
        if let Err(err) = queued {
            tracing::debug!(%err, "could not update the tray");
        }
        let changed = tokio::select! {
            changed = summaries.changed() => changed,
            changed = settings.changed() => changed,
        };
        if changed.is_err() {
            return;
        }
    }
}

/// The kind whose program the tray's texts for one node name: that node's.
/// Texts for several nodes name none.
fn one_kind(summaries: &[NodeSummary]) -> NodeKind {
    summaries
        .first()
        .map_or(NodeKind::Zebrad, |summary| summary.info.kind)
}

/// The phase a node shows in the tray: a settled one is starting while a
/// start downloads its release ([`NodeSummary::downloading`]), so Stop ends
/// that start and Start does not send another.
pub fn shown_phase(phase: &Phase, downloading: bool) -> Phase {
    if downloading && phase.is_settled() {
        Phase::Starting
    } else {
        phase.clone()
    }
}

/// Whether a node is blocked: settled ([`shown_phase`]) while a zebrad from
/// an earlier launcher run still holds it ([`NodeSummary::stale`]), so its
/// starts are refused until that zebrad exits. Start all leaves it.
pub fn is_blocked(phase: &Phase, downloading: bool, stale: bool) -> bool {
    stale && shown_phase(phase, downloading).is_settled()
}

/// The tooltip for the nodes' `phases` and `blocked` more nodes
/// ([`is_blocked`]): one node's state in words, naming the program of its
/// `kind`, or how many nodes run (or will, [`Phase::is_active`]), how many do
/// not, and how many are blocked.
pub fn tooltip(phases: &[Phase], blocked: usize, kind: NodeKind) -> String {
    let program = kind.program();
    let phase = match (phases, blocked) {
        ([], 1) => return format!("Zeal: an earlier {program} is still running"),
        ([phase], 0) => phase,
        _ => {
            let running = phases.iter().filter(|phase| phase.is_active()).count();
            let stopped = phases.len() - running;
            let mut text = format!("Zeal: {running} running, {stopped} stopped");
            if blocked > 0 {
                text.push_str(&format!(", {blocked} blocked by an earlier run"));
            }
            return text;
        }
    };
    let what = match phase {
        Phase::Stopped => "stopped",
        Phase::Starting => "starting",
        Phase::Running => "running",
        Phase::Stopping => "stopping",
        Phase::Backoff { .. } => "crashed, restarting soon",
        Phase::Failed { .. } => "failed, needs attention",
    };
    format!("Zeal: {program} {what}")
}

/// Whether Start and Stop are enabled for the `phases` of the nodes they act
/// on, which leave out the blocked ones ([`is_blocked`]): Start while a node
/// is settled, and only when `may_start` ([`start_allowed`]); Stop while one
/// is active. With one node, neither while it is stopping or blocked.
pub fn menu_state(phases: &[Phase], may_start: bool) -> (bool, bool) {
    (
        may_start && phases.iter().any(Phase::is_settled),
        phases.iter().any(Phase::is_active),
    )
}

/// The Start and Stop items' words for `count` nodes: one names the program
/// of its `kind`.
pub fn menu_text(count: usize, kind: NodeKind) -> (String, String) {
    if count == 1 {
        let program = kind.program();
        (format!("Start {program}"), format!("Stop {program}"))
    } else {
        ("Start all".to_owned(), "Stop all".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::ExitClass;

    use super::*;

    #[test]
    fn one_node_reads_as_it_always_has() {
        let failed = Phase::Failed {
            class: ExitClass::ConfigError,
        };
        assert_eq!(menu_state(&[Phase::Stopped], true), (true, false));
        assert_eq!(menu_state(&[Phase::Stopped], false), (false, false));
        assert_eq!(
            menu_state(std::slice::from_ref(&failed), true),
            (true, false)
        );
        assert_eq!(menu_state(&[Phase::Running], true), (false, true));
        assert_eq!(menu_state(&[Phase::Starting], true), (false, true));
        assert_eq!(menu_state(&[Phase::Stopping], true), (false, false));
        assert_eq!(
            tooltip(&[Phase::Running], 0, NodeKind::Zebrad),
            "Zeal: zebrad running"
        );
        assert_eq!(
            menu_text(1, NodeKind::Zebrad),
            ("Start zebrad".to_owned(), "Stop zebrad".to_owned())
        );
    }

    #[test]
    fn several_nodes_are_counted_and_started_or_stopped_together() {
        let backoff = Phase::Backoff {
            until: std::time::SystemTime::UNIX_EPOCH,
            crashes: 1,
        };
        let phases = [Phase::Running, backoff, Phase::Stopped];
        assert_eq!(
            tooltip(&phases, 0, NodeKind::Zebrad),
            "Zeal: 2 running, 1 stopped"
        );
        assert_eq!(
            tooltip(&[Phase::Stopped, Phase::Stopped], 0, NodeKind::Zebrad),
            "Zeal: 0 running, 2 stopped"
        );
        // Start all while one is stopped, Stop all while one runs.
        assert_eq!(menu_state(&phases, true), (true, true));
        assert_eq!(menu_state(&phases, false), (false, true));
        assert_eq!(
            menu_state(&[Phase::Running, Phase::Running], true),
            (false, true)
        );
        assert_eq!(
            menu_text(3, NodeKind::Zebrad),
            ("Start all".to_owned(), "Stop all".to_owned())
        );
    }

    /// Sweep 2 T14: a start that downloads its release left its node stopped
    /// (or failed) in the tray, which offered Start, not the Stop that ends
    /// the start.
    #[test]
    fn a_start_that_downloads_its_release_is_starting() {
        let failed = Phase::Failed {
            class: ExitClass::Crash,
        };
        for phase in [Phase::Stopped, failed] {
            let shown = shown_phase(&phase, true);
            assert_eq!(
                menu_state(std::slice::from_ref(&shown), true),
                (false, true)
            );
            assert_eq!(
                tooltip(&[shown], 0, NodeKind::Zebrad),
                "Zeal: zebrad starting"
            );
            assert_eq!(shown_phase(&phase, false), phase);
        }
        // A restart downloads before it stops its node, which still runs.
        assert_eq!(shown_phase(&Phase::Running, true), Phase::Running);
    }

    /// Sweep 4 V1: a start refused because a zebrad from an earlier launcher
    /// run still holds the node leaves it stopped. The tray counted it as
    /// stopped and kept Start all on, whose start of it was refused again,
    /// with nothing but a log line to say so.
    #[test]
    fn a_node_an_earlier_zebrad_holds_is_blocked_not_stopped() {
        let failed = Phase::Failed {
            class: ExitClass::DbLocked,
        };
        for phase in [Phase::Stopped, failed] {
            assert!(is_blocked(&phase, false, true), "{phase:?}");
            assert!(!is_blocked(&phase, false, false), "{phase:?}");
            // A start that downloads its release is under way: Stop ends it.
            assert!(!is_blocked(&phase, true, true), "{phase:?}");
        }
        assert!(!is_blocked(&Phase::Running, false, true));
        // One node: the tooltip says why, and Start is off.
        assert_eq!(
            tooltip(&[], 1, NodeKind::Zebrad),
            "Zeal: an earlier zebrad is still running"
        );
        assert_eq!(menu_state(&[], true), (false, false));
        // Several: the blocked ones are counted on their own, and Start all
        // is on only for another node it can start.
        assert_eq!(
            tooltip(&[Phase::Running, Phase::Stopped], 2, NodeKind::Zebrad),
            "Zeal: 1 running, 1 stopped, 2 blocked by an earlier run"
        );
        assert_eq!(
            tooltip(&[Phase::Running], 1, NodeKind::Zebrad),
            "Zeal: 1 running, 0 stopped, 1 blocked by an earlier run"
        );
    }

    /// Sweep 4 V19: with one node left, a Zakura one, the tray offered
    /// "Start zebrad" and "Stop zebrad", and its tooltip read "Zeal: zebrad
    /// running", while the window named its program zakurad.
    #[test]
    fn one_zakura_node_is_named_zakurad() {
        let zakura = NodeKind::Zakura;
        assert_eq!(
            menu_text(1, zakura),
            ("Start zakurad".to_owned(), "Stop zakurad".to_owned())
        );
        assert_eq!(
            tooltip(&[Phase::Running], 0, zakura),
            "Zeal: zakurad running"
        );
        let failed = Phase::Failed {
            class: ExitClass::Crash,
        };
        assert_eq!(
            tooltip(&[failed], 0, zakura),
            "Zeal: zakurad failed, needs attention"
        );
        assert_eq!(
            tooltip(&[], 1, zakura),
            "Zeal: an earlier zakurad is still running"
        );
        // Several nodes name no program.
        assert_eq!(
            menu_text(2, zakura),
            ("Start all".to_owned(), "Stop all".to_owned())
        );
        assert_eq!(
            tooltip(&[Phase::Running, Phase::Stopped], 0, zakura),
            "Zeal: 1 running, 1 stopped"
        );
    }
}

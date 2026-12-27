//! `top`'s keys, as pure functions of the screen's state: the tests drive them without a
//! terminal.

use launcher_types::{Network, NodeId, status::StatusDoc, web::Role};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::{source::Ask, view::clean};

/// What `top` says to the local source on `s`, `x` or `R`.
pub const READ_ONLY: &str = "read-only: connect with --url and an admin token to start or stop";
/// What `top` says to a viewer, already over `--url`, on `s`, `x` or `R`.
pub const VIEWER: &str = "read-only: a viewer token cannot start or stop nodes";

/// What the screen shows and where its selection is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The network chosen with `n`; `None` shows the document's first.
    pub network: Option<Network>,
    /// The selected row among the network's nodes.
    pub selected: usize,
    /// A line for the problems strip, such as why `headless.toml` was not read.
    pub message: Option<String>,
    /// The table, a node's detail, or a question over either.
    pub mode: Mode,
    /// What the last key did not do, for the footer until the next key.
    pub note: Option<String>,
}

/// The table, or the detail of the node with this id (Enter), or whether to run an action on a
/// node, over the mode it goes back to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Table,
    Detail(NodeId),
    Confirm(Action, NodeId, Box<Mode>),
}

impl Mode {
    /// The mode shown under a question.
    pub fn under(&self) -> &Mode {
        match self {
            Mode::Confirm(_, _, back) => back.under(),
            mode => mode,
        }
    }
}

/// What an admin can do to a node: `s`, `x` and `R`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Start,
    Stop,
    Restart,
}

impl Action {
    /// The website's command for it.
    pub fn command(self) -> &'static str {
        match self {
            Action::Start => "start_node",
            Action::Stop => "stop_node",
            Action::Restart => "restart_node",
        }
    }

    /// The question's verb.
    pub fn verb(self) -> &'static str {
        match self {
            Action::Start => "Start",
            Action::Stop => "Stop",
            Action::Restart => "Restart",
        }
    }

    /// Why a node in `state` cannot take it; `None` when it can.
    pub fn refused(self, state: &str) -> Option<String> {
        let down = state == "stopped" || state.starts_with("failed");
        let up = matches!(state, "starting" | "running" | "backoff");
        Some(match self {
            Action::Start if down => return None,
            Action::Stop if up => return None,
            Action::Restart if state == "running" => return None,
            Action::Start if up => "already running".into(),
            Action::Stop if down => "already stopped".into(),
            _ if state == "stopping" => "it is stopping".into(),
            _ => format!("only a running node restarts; it is {}", clean(state)),
        })
    }
}

/// What a key asks the loop to do besides changing the state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Quit,
    Ask(Ask),
}

/// The networks `n` goes through: the document's, in its order.
pub fn networks(doc: Option<&StatusDoc>) -> Vec<Network> {
    doc.map_or_else(Vec::new, |doc| {
        doc.networks.iter().map(|net| net.network).collect()
    })
}

/// The network shown: the one chosen while the document has it, else the first that has a node.
pub fn shown(state: &State, doc: &StatusDoc) -> Option<Network> {
    let has_node = |net: &Network| doc.nodes.iter().any(|node| node.network == *net);
    let all = networks(Some(doc));
    state
        .network
        .filter(|net| all.contains(net))
        .or_else(|| all.into_iter().find(has_node))
}

/// Goes back to the table when the detail's node has left the document, and says to stop
/// following it.
pub fn settle(state: &mut State, doc: Option<&StatusDoc>) -> Option<Ask> {
    let (Mode::Detail(id), Some(doc)) = (&state.mode, doc) else {
        return None;
    };
    if doc.nodes.iter().any(|node| &node.id == id) {
        return None;
    }
    state.mode = Mode::Table;
    Some(Ask::Focus(None))
}

/// Applies `key` to `state`, with `nodes` the shown network's rows and their states, `networks`
/// the document's ([`networks`]), and `role` the session's (`None` for the local source).
pub fn on_key(
    state: &mut State,
    key: KeyEvent,
    nodes: &[(NodeId, &str)],
    networks: &[Network],
    role: Option<Role>,
) -> Option<Effect> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    state.note = None;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if let Mode::Confirm(action, id, back) = &state.mode {
        let (action, id) = (*action, id.clone());
        state.mode = (**back).clone();
        return match key.code {
            KeyCode::Char('c') if ctrl => Some(Effect::Quit),
            KeyCode::Char('y') => Some(Effect::Ask(Ask::Act(action, id))),
            _ => {
                state.note = Some("cancelled".into());
                None
            }
        };
    }
    let detail = matches!(state.mode, Mode::Detail(_));
    let action = match key.code {
        KeyCode::Char('s') => Some(Action::Start),
        KeyCode::Char('x') => Some(Action::Stop),
        KeyCode::Char('R') => Some(Action::Restart),
        _ => None,
    };
    if let Some(action) = action {
        ask(state, action, nodes, role);
        return None;
    }
    match key.code {
        KeyCode::Char('c') if ctrl => return Some(Effect::Quit),
        KeyCode::Char('q') => return Some(Effect::Quit),
        KeyCode::Esc | KeyCode::Enter | KeyCode::Backspace if detail => {
            state.mode = Mode::Table;
            return Some(Effect::Ask(Ask::Focus(None)));
        }
        KeyCode::Char('r') => return Some(Effect::Ask(Ask::Refresh)),
        // The detail has no other keys.
        _ if detail => return None,
        KeyCode::Esc => return Some(Effect::Quit),
        KeyCode::Enter => {
            let id = nodes.get(state.selected)?.0.clone();
            state.mode = Mode::Detail(id.clone());
            return Some(Effect::Ask(Ask::Focus(Some(id))));
        }
        KeyCode::Up | KeyCode::Char('k') => state.selected = state.selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            state.selected = (state.selected + 1).min(nodes.len().saturating_sub(1));
        }
        KeyCode::Char('n') if !networks.is_empty() => {
            // No choice yet shows the first ([`shown`]).
            let at = state
                .network
                .and_then(|net| networks.iter().position(|n| *n == net));
            state.network = Some(networks[(at.unwrap_or(0) + 1) % networks.len()]);
            state.selected = 0;
        }
        _ => {}
    }
    state.selected = state.selected.min(nodes.len().saturating_sub(1));
    None
}

/// Asks whether to run `action` on the detail's node or the selected one, when the session is an
/// admin's and the node's state allows it; else says why not.
fn ask(state: &mut State, action: Action, nodes: &[(NodeId, &str)], role: Option<Role>) {
    let refused = match role {
        Some(Role::Admin) => None,
        Some(Role::Viewer) => Some(VIEWER),
        None => Some(READ_ONLY),
    };
    if let Some(note) = refused {
        state.note = Some(note.into());
        return;
    }
    let node = match &state.mode {
        Mode::Detail(id) => nodes.iter().find(|(of, _)| of == id),
        _ => nodes.get(state.selected),
    };
    let Some((id, now)) = node else {
        return;
    };
    match action.refused(now) {
        Some(why) => state.note = Some(why),
        None => {
            let back = Box::new(std::mem::take(&mut state.mode));
            state.mode = Mode::Confirm(action, id.clone(), back);
        }
    }
}

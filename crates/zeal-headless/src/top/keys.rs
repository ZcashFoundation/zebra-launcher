//! `top`'s keys, as pure functions of the screen's state: the tests drive them without a
//! terminal.

use launcher_types::{Network, NodeId, status::StatusDoc};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::source::Ask;

/// What the screen shows and where its selection is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The network chosen with `n`; `None` shows the document's first.
    pub network: Option<Network>,
    /// The selected row among the network's nodes.
    pub selected: usize,
    /// A line for the problems strip, such as why `headless.toml` was not read.
    pub message: Option<String>,
    /// The table, or a node's detail.
    pub mode: Mode,
}

/// The table, or the detail of the node with this id (Enter).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Table,
    Detail(NodeId),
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

/// Applies `key` to `state`, with `nodes` the shown network's rows and `networks` the
/// document's ([`networks`]).
pub fn on_key(
    state: &mut State,
    key: KeyEvent,
    nodes: &[NodeId],
    networks: &[Network],
) -> Option<Effect> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let detail = matches!(state.mode, Mode::Detail(_));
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
            let id = nodes.get(state.selected)?.clone();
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

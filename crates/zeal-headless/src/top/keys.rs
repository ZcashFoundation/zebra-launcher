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
    match key.code {
        KeyCode::Char('c') if ctrl => return Some(Effect::Quit),
        KeyCode::Char('q') | KeyCode::Esc => return Some(Effect::Quit),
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
        KeyCode::Char('r') => return Some(Effect::Ask(Ask::Refresh)),
        _ => {}
    }
    state.selected = state.selected.min(nodes.len().saturating_sub(1));
    None
}

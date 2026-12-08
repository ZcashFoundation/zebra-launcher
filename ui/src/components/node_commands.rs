//! What a component keeps about the commands it sent to the nodes: which node has one under
//! way and how each node's last one ended. The pages stay mounted while the user picks another
//! node, so this state is kept per node: a restart of one node must not disable another's
//! buttons, and one node's failure must not show under another's name.

use std::collections::{HashMap, HashSet};

use launcher_types::NodeId;

/// The commands under way and the last outcome of each node, `T` being what is shown (a
/// failure's sentence, or a result).
#[derive(Clone, Debug)]
pub struct NodeCommands<T> {
    busy: HashSet<NodeId>,
    outcomes: HashMap<NodeId, T>,
}

impl<T> Default for NodeCommands<T> {
    fn default() -> Self {
        Self {
            busy: HashSet::new(),
            outcomes: HashMap::new(),
        }
    }
}

impl<T> NodeCommands<T> {
    /// A command for `node` begins: the node is busy and its last outcome goes.
    pub fn begin(&mut self, node: &NodeId) {
        self.busy.insert(node.clone());
        self.outcomes.remove(node);
    }

    /// `node`'s command ended, with `outcome` to show (`None`: nothing to show).
    pub fn end(&mut self, node: &NodeId, outcome: Option<T>) {
        self.busy.remove(node);
        match outcome {
            Some(outcome) => self.outcomes.insert(node.clone(), outcome),
            None => self.outcomes.remove(node),
        };
    }

    /// Shows `outcome` for `node` until its next command, without a command under way.
    pub fn hold(&mut self, node: &NodeId, outcome: T) {
        self.outcomes.insert(node.clone(), outcome);
    }

    /// Forgets `node`'s last outcome.
    pub fn clear(&mut self, node: &NodeId) {
        self.outcomes.remove(node);
    }

    /// Whether a command for `node` is under way.
    pub fn is_busy(&self, node: &NodeId) -> bool {
        self.busy.contains(node)
    }

    /// How `node`'s last command ended, while it is to be shown.
    pub fn outcome(&self, node: &NodeId) -> Option<&T> {
        self.outcomes.get(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_nodes_command_neither_blocks_nor_labels_another() {
        let a = NodeId::new("zebrad-mainnet").unwrap();
        let b = NodeId::new("zebrad-testnet").unwrap();
        let mut commands = NodeCommands::<String>::default();
        // Restarting A: B is free.
        commands.begin(&a);
        assert!(commands.is_busy(&a));
        assert!(!commands.is_busy(&b));
        // B can run its own command meanwhile.
        commands.begin(&b);
        commands.end(&b, None);
        assert!(
            commands.is_busy(&a),
            "B's command ending leaves A's under way"
        );
        assert!(!commands.is_busy(&b));
        // A's restart failed: the failure is A's, not B's.
        commands.end(&a, Some("Could not restart zebrad: boom".to_owned()));
        assert!(!commands.is_busy(&a));
        assert_eq!(
            commands.outcome(&a).map(String::as_str),
            Some("Could not restart zebrad: boom")
        );
        assert_eq!(commands.outcome(&b), None);
        // A command on B leaves A's failure; A's next command clears it.
        commands.begin(&b);
        commands.end(&b, Some("Could not stop zebrad: no".to_owned()));
        assert_eq!(
            commands.outcome(&a).map(String::as_str),
            Some("Could not restart zebrad: boom")
        );
        commands.begin(&a);
        assert_eq!(commands.outcome(&a), None);
        assert_eq!(
            commands.outcome(&b).map(String::as_str),
            Some("Could not stop zebrad: no")
        );
        // A held outcome and a cleared one stay with their node too.
        commands.hold(&a, "Could not copy the summary".to_owned());
        commands.clear(&b);
        assert_eq!(
            commands.outcome(&a).map(String::as_str),
            Some("Could not copy the summary")
        );
        assert_eq!(commands.outcome(&b), None);
    }
}

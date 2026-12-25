//! The semaphores that keep zebrad starts, node-data changes and writes of
//! `zebrad.toml` apart. No locks: a permit is a slot in a semaphore.

use std::sync::Arc;

use launcher_types::Status;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// The permits in [`NodeGates::data_gate`]: how many starts may run at once.
const DATA_GATE_PERMITS: u32 = 64;

/// The gates of one zebrad. Cheap to clone.
#[derive(Clone, Debug)]
pub struct NodeGates {
    /// One permit: held while `zebrad.toml` is being written, so a config
    /// apply and a settings change never interleave.
    ///
    /// The rule: only `apply_config` holds it for long (across a zebrad
    /// restart: a release saved since it started downloaded first, which its status names,
    /// then its stop, then up to 30 s for its start). Every other writer takes it with
    /// [`NodeGates::try_config_permit`] and fails fast with "try again"
    /// instead of waiting, so no IPC call hangs behind an apply, and takes it
    /// before changing anything, so a refusal leaves everything as it was.
    pub config_writer: Arc<Semaphore>,
    /// Keeps zebrad starts and node-data changes apart: every start holds one
    /// permit until it has finished, and a data change (choosing the data
    /// directory, importing or deleting the state or the alpha.4 state,
    /// resetting `zebrad.toml`) holds all of them.
    data_gate: Arc<Semaphore>,
    /// The supervisor's status: a data change needs zebrad stopped or failed.
    status: watch::Receiver<Status>,
}

impl NodeGates {
    /// Open gates for the zebrad whose supervisor publishes `status`, with
    /// `config_writer`, a semaphore of one permit, as [`Self::config_writer`]:
    /// the node's runtime takes it too, before it writes the managed keys at
    /// a spawn.
    pub fn new(status: watch::Receiver<Status>, config_writer: Arc<Semaphore>) -> Self {
        Self {
            config_writer,
            data_gate: Arc::new(Semaphore::new(DATA_GATE_PERMITS as usize)),
            status,
        }
    }

    /// Held while zebrad is being started (or stopped and started again), so
    /// the node data cannot change underneath it. Fails while a data change
    /// is running, and while an update installs ([`crate::registry::RegistryHandle::stop_for_update`]).
    pub fn start_permit(&self) -> Result<OwnedSemaphorePermit, String> {
        self.data_gate.clone().try_acquire_owned().map_err(|_| {
            "the node data is being changed, or an update is being installed; start zebrad when \
             that has finished"
                .to_string()
        })
    }

    /// A start holds a permit until zebrad's RPC answered or a stop ended the
    /// start (at most 30 s), and a restart or a config apply holds one across
    /// its stop and its start: so while one is held, zebrad runs again without
    /// the user. A data change or a removal, which holds every permit, is not
    /// a start.
    pub fn start_in_flight(&self) -> bool {
        let free = self.data_gate.available_permits();
        free > 0 && free < DATA_GATE_PERMITS as usize
    }

    /// Held while the node data changes. Fails unless zebrad is stopped or
    /// failed without a revive to come ([`Status::is_settled`]), and no start
    /// or other data change is running.
    pub fn data_change_permit(&self) -> Result<OwnedSemaphorePermit, String> {
        let permit = self.block_starts()?;
        if !self.status.borrow().is_settled() {
            return Err("stop zebrad first".to_string());
        }
        Ok(permit)
    }

    /// Holds every start permit, whatever zebrad is doing: no start can begin
    /// until it is dropped. A removal takes it before it stops the node. Fails
    /// while a start or a data change is running.
    pub fn block_starts(&self) -> Result<OwnedSemaphorePermit, String> {
        self.data_gate
            .clone()
            .try_acquire_many_owned(DATA_GATE_PERMITS)
            .map_err(|_| "zebrad is starting, or another data change is running".to_string())
    }

    /// Like [`Self::block_starts`], but waits for a start or data change that runs to end
    /// (a stop ends a start). None once the gates are gone.
    pub async fn wait_block_starts(&self) -> Option<OwnedSemaphorePermit> {
        self.data_gate
            .clone()
            .acquire_many_owned(DATA_GATE_PERMITS)
            .await
            .ok()
    }

    /// Held while `zebrad.toml` is written by a command that does not wait
    /// for a running config change (a reset, a data directory change, a node
    /// change written at once); a start only checks that it is free, so the
    /// write before its spawn is not skipped. See [`NodeGates::config_writer`].
    pub fn try_config_permit(&self) -> Result<OwnedSemaphorePermit, String> {
        self.config_writer
            .clone()
            .try_acquire_owned()
            .map_err(|_| "a configuration change is being applied; try again".to_string())
    }
}

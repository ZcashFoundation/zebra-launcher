//! Where the agreement actor asks its probes: a closed set of one call, `getblockhash`, over
//! each node's own RPC. Tests use a scripted source instead.

use std::{future::Future, time::Duration};

use launcher_herd::herd::ProbeResult;
use serde_json::json;

use crate::rpc::{RpcClient, RpcError};

/// zebrad's code for a height above its tip ("Provided index is greater than the current
/// tip").
const ABOVE_TIP: i64 = -32602;
/// zebrad's code for a block it does not have ("Block not found").
const NOT_FOUND: i64 = -8;

/// Answers probes for one node's run.
pub trait TipSource: Clone + Send + Sync + 'static {
    /// The hash of the block at `height` on the node's best chain, within `timeout`.
    fn hash_at(&self, height: u32, timeout: Duration) -> impl Future<Output = ProbeResult> + Send;
}

/// A [`TipSource`] over the client the node's monitor made for its run, so the probes share
/// its cookie, its connections and its request counter.
#[derive(Clone, Debug)]
pub struct RpcTipSource {
    client: RpcClient,
}

impl RpcTipSource {
    /// Probes through `client`.
    pub fn new(client: RpcClient) -> Self {
        Self { client }
    }
}

impl TipSource for RpcTipSource {
    async fn hash_at(&self, height: u32, timeout: Duration) -> ProbeResult {
        result_of(
            self.client
                .call_timeout::<String>("getblockhash", json!([height]), timeout)
                .await,
        )
    }
}

/// A `getblockhash` answer as a probe's result. Logs name the method only.
fn result_of(answer: Result<String, RpcError>) -> ProbeResult {
    match answer {
        Ok(hash) => ProbeResult::Hash(hash),
        Err(RpcError::Rpc {
            code: ABOVE_TIP, ..
        }) => ProbeResult::AboveTip,
        Err(RpcError::Rpc {
            code: NOT_FOUND, ..
        }) => ProbeResult::NotFound,
        Err(err) => {
            tracing::debug!(%err, "getblockhash failed");
            ProbeResult::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zebrads_answers_become_probe_results() {
        let rpc = |code| RpcError::Rpc {
            code,
            message: String::new(),
        };
        assert_eq!(
            result_of(Ok("00ab".into())),
            ProbeResult::Hash("00ab".into())
        );
        assert_eq!(result_of(Err(rpc(-32602))), ProbeResult::AboveTip);
        assert_eq!(result_of(Err(rpc(-8))), ProbeResult::NotFound);
        assert_eq!(result_of(Err(rpc(-32601))), ProbeResult::Failed);
        assert_eq!(
            result_of(Err(RpcError::InvalidResponse("x".into()))),
            ProbeResult::Failed
        );
    }
}

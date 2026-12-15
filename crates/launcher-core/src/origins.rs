//! Origins ([MAP.md](../../../docs/MAP.md#block-origins)): the crawler's first sightings
//! ([`Heard`]), confirmed on an own node's best chain by `getblock <hash> 2`, which gives each
//! block's pool tag and template mark too. In memory only, with no IP, and only while crawling
//! is on; the call and the answer's read run under [`panics::catch_expected`], and a failure is
//! logged by its kind, a panic with a fixed text, never with a tag.

use std::{fmt, panic::AssertUnwindSafe, sync::Arc, time::Duration, time::SystemTime};

use launcher_types::{Network, NodeKind, at_tip, map::Origin, map::Origins};
use tokio::{sync::mpsc, sync::watch, task::JoinSet, time::Instant};

use crate::{herd::MemberInput, herd::members_of, rpc::Block, rpc::RpcClient, rpc::RpcError};
use crate::{p2p::crawl::Heard, panics, peers::expected, registry::RegistryHandle};

/// The most blocks a network keeps.
const KEEP: usize = 1_000;
/// A network's bucket of 6 tokens gets one back each 10 s (ms); a lone announcer's hash leaves 3.
const TOKEN: u64 = 10_000;
const TOKENS: u64 = 6;
const RESERVE: u64 = 3;
/// A block is asked again once, 20 s after an RPC error such as "not found".
const RETRY: Duration = Duration::from_secs(20);
/// The marks Zebra and Zakura put in their templates' coinbases.
const MARKS: [(&str, NodeKind); 2] = [("🦓", NodeKind::Zebrad), ("🌸", NodeKind::Zakura)];

/// A `getblock` answer, `None` if the call panicked.
type Answer = Option<Result<Block, RpcError>>;
/// A block's height, tag and template mark, or whether it is stale (else skipped).
type Kept = Result<(u32, Option<String>, Option<NodeKind>), bool>;

/// Mainnet's and Testnet's blocks, read with no round trip to the actor.
#[derive(Clone, Default)]
pub struct OriginsView {
    /// When it last changed (Unix ms), strictly growing.
    pub at: u64,
    nets: [Held; 2],
}

/// A network's blocks with each one's hash and adding `at`, and when its bucket is full again.
#[derive(Clone, Default)]
struct Held {
    shown: Origins,
    added: Vec<(u64, [u8; 32])>,
    full_at: u64,
}

/// Counts only: a block's tag never reaches a log.
impl fmt::Debug for OriginsView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [main, test] = self.nets.each_ref().map(|net| net.added.len());
        write!(
            f,
            "OriginsView {{ at: {}, blocks: [{main}, {test}] }}",
            self.at
        )
    }
}

impl OriginsView {
    /// `network`'s counts and blocks added after `since`, an earlier answer's `at`.
    pub fn origins(&self, network: Network, since: u64) -> Origins {
        let held = &self.nets[usize::from(network == Network::Testnet)];
        let added = held.added.iter().take_while(|(at, _)| *at > since);
        let mut origins = held.shown.clone();
        origins.blocks.truncate(added.count());
        origins.at = self.at;
        origins
    }

    /// The node to ask for `sighting`'s block at `now` (ms on Origins' clock), for a token, or 4 if
    /// only one of several connections announced it. A block held is left alone; one with no
    /// `node` or token is skipped.
    fn ask<C>(&mut self, sighting: &Heard, (now, unix): (u64, u64), node: Option<C>) -> Option<C> {
        let net = &mut self.nets[usize::from(sighting.network == Network::Testnet)];
        if net.added.iter().any(|(_, hash)| *hash == sighting.hash) {
            return None;
        }
        let lone = sighting.heard == 1 && sighting.sampled >= 2;
        let (from, need) = (net.full_at.max(now), if lone { RESERVE + 1 } else { 1 });
        let node = node.filter(|_| from + need * TOKEN <= now + TOKENS * TOKEN);
        match node {
            Some(_) => net.full_at = from + TOKEN,
            None => self.end(sighting, unix, Err(false)),
        }
        node
    }

    /// Takes the answer for `sighting`: kept (too large: height 0), stale, or skipped; a first RPC
    /// error, such as "not found", gives the sighting back to ask again. A call or a read that
    /// panicked is logged with a fixed text, never its message.
    fn read(&mut self, sighting: Heard, answer: Answer, retried: bool, unix: u64) -> Option<Heard> {
        if let Some(Err(error)) = &answer {
            tracing::debug!(kind = ?error.kind(), retried, "asking for a block failed");
        }
        let kept = match answer {
            Some(Err(RpcError::Rpc { .. })) if !retried => return Some(sighting),
            Some(Ok(block)) if block.confirmations < 0 => Some(Err(true)),
            Some(Ok(block)) => panics::catch_expected(AssertUnwindSafe(|| tag(&block)))
                .ok()
                .map(Ok),
            Some(Err(RpcError::TooLarge)) => Some(Ok((0, Some("too large to read".into()), None))),
            Some(Err(_)) => Some(Err(false)),
            None => None,
        };
        if kept.is_none() {
            tracing::warn!("reading a block panicked");
        }
        self.end(&sighting, unix, kept.unwrap_or(Err(false)));
        None
    }

    /// Drops every block, count and bucket at `unix`, as crawling turns off; `at` still grows.
    fn clear(&mut self, unix: u64) {
        let at = unix.max(self.at.saturating_add(1));
        *self = OriginsView {
            at,
            ..OriginsView::default()
        };
    }

    /// Ends the asking for `sighting`'s block at `unix`, as `kept`.
    fn end(&mut self, sighting: &Heard, unix: u64, kept: Kept) {
        self.at = unix.max(self.at.saturating_add(1));
        let net = &mut self.nets[usize::from(sighting.network == Network::Testnet)];
        let shown = &mut net.shown;
        let count = match kept {
            Ok((height, tag, template)) => {
                let origin = Origin {
                    height,
                    at: sighting.at,
                    place: sighting.place,
                    lead_ms: sighting.lead_ms,
                    heard: sighting.heard,
                    sampled: sighting.sampled,
                    tag,
                    template,
                };
                net.added.insert(0, (self.at, sighting.hash));
                shown.blocks.insert(0, origin);
                net.added.truncate(KEEP);
                shown.blocks.truncate(KEEP);
                &mut shown.first_by[sighting.implementation.min(3)]
            }
            Err(true) => &mut shown.stale,
            Err(false) => &mut shown.skipped,
        };
        *count = count.saturating_add(1);
    }
}

/// Origins' view of the blocks, which [`OriginsView::origins`] reads.
#[derive(Clone, Debug)]
pub struct OriginsHandle {
    pub view: watch::Receiver<Arc<OriginsView>>,
}

/// Starts Origins for the crawler's sightings, one per hash, while `on`, the Network crawling
/// setting, holds. Must be called inside a runtime.
pub fn spawn(
    registry: &RegistryHandle,
    on: watch::Receiver<bool>,
    heard: mpsc::Receiver<Heard>,
) -> OriginsHandle {
    let (out, view) = watch::channel(Arc::default());
    tokio::spawn(run(members_of(registry), (on, heard), out));
    OriginsHandle { view }
}

/// Asks for one block at a time while crawling is on, again 20 s after an RPC error, until
/// nobody reads the view. Each change of the setting, off or off and on again however quickly
/// (each a new crawl), drops the blocks, the counts and the retries due.
async fn run(
    members: watch::Receiver<Vec<MemberInput>>,
    (mut on, mut heard): (watch::Receiver<bool>, mpsc::Receiver<Heard>),
    out: watch::Sender<Arc<OriginsView>>,
) {
    let (mut view, start, mut retries) = (OriginsView::default(), Instant::now(), JoinSet::new());
    loop {
        let (was, unix) = (view.at, || crate::tick::unix_ms(SystemTime::now()));
        let (sighting, retried) = tokio::select! {
            Some(sighting) = heard.recv() => (sighting, false),
            Some(Ok(sighting)) = retries.join_next() => (sighting, true),
            Ok(()) = on.changed() => {
                retries = JoinSet::new();
                view.clear(unix());
                out.send_replace(Arc::new(view.clone()));
                continue;
            }
            () = out.closed() => return,
        };
        // A sighting the crawler sent before it stopped.
        if !*on.borrow() {
            continue;
        }
        let now = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let node = pick(ours(&members.borrow(), sighting.network), sighting.hash[0]);
        if let Some(client) = view.ask(&sighting, (now, unix()), node) {
            let answer = expected(client.get_block(sighting.hash)).await;
            if let Some(sighting) = view.read(sighting, answer, retried, unix()) {
                retries.spawn(async move {
                    tokio::time::sleep(RETRY).await;
                    sighting
                });
            }
        }
        if view.at != was {
            out.send_replace(Arc::new(view.clone()));
        }
    }
}

/// The clients of `network`'s Running nodes, each with its height and whether it is at the tip.
fn ours(members: &[MemberInput], network: Network) -> Vec<(u64, bool, RpcClient)> {
    let ours = |m: &&MemberInput| m.runs() && m.network() == network;
    let node = |m: &MemberInput| {
        let (stats, rpc) = (m.stats.borrow(), m.rpc.borrow().clone()?);
        let s = stats.as_ref()?;
        let tip = at_tip(s.height, s.estimated_height, s.verification_progress);
        Some((s.height, tip, rpc))
    };
    members.iter().filter(ours).filter_map(node).collect()
}

/// The node `byte` picks, modulo their count, among `nodes` at the tip within 2 blocks of the
/// highest of them; none while all still sync, since a syncing node has no new block yet.
fn pick<C>(nodes: Vec<(u64, bool, C)>, byte: u8) -> Option<C> {
    let mut synced: Vec<_> = nodes.into_iter().filter(|(_, tip, _)| *tip).collect();
    let top = synced.iter().map(|(height, ..)| *height).max()?;
    synced.retain(|(height, ..)| height.saturating_add(2) >= top);
    // The highest node stays, so there is one at least.
    Some(synced.swap_remove(usize::from(byte) % synced.len()).2)
}

/// A block's height, pool tag and template mark (🦓 Zebra, 🌸 Zakura), from the text of its
/// coinbase, `vin[0].coinbase` (v4, v5) without the height push or `coinbase.coinbaseData` (v7):
/// printable ASCII with whitespace collapsed, the ": " after a mark dropped, ≤ 32 characters,
/// else "untagged". Hex over 256 B has no tag.
fn tag(block: &Block) -> (u32, Option<String>, Option<NodeKind>) {
    let tx = block.tx.items.first();
    let text = |at, script| Some((unhex(tx?.pointer(at)?.as_str()?)?, script));
    let v5 = text("/vin/0/coinbase", true);
    let Some((bytes, script)) = v5.or_else(|| text("/coinbase/coinbaseData", false)) else {
        return (block.height, None, None);
    };
    let text = if script { miner_data(&bytes) } else { &bytes };
    let marked = |(mark, _): &&(&str, NodeKind)| text.windows(4).any(|w| w == mark.as_bytes());
    let template = MARKS.iter().find(marked).map(|(_, kind)| *kind);
    let graphic = |c: char| if c.is_ascii_graphic() { c } else { ' ' };
    let ascii: String = text.iter().map(|&b| graphic(char::from(b))).collect();
    let words: Vec<&str> = ascii.split_whitespace().skip_while(|w| *w == ":").collect();
    let tag: String = words.join(" ").chars().take(32).collect();
    let tag = Some(tag.trim_end()).filter(|tag| !tag.is_empty());
    let tag = Some(tag.unwrap_or("untagged").to_owned());
    (block.height, tag, template)
}

/// A v4 or v5 coinbase script without its height push, nor the opcode of a single push after it.
fn miner_data(script: &[u8]) -> &[u8] {
    let skip = match script {
        [0x51..=0x60, ..] => 1,
        [n @ 1..=5, ..] => 1 + usize::from(*n),
        _ => 0,
    };
    match script.get(skip..).unwrap_or_default() {
        [n @ 1..=75, data @ ..] | [0x4c, n, data @ ..] if usize::from(*n) == data.len() => data,
        rest => rest,
    }
}

/// Hex of at most 256 digits as bytes; `None` for more, an odd count or another character.
fn unhex(hex: &str) -> Option<Vec<u8>> {
    let digit = |byte: &u8| char::from(*byte).to_digit(16);
    // Two hex digits make at most 255.
    let byte = |pair: &[u8]| u8::try_from(digit(pair.first()?)? * 16 + digit(pair.get(1)?)?).ok();
    (hex.len() <= 256).then(|| hex.as_bytes().chunks(2).map(byte).collect())?
}

#[cfg(test)]
mod tests {
    use launcher_types::map::{Country, Place};
    use serde_json::json;

    use super::*;

    const TIP_PUSH: [u8; 4] = [0x03, 0xa0, 0x25, 0x26];
    const ZEBRA: Option<NodeKind> = Some(NodeKind::Zebrad);
    const ZAKURA: Option<NodeKind> = Some(NodeKind::Zakura);

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A block at height 2,500,000 whose first transaction is `tx`, with `confirmations`.
    fn block(confirmations: i64, tx: serde_json::Value) -> Block {
        let block = json!({ "hash": "00", "height": 2_500_000, "confirmations": confirmations, "tx": [tx] });
        serde_json::from_value(block).expect("a block")
    }

    /// A v5 block whose coinbase script is `script`.
    fn v5(script: &[u8]) -> Block {
        block(
            1,
            json!({ "vin": [{ "coinbase": hex(script), "sequence": 0 }] }),
        )
    }

    /// A v7 block whose coinbase data is `data`.
    fn v7(data: &[u8]) -> Block {
        block(
            1,
            json!({ "vin": [], "coinbase": { "coinbaseData": hex(data) } }),
        )
    }

    /// The height push of 2,500,000, then `data` in one push.
    fn pushed(data: &[u8]) -> Vec<u8> {
        let len = u8::try_from(data.len()).expect("a short test push");
        [&TIP_PUSH[..], &[len], data].concat()
    }

    /// A block's tag and template mark.
    fn tagged(block: &Block) -> (Option<String>, Option<NodeKind>) {
        let (height, tag, template) = tag(block);
        assert_eq!(height, 2_500_000);
        (tag, template)
    }

    fn says(tag: &str, template: Option<NodeKind>) -> (Option<String>, Option<NodeKind>) {
        (Some(tag.to_owned()), template)
    }

    #[test]
    fn a_tag_drops_the_height_push_and_keeps_printable_ascii() {
        let zebra = pushed("🦓: Foundry USA".as_bytes());
        assert_eq!(tagged(&v5(&zebra)), says("Foundry USA", ZEBRA));
        // OP_1 is height 1; the 40-byte push's opcode is "(" if it stays.
        let long = [&[0x51, 0x28][..], "🌸: ".as_bytes(), &[b'x'; 34]].concat();
        assert_eq!(tagged(&v5(&long)), says(&"x".repeat(32), ZAKURA));
        // Not one push: its opcode, a control character, goes; the height's "%&" would stay.
        let loose = [&TIP_PUSH[..], b"\x02Luxor"].concat();
        assert_eq!(tagged(&v5(&loose)), says("Luxor", None));
        let hostile = "\u{202e}🌸: Evil\u{200f}\x07Pool\x1b[31m\n\t\0".as_bytes();
        assert_eq!(
            tagged(&v5(&pushed(hostile))),
            says("Evil Pool [31m", ZAKURA)
        );
        assert_eq!(
            tagged(&v5(&pushed("🦓".as_bytes()))),
            says("untagged", ZEBRA)
        );
        assert_eq!(tagged(&v5(&TIP_PUSH)), says("untagged", None));
    }

    #[test]
    fn a_v7_tag_is_its_coinbase_data_and_long_hex_has_none() {
        // "Q" is OP_1 in a script, which a v4 or v5 tag drops.
        assert_eq!(tagged(&v7(b"Qpool")), says("Qpool", None));
        assert_eq!(tagged(&v5(b"Qpool")), says("pool", None));
        assert_eq!(tagged(&v7("🌸: Luxor".as_bytes())), says("Luxor", ZAKURA));
        assert_eq!(
            tagged(&v7(&[b'A'; 100])),
            says(&"A".repeat(32), None),
            "200 B of hex"
        );
        assert_eq!(tagged(&v7(&[b'A'; 128])), says(&"A".repeat(32), None));
        assert_eq!(tagged(&v7(&[b'A'; 129])), (None, None), "hex over 256 B");
        assert_eq!(tagged(&v7(&[b'A'; 200])), (None, None));
        for coinbase in [json!("4g"), json!("414"), json!(7)] {
            let tx = json!({ "vin": [{ "coinbase": coinbase }] });
            assert_eq!(tagged(&block(1, tx.clone())), (None, None), "{tx}");
        }
        let cut = json!({ "vin": [{ "coinbase": "01" }] });
        assert_eq!(
            tagged(&block(1, cut)),
            says("untagged", None),
            "a height push cut short"
        );
        assert_eq!(tagged(&block(1, json!({ "vin": [] }))), (None, None));
    }

    /// A sighting of the hash of `n` at Unix ms `n`, first by a Zakura, that `heard` of
    /// `sampled` connections announced.
    fn sighting(n: u16, heard: u8, sampled: u8) -> Heard {
        let place = Some(Place {
            cell: n,
            country: Country(*b"DE"),
        });
        let mut hash = [0; 32];
        hash[..2].copy_from_slice(&n.to_le_bytes());
        let (network, at, implementation, lead_ms) = (Network::Mainnet, n.into(), 1, Some(40));
        Heard {
            network,
            hash,
            at,
            place,
            implementation,
            lead_ms,
            heard,
            sampled,
        }
    }

    /// Asks for `sighting`'s block at `now` with a node there.
    fn ask(view: &mut OriginsView, sighting: &Heard, now: u64) -> bool {
        view.ask(sighting, (now, now), Some(())).is_some()
    }

    fn mainnet(view: &OriginsView) -> Origins {
        view.origins(Network::Mainnet, 0)
    }

    #[test]
    fn the_bucket_allows_6_calls_a_minute_and_keeps_3_tokens_from_lone_announcers() {
        let mut view = OriginsView::default();
        for n in 0..6 {
            assert!(ask(&mut view, &sighting(n, 2, 2), 0), "token {n}");
        }
        assert!(!ask(&mut view, &sighting(6, 2, 2), 9_999));
        assert!(
            ask(&mut view, &sighting(7, 2, 2), 10_000),
            "one back after 10 s"
        );
        assert!(!ask(&mut view, &sighting(8, 2, 2), 10_000));
        assert_eq!(mainnet(&view).skipped, 2);

        let mut view = OriginsView::default();
        assert!(ask(&mut view, &sighting(0, 2, 3), 0));
        assert!(ask(&mut view, &sighting(1, 2, 3), 0));
        assert!(ask(&mut view, &sighting(2, 1, 3), 0), "4 left, so 3 stay");
        assert!(!ask(&mut view, &sighting(3, 1, 3), 0), "3 left");
        assert!(
            ask(&mut view, &sighting(4, 1, 1), 0),
            "with one connection open, no reserve"
        );
        assert!(ask(&mut view, &sighting(5, 3, 3), 0));
        assert!(ask(&mut view, &sighting(6, 2, 2), 0));
        assert!(!ask(&mut view, &sighting(7, 2, 2), 0));
        assert_eq!(mainnet(&view).skipped, 2);
        assert_eq!(
            view.origins(Network::Testnet, 0).skipped,
            0,
            "each network has its own"
        );

        // No node: skipped, and no token spent.
        let mut view = OriginsView::default();
        assert!(view.ask(&sighting(0, 2, 2), (0, 0), None::<()>).is_none());
        assert_eq!(mainnet(&view).skipped, 1);
        for n in 1..7 {
            assert!(ask(&mut view, &sighting(n, 2, 2), 0), "token {n}");
        }
    }

    #[test]
    fn a_block_is_kept_once_newest_first_and_returned_once_added() {
        let mut view = OriginsView::default();
        let zebra = pushed("🦓: Foundry".as_bytes());
        for (n, unix) in [(1, 500), (2, 500), (3, 400)] {
            assert!(ask(&mut view, &sighting(n, 2, 2), 0));
            assert!(
                view.read(sighting(n, 2, 2), Some(Ok(v5(&zebra))), false, unix)
                    .is_none()
            );
            assert!(
                !ask(&mut view, &sighting(n, 2, 2), 0),
                "held, so left alone"
            );
        }
        assert_eq!(view.at, 502, "strictly growing, though the clock went back");
        let all = mainnet(&view);
        let ats: Vec<u64> = all.blocks.iter().map(|origin| origin.at).collect();
        assert_eq!(ats, [3, 2, 1]);
        assert_eq!(
            (all.at, all.first_by, all.skipped, all.stale),
            (502, [0, 3, 0, 0], 0, 0)
        );
        let place = Some(Place {
            cell: 1,
            country: Country(*b"DE"),
        });
        let want = Origin {
            height: 2_500_000,
            at: 1,
            place,
            lead_ms: Some(40),
            heard: 2,
            sampled: 2,
            tag: Some("Foundry".into()),
            template: ZEBRA,
        };
        assert_eq!(all.blocks[2], want);
        assert_eq!(view.origins(Network::Mainnet, 500).blocks.len(), 2);
        assert!(view.origins(Network::Mainnet, 502).blocks.is_empty());
        assert!(view.origins(Network::Testnet, 0).blocks.is_empty());

        for n in 10..1_010 {
            view.read(sighting(n, 2, 2), Some(Ok(v5(&zebra))), false, 600);
        }
        let all = mainnet(&view);
        assert_eq!((all.blocks.len(), all.blocks[0].at), (1_000, 1_009));
        assert_eq!(
            all.first_by,
            [0, 1_003, 0, 0],
            "first sightings since the start"
        );
    }

    #[test]
    fn a_panic_is_logged_with_a_fixed_text_and_skipped() {
        let (_capture, mut events) = crate::log_span::testing::capture();
        let mut view = OriginsView::default();
        assert!(view.read(sighting(1, 2, 2), None, false, 1).is_none());
        assert_eq!(mainnet(&view).skipped, 1);
        let logged = crate::log_span::testing::received(&mut events, "reading a block panicked");
        assert_eq!(logged.len(), 1, "{logged:?}");
        let tagged = v5(&pushed("🦓: Foundry".as_bytes()));
        view.read(sighting(2, 2, 2), Some(Ok(tagged)), false, 2);
        let failed = Some(Err(RpcError::EmptyResponse));
        view.read(sighting(3, 2, 2), failed, false, 3);
        let logged = crate::log_span::testing::received(&mut events, "");
        assert!(
            logged.iter().all(|e| !e.message.contains("panicked")),
            "{logged:?}"
        );
        assert!(
            logged.iter().all(|e| !e.message.contains("Foundry")),
            "{logged:?}"
        );
    }

    #[test]
    fn crawling_off_clears_the_blocks_the_counts_and_the_buckets() {
        let mut view = OriginsView::default();
        for n in 0..6 {
            assert!(ask(&mut view, &sighting(n, 2, 2), 0), "token {n}");
        }
        assert!(
            view.read(sighting(0, 2, 2), Some(Ok(v5(&TIP_PUSH))), false, 500)
                .is_none()
        );
        assert!(!ask(&mut view, &sighting(6, 2, 2), 0), "no token left");
        assert_eq!((view.at, mainnet(&view).blocks.len()), (501, 1));
        view.clear(100);
        let empty = Origins {
            at: 502,
            ..Origins::default()
        };
        assert_eq!(mainnet(&view), empty, "`at` still grows");
        assert!(
            ask(&mut view, &sighting(0, 2, 2), 0),
            "the block may come again"
        );
        for n in 1..6 {
            assert!(ask(&mut view, &sighting(n, 2, 2), 0), "a full bucket: {n}");
        }
    }

    #[test]
    fn stale_not_found_and_too_large_answers() {
        let mut view = OriginsView::default();
        let mut stale = v5(&TIP_PUSH);
        stale.confirmations = -1;
        assert!(
            view.read(sighting(1, 2, 2), Some(Ok(stale)), false, 1)
                .is_none()
        );
        assert_eq!((mainnet(&view).stale, mainnet(&view).blocks.len()), (1, 0));

        let not_found = || {
            let message = "Block not found".into();
            Some(Err(RpcError::Rpc { code: -5, message }))
        };
        let again = view.read(sighting(2, 2, 2), not_found(), false, 2);
        assert_eq!(again, Some(sighting(2, 2, 2)), "asked again");
        assert_eq!((view.at, mainnet(&view).skipped), (1, 0), "no change yet");
        assert!(view.read(sighting(2, 2, 2), not_found(), true, 4).is_none());
        assert_eq!(mainnet(&view).skipped, 1, "then skipped");
        for answer in [Some(Err(RpcError::EmptyResponse)), None] {
            assert!(view.read(sighting(3, 2, 2), answer, false, 5).is_none());
        }
        assert_eq!(
            mainnet(&view).skipped,
            3,
            "other failures are not asked again"
        );

        let large = Some(Err(RpcError::TooLarge));
        assert!(view.read(sighting(4, 1, 2), large, false, 6).is_none());
        let origin = &mainnet(&view).blocks[0];
        assert_eq!(
            (origin.height, origin.tag.as_deref()),
            (0, Some("too large to read"))
        );
        assert_eq!(
            (origin.place.map(|p| p.cell), origin.template),
            (Some(4), None)
        );
    }

    #[test]
    fn the_synced_node_the_hash_picks() {
        let nodes = || {
            let tip = [(100, 'a'), (98, 'b'), (99, 'c'), (101, 'd')].map(|(h, n)| (h, true, n));
            [&tip[..], &[(103, false, 'e')]].concat()
        };
        let picked: Vec<char> = (0..4).filter_map(|byte| pick(nodes(), byte)).collect();
        assert_eq!(
            picked,
            ['a', 'c', 'd', 'a'],
            "b is 3 blocks behind, and e still syncs"
        );
        assert_eq!(pick(vec![(100, false, 'a'), (99, false, 'b')], 0), None);
        assert_eq!(pick(Vec::<(u64, bool, char)>::new(), 0), None);
    }
}

//! The mock's node details: the peer list and the best block from the node statistics, and
//! the supply, the value pools and the upgrades from a rough model of the chain at the node's
//! height.

use std::time::Duration;

use launcher_herd::herd::upgrades::{Upgrade, UpgradeHeights};
use launcher_types::{
    ConsensusBranches, Network, NetworkUpgrade, NodeDetails, NodeStats, PeerInfo, UpgradeStatus,
    ValuePool,
};

use super::Scenario;

/// The protocol version zebrad 7.0.0 speaks.
const PROTOCOL_VERSION: u32 = 170_120;

/// zebrad's value pools, in its order.
const POOLS: [&str; 6] = [
    "transparent",
    "sprout",
    "sapling",
    "orchard",
    "lockbox",
    "ironwood",
];

/// Each upgrade's consensus branch id, in [`Upgrade::ALL`]'s order.
const BRANCH_IDS: [&str; 11] = [
    "5ba81b19", "76b809bb", "2bb40e60", "f5b9230b", "e9ff75a6", "c2d6d0b4", "c8e71055", "4dec4df0",
    "5437f330", "37a5165b", "77190ad9",
];

/// Zatoshis in one ZEC.
const ZAT_PER_ZEC: u64 = 100_000_000;

/// `(address, inbound, user agent, protocol version, ping in seconds)` of the peers the mock
/// may be connected to, in the order they join; the node statistics' peer count says how many.
const PEERS: [(&str, bool, &str, u32, f64); 12] = [
    ("203.0.113.17:8233", false, "/Zebra:7.0.0/", 170_120, 0.034),
    (
        "198.51.100.42:8233",
        false,
        "/MagicBean:6.2.0/",
        170_120,
        0.121,
    ),
    (
        "[2001:db8::1a]:8233",
        false,
        "/Zebra:7.0.0/",
        170_120,
        0.058,
    ),
    (
        "203.0.113.88:8233",
        true,
        "/MagicBean:6.2.0/",
        170_120,
        0.210,
    ),
    ("192.0.2.9:8233", false, "/Zebra:6.0.0/", 170_100, 0.087),
    (
        "198.51.100.7:8233",
        false,
        "/MagicBean:6.1.0/",
        170_120,
        0.302,
    ),
    ("203.0.113.201:8233", true, "/Zebra:7.0.0/", 170_120, 0.045),
    (
        "[2001:db8:1::77]:8233",
        false,
        "/MagicBean:6.2.0/",
        170_120,
        0.176,
    ),
    ("192.0.2.130:8233", false, "/Zebra:7.0.0/", 170_120, 0.063),
    (
        "198.51.100.250:8233",
        true,
        "/MagicBean:6.2.0/",
        170_120,
        0.389,
    ),
    (
        "203.0.113.5:8233",
        false,
        "/Zebra:7.0.0-rc.0/",
        170_120,
        0.099,
    ),
    ("192.0.2.77:8233", true, "/Zebra:7.0.0/", 170_120, 0.152),
];

/// The upgrades zebrad 7.0.0 knows on `network`, the ones up to `height` active.
fn upgrades(network: Network, height: u64) -> Vec<NetworkUpgrade> {
    let heights = UpgradeHeights::defaults(network);
    Upgrade::ALL
        .into_iter()
        .zip(BRANCH_IDS)
        .filter_map(|(upgrade, branch_id)| {
            let start = u64::from(heights.height(upgrade)?);
            Some(NetworkUpgrade {
                name: upgrade.name().into(),
                branch_id: branch_id.into(),
                activation_height: start,
                status: if start <= height {
                    UpgradeStatus::Active
                } else {
                    UpgradeStatus::Pending
                },
            })
        })
        .collect()
}

/// The consensus branch of the block at `height`: the latest of `upgrades` active there.
fn branch_at(upgrades: &[NetworkUpgrade], height: u64) -> String {
    upgrades
        .iter()
        .rev()
        .find(|upgrade| upgrade.activation_height <= height)
        .map_or_else(|| "00000000".into(), |upgrade| upgrade.branch_id.clone())
}

/// The value pools at `height` in zatoshis, in [`POOLS`]' order: a rough model, not zebrad's
/// sums. The supply follows the block subsidy (12.5 ZEC before Blossom, 6.25 from it, halved
/// at Canopy and again at NU6, as on Mainnet); Sprout holds 0.2 % of it, Sapling 3 % from its
/// upgrade, Orchard 13 % from NU5, the lockbox 12 % of the subsidy from NU6, Ironwood 3 ZEC a
/// block from NU6.3, and the transparent pool the rest.
fn pools(network: Network, height: u64) -> [u64; 6] {
    let heights = UpgradeHeights::defaults(network);
    let at = |upgrade| heights.height(upgrade).map_or(u64::MAX, u64::from);
    // The blocks in `from..to` up to `height`.
    let blocks = |from: u64, to: u64| height.saturating_add(1).min(to).saturating_sub(from);
    let (blossom, canopy, nu6) = (at(Upgrade::Blossom), at(Upgrade::Canopy), at(Upgrade::Nu6));
    // 12.5 ZEC is 25 / 2.
    let subsidy_since_nu6 = blocks(nu6, u64::MAX) * ZAT_PER_ZEC * 25 / 16;
    let supply = blocks(1, blossom) * ZAT_PER_ZEC * 25 / 2
        + blocks(blossom, canopy) * ZAT_PER_ZEC * 25 / 4
        + blocks(canopy, nu6) * ZAT_PER_ZEC * 25 / 8
        + subsidy_since_nu6;
    let share = |upgrade, percent: u64| {
        if height >= at(upgrade) {
            supply / 100 * percent
        } else {
            0
        }
    };
    let sprout = supply / 500;
    let sapling = share(Upgrade::Sapling, 3);
    let orchard = share(Upgrade::Nu5, 13);
    let lockbox = subsidy_since_nu6 / 100 * 12;
    let ironwood = blocks(at(Upgrade::Nu6_3), u64::MAX) * 3 * ZAT_PER_ZEC;
    let shielded = sprout + sapling + orchard + lockbox + ironwood;
    [
        supply.saturating_sub(shielded),
        sprout,
        sapling,
        orchard,
        lockbox,
        ironwood,
    ]
}

/// The details at `tick`, for `stats` on `network`.
pub(super) fn details(
    stats: &NodeStats,
    network: Network,
    tick: u64,
    state_bytes: u64,
    scenario: Scenario,
) -> NodeDetails {
    let peers = if scenario == Scenario::NoPeers {
        Vec::new()
    } else {
        PEERS
            .iter()
            .take(stats.peers as usize)
            .enumerate()
            .map(
                |(index, &(addr, inbound, agent, protocol, ping))| PeerInfo {
                    addr: addr.into(),
                    inbound,
                    user_agent: Some(agent.into()),
                    protocol_version: Some(protocol),
                    state: Some("connected".into()),
                    // Each peer was last heard from a few seconds ago, staggered.
                    last_seen: Some(
                        stats.updated_at - Duration::from_secs((tick + index as u64 * 7) % 45),
                    ),
                    ping_secs: Some(ping + (tick % 5) as f64 * 0.004),
                },
            )
            .collect()
    };
    let zec = |zat: u64| zat as f64 / ZAT_PER_ZEC as f64;
    let pools = pools(network, stats.height);
    let value_pools: Vec<ValuePool> = POOLS
        .into_iter()
        .zip(pools)
        .map(|(id, zat)| ValuePool {
            id: id.into(),
            zec: zec(zat),
        })
        .collect();
    let supply = zec(pools.iter().sum());
    let upgrades = upgrades(network, stats.height);
    let consensus = ConsensusBranches {
        chain_tip: branch_at(&upgrades, stats.height),
        next_block: branch_at(&upgrades, stats.height + 1),
    };
    NodeDetails {
        peers,
        best_block_hash: stats.best.as_ref().map(|best| best.hash.clone()),
        headers: Some(stats.height + tick % 2),
        difficulty: Some(match network {
            Network::Mainnet => 118_000_000.0,
            Network::Testnet => 42.0,
        }),
        size_on_disk: Some(state_bytes + tick * 2_500_000),
        chain_supply_zec: Some(supply),
        value_pools,
        active_upgrade: upgrades
            .iter()
            .rev()
            .find(|upgrade| upgrade.status == UpgradeStatus::Active)
            .map(|upgrade| upgrade.name.clone()),
        upgrades,
        consensus: Some(consensus),
        subversion: Some("/Zebra:7.0.0/".into()),
        protocol_version: Some(PROTOCOL_VERSION),
        mempool_bytes: Some(stats.mempool_transactions * 1_850),
        mempool_usage: Some(stats.mempool_transactions * 4_200),
        updated_at: stats.updated_at,
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use launcher_types::herd::BlockRef;

    use super::*;

    const BEST: &str = "0000000000a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b";

    fn stats(peers: u32, height: u64) -> NodeStats {
        NodeStats {
            best: Some(BlockRef {
                height: u32::try_from(height).expect("a test height fits"),
                hash: BEST.into(),
            }),
            height,
            estimated_height: 3_120_000,
            verification_progress: 0.95,
            peers,
            mempool_transactions: 24,
            chain: "main".into(),
            zebrad_version: "7.0.0".into(),
            last_error: None,
            eos: None,
            updated_at: UNIX_EPOCH + Duration::from_secs(1_000_000),
        }
    }

    fn details_at(height: u64) -> NodeDetails {
        details(
            &stats(10, height),
            Network::Mainnet,
            3,
            1_000,
            Scenario::Normal,
        )
    }

    #[test]
    fn details_follow_the_stats_and_the_chain() {
        let full = details_at(2_950_400);
        assert_eq!(full.peers.len(), 10);
        assert_eq!(
            full.peers.iter().filter(|peer| peer.inbound).count(),
            3,
            "a mix of directions"
        );
        assert!(
            full.peers
                .iter()
                .any(|peer| peer.user_agent.as_deref() == Some("/MagicBean:6.2.0/"))
        );
        assert!(
            full.peers
                .iter()
                .all(|peer| peer.last_seen.unwrap() <= full.updated_at)
        );
        // The best block is the statistics' own.
        assert_eq!(full.best_block_hash.as_deref(), Some(BEST));
        assert_eq!(full.headers, Some(2_950_401));
        assert_eq!(full.size_on_disk, Some(1_000 + 3 * 2_500_000));
        assert_eq!(full.mempool_bytes, Some(24 * 1_850));
        // Six pools in zebrad's order, adding up to the supply.
        let ids: Vec<&str> = full
            .value_pools
            .iter()
            .map(|pool| pool.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "transparent",
                "sprout",
                "sapling",
                "orchard",
                "lockbox",
                "ironwood"
            ]
        );
        let supply: f64 = full.value_pools.iter().map(|pool| pool.zec).sum();
        assert!((full.chain_supply_zec.unwrap() - supply).abs() < 1e-6);
        assert!(full.value_pools.iter().take(5).all(|pool| pool.zec > 0.0));
        assert_eq!(full.value_pools[5].zec, 0.0, "no Ironwood before NU6.3");
        // Below NU6.1 the mock runs NU6, and the next block too.
        assert_eq!(full.active_upgrade.as_deref(), Some("NU6"));
        assert_eq!(full.upgrades.len(), 11);
        assert_eq!(full.consensus.as_ref().unwrap().chain_tip, "c8e71055");
        assert_eq!(full.consensus.as_ref().unwrap().next_block, "c8e71055");
        let at_activation = details_at(3_146_399).consensus.unwrap();
        assert_eq!(at_activation.chain_tip, "c8e71055");
        assert_eq!(
            at_activation.next_block, "4dec4df0",
            "the next block activates NU6.1"
        );
        let past_nu7 = details_at(3_551_000);
        assert_eq!(past_nu7.active_upgrade.as_deref(), Some("NU7"));
        assert!(past_nu7.value_pools[5].zec > 0.0, "Ironwood from NU6.3");
        assert!(past_nu7.chain_supply_zec > full.chain_supply_zec);
        // Twelve peers at most, none without peers.
        let net = Network::Mainnet;
        assert_eq!(
            details(&stats(30, 2_950_400), net, 3, 0, Scenario::Normal)
                .peers
                .len(),
            12
        );
        assert!(
            details(&stats(10, 2_950_400), net, 3, 0, Scenario::NoPeers)
                .peers
                .is_empty()
        );
    }
}

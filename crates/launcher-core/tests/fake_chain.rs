//! fake-zebrad's scripted chain, which the alert tests drive: a tip that moves at a rate, a fork
//! above a height by a seed, a control file read again at each call (`FAKE_ZEBRAD_CONTROL`) that
//! splits, heals or stalls a chain while it runs, `/ready` from a height, and `getinfo`'s
//! `connections`.

use std::{
    ffi::OsStr,
    path::Path,
    time::{Duration, Instant},
};

use launcher_core::rpc::{BestBlock, BlockchainInfo, RpcError, hash_hex};
use serde_json::{Value, json};

#[path = "support/helpers.rs"]
mod support;

use support::{RunningFake, http_status, spawn_fake, within, write_control};

/// A fake whose chain is `spec` (`FAKE_ZEBRAD_CHAIN`), with `control` as its control file if
/// given, and a health endpoint with `health`.
async fn chain_fake(spec: &str, control: Option<&Path>, health: bool) -> RunningFake {
    let mut env = vec![("FAKE_ZEBRAD_CHAIN", OsStr::new(spec))];
    if let Some(path) = control {
        env.push(("FAKE_ZEBRAD_CONTROL", path.as_os_str()));
    }
    spawn_fake(&env, health).await
}

/// The fake's `getblockhash` at `height`.
async fn hash_at(fake: &RunningFake, height: u64) -> String {
    within(fake.client.call("getblockhash", json!([height])))
        .await
        .unwrap_or_else(|err| panic!("the hash at {height}: {err}"))
}

/// The fake's `getblockchaininfo`.
async fn chain_info(fake: &RunningFake) -> BlockchainInfo {
    within(fake.client.call("getblockchaininfo", json!([])))
        .await
        .expect("getblockchaininfo")
}

/// The fake's tip once `done` holds for it, asked every 20 ms.
async fn tip_when(fake: &RunningFake, mut done: impl FnMut(u64) -> bool) -> u64 {
    within(async {
        loop {
            let tip = chain_info(fake).await.blocks;
            if done(tip) {
                return tip;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// `getbestblockheightandhash` answers as zebrad 8.0.0 and Zakura 1.10.0 do: the hash as 32
/// numbers, the bytes in internal order, which reversed are `getblockhash`'s hex for the
/// height; Zeal reads them as that hash.
#[tokio::test]
async fn the_best_block_comes_as_zebrads_numbers() {
    let fake = chain_fake("start=1000,fork_at=990,fork_seed=7", None, false).await;
    let raw: Value = within(fake.client.call("getbestblockheightandhash", json!([])))
        .await
        .expect("getbestblockheightandhash");
    assert_eq!(raw["height"], json!(1000));
    let numbers = raw["hash"].as_array().expect("an array of numbers");
    let bytes: Vec<u8> = (numbers.iter())
        .map(|number| u8::try_from(number.as_u64().expect("a number")).expect("a byte"))
        .collect();
    assert_eq!(bytes.len(), 32);
    let display: String = bytes
        .iter()
        .rev()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(display, hash_at(&fake, 1000).await);
    let best: BestBlock = within(fake.client.call("getbestblockheightandhash", json!([])))
        .await
        .expect("Zeal reads it");
    assert_eq!(hash_hex(&best.hash), display);
}

/// Two fakes on seeds of their own have the same blocks up to `fork_at` and different ones
/// above it, their best blocks included; above the tip there is no block.
#[tokio::test]
async fn fakes_on_different_seeds_agree_up_to_the_fork_and_differ_above() {
    let main = chain_fake("start=1000,fork_at=990", None, false).await;
    let fork = chain_fake("start=1000,fork_at=990,fork_seed=7", None, false).await;
    for height in [0, 500, 990] {
        assert_eq!(
            hash_at(&main, height).await,
            hash_at(&fork, height).await,
            "{height}"
        );
    }
    for height in [991, 1000] {
        assert_ne!(
            hash_at(&main, height).await,
            hash_at(&fork, height).await,
            "{height}"
        );
    }
    for fake in [&main, &fork] {
        let info = chain_info(fake).await;
        assert_eq!(info.blocks, 1000);
        assert_eq!(info.best_block_hash, Some(hash_at(fake, 1000).await));
        let above = within(fake.client.call::<String>("getblockhash", json!([1001]))).await;
        assert!(
            matches!(above, Err(RpcError::Rpc { code: -8, .. })),
            "{above:?}"
        );
    }
}

/// The tip moves `rate` blocks a second, as far as the calls' own timing can tell, with its
/// headers `headers_ahead` above it, and `getinfo` follows it.
#[tokio::test]
async fn the_tip_advances_at_its_rate() {
    // 20 blocks a second: one every 50 ms.
    const MS_PER_BLOCK: u128 = 50;
    let fake = chain_fake("start=5000,rate=20/s,headers_ahead=30", None, false).await;
    let fake = &fake;
    let timed = move || async move {
        let before = Instant::now();
        let info = chain_info(fake).await;
        (before, info, Instant::now())
    };
    let (before_first, first, after_first) = timed().await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let (before_second, second, after_second) = timed().await;
    // The fake read its clock somewhere within each call.
    let least = ((before_second - after_first).as_millis() / MS_PER_BLOCK).saturating_sub(1);
    let most = (after_second - before_first).as_millis() / MS_PER_BLOCK + 1;
    let mined = u128::from(
        (second.blocks)
            .checked_sub(first.blocks)
            .expect("the tip never falls"),
    );
    assert!(
        (least..=most).contains(&mined),
        "{mined} blocks, where from {least} to {most} were due"
    );
    assert!(first.blocks >= 5000, "{first:?}");
    for info in [&first, &second] {
        assert_eq!(info.headers, Some(info.blocks + 30));
        assert_eq!(info.estimated_height, info.blocks + 30);
        assert!(info.verification_progress < 1.0, "{info:?}");
    }
    let info: Value = within(fake.client.call("getinfo", json!([])))
        .await
        .expect("getinfo");
    assert!(info["blocks"].as_u64() >= Some(second.blocks), "{info}");
}

/// `getinfo` answers the tip and `connections`: eight unless the chain says.
#[tokio::test]
async fn getinfo_answers_the_tip_and_the_connections() {
    for (spec, blocks, connections) in [("start=700,connections=3", 700, 3), ("", 2_500_000, 8)] {
        let fake = chain_fake(spec, None, false).await;
        let info: Value = within(fake.client.call("getinfo", json!([])))
            .await
            .expect("getinfo");
        assert_eq!(
            (&info["blocks"], &info["connections"]),
            (&json!(blocks), &json!(connections)),
            "{spec:?}"
        );
    }
}

/// A control-file change splits and heals a chain, and stalls its tip and lets it go again,
/// while the fake runs.
#[tokio::test]
async fn a_control_file_heals_a_split_and_stalls_the_tip_live() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let control = dir.path().join("control");
    write_control(&control, "");
    let spec = "start=1000,rate=20,fork_at=995";
    let main = chain_fake(spec, None, false).await;
    let side = chain_fake(&format!("{spec},fork_seed=7"), Some(&control), false).await;
    assert_ne!(hash_at(&main, 1000).await, hash_at(&side, 1000).await);

    // Healed: the side has the main chain's blocks, its best block too.
    write_control(&control, "fork_seed=0");
    assert_eq!(hash_at(&main, 1000).await, hash_at(&side, 1000).await);
    let info = chain_info(&side).await;
    assert_eq!(
        info.best_block_hash,
        Some(hash_at(&main, info.blocks).await)
    );

    // Split again, on a seed of its own.
    write_control(&control, "fork_seed=9");
    assert_ne!(hash_at(&main, 1000).await, hash_at(&side, 1000).await);

    // Stalled a few blocks on: the tip stops there while the main chain moves on.
    let stall = chain_info(&side).await.blocks + 3;
    write_control(&control, &format!("fork_seed=0\nstall_at={stall}"));
    tip_when(&side, |tip| tip == stall).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(chain_info(&side).await.blocks, stall, "still stalled");
    tip_when(&main, |tip| tip > stall).await;

    // Let go: back on its own seed, the tip is where its rate has taken it.
    write_control(&control, "");
    let moved = tip_when(&side, |tip| tip > stall).await;
    assert_ne!(hash_at(&main, moved).await, hash_at(&side, moved).await);
}

/// A control file over 4,096 bytes, with a wrong entry or that cannot be read fails each call
/// that reads it, `/ready` included, and the next good one answers again; other calls answer
/// all along.
#[tokio::test]
async fn a_bad_control_file_fails_the_calls_that_read_it() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let control = dir.path().join("control");
    // Exactly 4,096 bytes is read.
    let full = format!("start=11{}", " ".repeat(4_096 - 8));
    write_control(&control, &full);
    let fake = chain_fake("start=5", Some(&control), true).await;
    let health = fake.health.expect("a health endpoint");
    assert_eq!(chain_info(&fake).await.blocks, 11);

    let oversize = format!("{full} ");
    for (what, text) in [
        ("over 4,096 bytes", Some(&*oversize)),
        ("a wrong entry", Some("start=x")),
        ("missing", None),
    ] {
        match text {
            Some(text) => write_control(&control, text),
            None => std::fs::remove_file(&control).expect("remove the control file"),
        }
        for method in ["getblockchaininfo", "getinfo", "getblockhash"] {
            let failed = within(fake.client.call::<Value>(method, json!([1]))).await;
            assert!(
                matches!(failed, Err(RpcError::Rpc { code: -32000, .. })),
                "{what}: {method}: {failed:?}"
            );
        }
        assert_eq!(http_status(health, "/ready").await, 500, "{what}");
        assert_eq!(http_status(health, "/healthy").await, 200, "{what}");
        within(fake.client.call::<Value>("getmempoolinfo", json!([])))
            .await
            .unwrap_or_else(|err| panic!("{what}: getmempoolinfo: {err}"));
    }
    write_control(&control, "start=12");
    assert_eq!(chain_info(&fake).await.blocks, 12);
}

/// `/ready` answers 503 below `ready_at` and 200 from it.
#[tokio::test]
async fn ready_answers_200_from_the_ready_at_height() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let control = dir.path().join("control");
    write_control(&control, "");
    let fake = chain_fake("start=100,ready_at=105", Some(&control), true).await;
    let health = fake.health.expect("a health endpoint");
    for (text, status) in [
        ("", 503),
        ("start=104", 503),
        ("start=105", 200),
        ("start=104", 503),
        ("start=104,ready_at=104", 200),
    ] {
        write_control(&control, text);
        assert_eq!(http_status(health, "/ready").await, status, "{text:?}");
    }
}

/// The scripted chain adds no key to `fakegetcallcounts`, and its calls are counted as before.
#[tokio::test]
async fn the_call_counts_keep_their_keys() {
    let fake = chain_fake("start=1,ready_at=0", None, true).await;
    hash_at(&fake, 1).await;
    http_status(fake.health.expect("a health endpoint"), "/ready").await;
    let counts: Value = within(fake.client.call("fakegetcallcounts", json!([])))
        .await
        .expect("fakegetcallcounts");
    let mut keys: Vec<&str> = counts
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "getbestblockheightandhash",
            "getblock",
            "getblockchaininfo",
            "getblockhash",
            "getdeprecationinfo",
            "getinfo",
            "getmempoolinfo",
            "getnodeaddresses",
            "getpeerinfo",
            "metrics",
            "ready",
            "unauthorized",
            "unknown",
        ]
    );
    assert_eq!(
        (&counts["getblockhash"], &counts["ready"]),
        (&json!(1), &json!(1))
    );
}

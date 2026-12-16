//! The Overview's common range (docs/MULTI-NODE.md, "Overview"): asked for on demand, never on a
//! timer, each node's cost over the block range all of the network's nodes synced
//! (`compare_nodes`), so every figure covers the same blocks.

use launcher_types::history::{CompareReply, MIN_COMPARED_BLOCKS, NodeRange};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::AppState,
    format::{bytes, cores_number, rough_duration, thousands},
};

const COLUMNS: [&str; 6] = [
    "Node",
    "Blocks",
    "CPU-s per 1,000",
    "Written · net in per block",
    "Wall · running",
    "Load beside it",
];

/// A comparison's caption, and a row per node, named by `name`: its own two rows' heights, then
/// its costs over them, "—" where they were not measured.
pub fn common(reply: &CompareReply, name: impl Fn(&str) -> String) -> (String, Vec<Vec<String>>) {
    let caption = match reply.range {
        None => "No range: a node named has no height yet.".to_owned(),
        Some((lo, hi)) if hi < lo => "The nodes have no block in common.".to_owned(),
        Some((lo, hi)) if hi - lo < MIN_COMPARED_BLOCKS => format!(
            "Blocks {} to {}: under {} blocks in common, so no figures.",
            thousands(lo.into()),
            thousands(hi.into()),
            thousands(MIN_COMPARED_BLOCKS.into())
        ),
        Some((lo, hi)) => format!(
            "Blocks {} to {}, which every node synced.",
            thousands(lo.into()),
            thousands(hi.into())
        ),
    };
    let row = |n: &NodeRange| {
        let blocks = f64::from(n.heights.1.saturating_sub(n.heights.0)).max(1.0);
        let dash = || "—".to_owned();
        // Casts: bytes and seconds below 2^53, exact in an f64; `as` saturates the quotient.
        let per =
            |v: Option<u64>| v.map_or_else(dash, |v| bytes((v as f64 / blocks).round() as u64));
        let secs = |v: Option<u64>| {
            v.map_or_else(dash, |v| rough_duration(std::time::Duration::from_secs(v)))
        };
        let load = match (n.sibling_cores, n.elsewhere_cores) {
            (Some(s), Some(e)) => format!(
                "+{} cores from your other nodes · +{} elsewhere",
                cores_number(s),
                cores_number(e)
            ),
            _ => dash(),
        };
        vec![
            name(&n.node),
            format!(
                "{} to {}",
                thousands(n.heights.0.into()),
                thousands(n.heights.1.into())
            ),
            n.cpu_secs
                .map_or_else(dash, |c| format!("{:.1}", c * 1_000.0 / blocks)),
            format!("{} · {}", per(n.written), per(n.net_in)),
            format!("{} · {}", secs(n.wall_secs), secs(n.up_secs)),
            load,
        ]
    };
    (caption, reply.nodes.iter().map(row).collect())
}

/// Compares the network's nodes over the blocks all of them synced, when asked.
#[component]
pub fn CommonRange() -> impl IntoView {
    let state = AppState::get();
    let reply = RwSignal::new(None::<CompareReply>);
    let ask = move |_| {
        let ids: Vec<String> = untrack(|| state.scoped_nodes())
            .iter()
            .map(|n| n.id().to_string())
            .collect();
        spawn_local(async move {
            match api::compare_nodes(&ids).await {
                Ok(answer) => reply.set(Some(answer)),
                Err(error) => state.report("Comparing the nodes", Err(error)),
            }
        });
    };
    let name = move |id: &str| {
        let nodes = state.nodes.get_untracked();
        let node = nodes.iter().find(|n| n.id().as_str() == id);
        node.map_or_else(
            || id.to_owned(),
            |n| n.info.with_untracked(|info| info.name.clone()),
        )
    };
    let shown = move || {
        let (caption, rows) = reply.with(|r| Some(common(r.as_ref()?, name)))?;
        let cell = |text| view! { <td>{text}</td> };
        let row =
            |cells: Vec<String>| view! { <tr>{cells.into_iter().map(cell).collect_view()}</tr> };
        Some(view! {
            <p class="muted">{caption}</p>
            <div class="table-scroll"><table class="chart-table">
                <thead><tr>{COLUMNS.map(|c| view! { <th scope="col">{c}</th> }).collect_view()}</tr></thead>
                <tbody>{rows.into_iter().map(row).collect_view()}</tbody>
            </table></div>
        })
    };
    view! {
        <section class="card overview-table overview-wide" aria-labelledby="overview-common">
            <h3 id="overview-common">"Over the same blocks"</h3>
            <p class="muted">"Each node's cost over the block range all of them synced, from its stored history: it reads every stored row, so it is asked only here."</p>
            <button type="button" on:click=ask>"Compare"</button>
            {shown}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row per node over its own two rows' heights, "—" for what was not measured; under
    /// 10,000 blocks the caption says why there are no figures.
    #[test]
    fn the_common_range_reads_each_nodes_cost_per_block() {
        let node = |id: &str, cpu| NodeRange {
            node: id.into(),
            heights: (100_000, 200_000),
            cpu_secs: cpu,
            written: Some(25_000_000_000),
            net_in: None,
            wall_secs: Some(36_000),
            up_secs: Some(30_000),
            sibling_cores: Some(1.0),
            elsewhere_cores: Some(0.5),
        };
        let reply = CompareReply {
            range: Some((100_000, 200_000)),
            nodes: vec![node("zebrad-a", Some(5_000.0)), node("zakura-b", None)],
        };
        let (caption, rows) = common(&reply, |id| id.to_uppercase());
        assert_eq!(
            caption,
            "Blocks 100,000 to 200,000, which every node synced."
        );
        assert_eq!(
            rows[0],
            [
                "ZEBRAD-A",
                "100,000 to 200,000",
                "50.0",
                "250.0 kB · —",
                "10 h · 8 h",
                "+1.0 cores from your other nodes · +0.5 elsewhere"
            ]
        );
        assert_eq!(rows[1][2], "—");
        let short = CompareReply {
            range: Some((100, 9_000)),
            nodes: vec![],
        };
        assert_eq!(
            common(&short, |id| id.to_owned()).0,
            "Blocks 100 to 9,000: under 10,000 blocks in common, so no figures."
        );
        let none = CompareReply::default();
        assert_eq!(
            common(&none, |id| id.to_owned()).0,
            "No range: a node named has no height yet."
        );
    }
}

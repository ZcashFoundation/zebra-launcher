//! The map card (docs/PEERS.md#the-map-card): the compared sets by place, at the 1° cells and
//! countries the backend found in its GeoIP table, and the reachable nodes and the block origins
//! while Network crawling is on, with the block list ([`super::blocks`]). The land is Natural
//! Earth's, drawn by `scripts/land-path.py` in the Equal Earth view of [`xy`]; the colours are
//! the theme's.

use std::{cmp::Reverse, collections::BTreeMap, fmt::Write, time::Duration, time::UNIX_EPOCH};

use launcher_types::{
    Network, OpenTarget,
    map::{
        Country, CrawlLayer, CrawlWait, GeoCmd, GeoFail, GeoState, MapLayer, Origin, Origins, Seen,
        xy,
    },
    peers::PeerSetKind,
};
use leptos::{prelude::*, task::spawn_local};
use wasm_bindgen::JsCast;

use super::{PeersPage, blocks::BlockList, chosen};
use crate::{
    api, app::AppState, backend, charts::Range, clock, format::bytes, pages::dashboard::ask_while,
};
use launcher_types::thousands;

/// Natural Earth's 110 m land as one path of the 1000 × 487 view.
const LAND: &str = include_str!("land.path");
/// How near the pointer a dot is found, in pixels on screen.
const NEAR: f64 = 10.0;
/// The layers, a path each: connected peers, book entries seen within 24 h and older, reachable
/// nodes, block origins; with the legend's label and the class that draws them.
const LAYERS: [(&str, &str); 5] = [
    ("connected peers", "map-now"),
    ("seen within 24 h", "map-day"),
    ("older or no time", "map-older"),
    ("reachable nodes", "map-reachable"),
    ("block origins", "map-origins"),
];
/// The blocks the page holds, as Origins does; it asks for those added since every 10 s.
const KEEP: usize = 1_000;
const ORIGINS_EVERY: Duration = Duration::from_secs(10);
/// How long after its first announcement a block still pulses when drawn: Origins adds it 10 to
/// 20 s after that, and the page asks every 10 s.
const FRESH: Duration = Duration::from_secs(60);
/// The one row of the card while Zeal has no GeoIP database, beside its button; [`ABSENT`] is
/// its tooltip.
const ABSENT_LINE: &str = "downloads 84 MB";
const ABSENT: &str = "Downloads DB-IP City Lite once (84 MB, CC BY 4.0). Addresses are looked up where Zeal runs and are never sent anywhere.";
const NO_CRAWL: &str = "Turn on Network crawling in Zeal settings";
/// [`NO_CRAWL`] where headless.toml sets crawling.
const NO_CRAWL_FILE: &str = "Network crawling is off in headless.toml ([map] crawl)";
/// The collapsed card's row where headless.toml's `[map] geoip` fetches the table itself.
const GEOIP_FILE: &str = "Map: Zeal downloads the GeoIP table (headless.toml's [map] geoip)";
const ONLY_MAINNET: &str = "Network crawling covers Mainnet only";
const NOTHING: &str = "No peers to place yet";
/// The crawl's first pass lasts until its first reprobes, 6 h after crawling started.
const FIRST_PASS: u64 = 6 * 3_600;

/// A cell's entries by layer, and the countries placed in it, each with its layer.
#[derive(Clone, Debug, Default, PartialEq)]
struct Spot {
    cell: u16,
    countries: Vec<(Country, usize)>,
    counts: [u32; 5],
}

/// The map's entries by cell: those in the sets of the `chosen` nodes (a count whose mask has
/// one of them, as `project` narrows a mask), the crawl's reachable nodes, and the `blocks`.
fn spots(layer: &MapLayer, chosen: u8, blocks: &[Origin]) -> Vec<Spot> {
    let at = |seen| match seen {
        Seen::Now => 0,
        Seen::Day => 1,
        Seen::Older => 2,
    };
    let peers = layer.peers.iter().filter(|count| count.mask & chosen != 0);
    let peers = peers.map(|count| (count.place, at(count.seen), count.count));
    let reachable = layer.crawl.iter().flat_map(|crawl| &crawl.reachable);
    let reachable = reachable.map(|&(place, count)| (place, 3, count));
    let blocks = blocks.iter().filter_map(|block| Some((block.place?, 4, 1)));
    let mut cells = BTreeMap::<u16, Spot>::new();
    for (place, at, count) in peers.chain(reachable).chain(blocks) {
        let spot = cells.entry(place.cell).or_default();
        spot.cell = place.cell;
        spot.counts[at] = spot.counts[at].saturating_add(count);
        if !spot.countries.contains(&(place.country, at)) {
            spot.countries.push((place.country, at));
        }
    }
    cells.into_values().collect()
}

/// The layers shown: the age buckets the legend has not `hidden`, and the reachable nodes and the
/// block origins while their toggle is on and crawling is.
fn shown(hidden: [bool; 3], [reachable, origins]: [bool; 2], crawling: bool) -> [bool; 5] {
    let [now, day, older] = hidden.map(|hidden| !hidden);
    [now, day, older, reachable && crawling, origins && crawling]
}

/// A dot's radius for `count` entries.
fn radius(count: u32) -> f64 {
    (2.0 + 1.2 * f64::from(count).sqrt()).min(10.0)
}

/// One path per layer, empty when it is not `shown`: a circle of two arcs at each spot with
/// entries in it.
fn paths(spots: &[Spot], shown: [bool; 5]) -> [String; 5] {
    let mut paths = <[String; 5]>::default();
    for spot in spots {
        let (x, y) = xy(spot.cell);
        let layers = paths.iter_mut().zip(spot.counts).zip(shown);
        for ((path, count), _) in layers.filter(|((_, count), shown)| *count > 0 && *shown) {
            let (r, x) = (radius(count), f64::from(x));
            let (arc, l, w) = (format!("a{r:.1} {r:.1} 0 1 0"), x - r, 2.0 * r);
            _ = write!(path, "M{l:.1} {y:.1}{arc} {w:.1} 0{arc} -{w:.1} 0");
        }
    }
    paths
}

/// The cell of the spot nearest `(x, y)` of the view with an entry in a `shown` layer, if it is
/// within `reach`.
fn nearest(spots: &[Spot], shown: [bool; 5], (x, y): (f64, f64), reach: f64) -> Option<u16> {
    let visible = |spot: &&Spot| (spot.counts.iter().zip(shown)).any(|(&n, shown)| n > 0 && shown);
    let far = |spot: &Spot| {
        let (spot_x, spot_y) = xy(spot.cell);
        (f64::from(spot_x) - x).hypot(f64::from(spot_y) - y)
    };
    let near = (spots.iter().filter(visible)).map(|spot| (far(spot), spot.cell));
    let near = near.filter(|(far, _)| *far <= reach);
    near.min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, cell)| cell)
}

/// A spot's tooltip: the countries of its `shown` layers, then its entries in each; none when it
/// has none there, as a dot the legend or a chip hid under the resting pointer.
fn tip(spot: &Spot, shown: [bool; 5]) -> Option<(String, Vec<String>)> {
    let mut countries = Vec::<String>::new();
    for &(code, _) in spot.countries.iter().filter(|(_, at)| shown[*at]) {
        countries.extend(Some(code.into()).filter(|code| !countries.contains(code)));
    }
    let rows = (LAYERS.iter().zip(spot.counts).zip(shown))
        .filter(|((_, count), shown)| *count > 0 && *shown)
        .map(|(((label, _), count), _)| format!("{label}: {}", thousands(count)));
    let rows: Vec<String> = rows.collect();
    (!rows.is_empty()).then(|| (countries.join(", "), rows))
}

/// `held` with `new`, the answer to `since`, laid over it when `since` is `held`'s `at` (0 for
/// none): its blocks first, [`KEEP`] at most, and its counts. An answer to an older ask is dropped.
fn merge(held: &mut Origins, since: u64, mut new: Origins) {
    if held.at == since {
        new.blocks.append(&mut held.blocks);
        new.blocks.truncate(KEEP);
        *held = new;
    }
}

/// The `held` blocks first announced within `range` of `now` (since the epoch), newest first.
fn in_range(held: &[Origin], range: Range, now: Duration) -> Vec<Origin> {
    let span = range.span().unwrap_or(Duration::MAX);
    let fresh = |block: &&Origin| now.saturating_sub(Duration::from_millis(block.at)) <= span;
    let mut blocks: Vec<Origin> = held.iter().filter(fresh).cloned().collect();
    blocks.sort_by_key(|block| Reverse(block.at));
    blocks
}

/// The newest placed block's marks, keyed by its time so a new block draws new ones: a pulse
/// that grows and fades once in 1.2 s (styles) while it is [`FRESH`] at `now` (since the epoch)
/// and motion is not `reduced`, and a static ring.
fn marks(blocks: &[Origin], reduced: bool, now: Duration) -> Vec<(&'static str, u64, u16)> {
    let Some((at, cell)) = blocks.iter().find_map(|b| Some((b.at, b.place?.cell))) else {
        return Vec::new();
    };
    let fresh = now.saturating_sub(Duration::from_millis(at)) < FRESH;
    let pulse = (fresh && !reduced).then_some(("map-pulse", at, cell));
    pulse.into_iter().chain([("map-ring", at, cell)]).collect()
}

/// What the GeoIP job says above the map, with its button's label and command.
fn geo_line(state: &GeoState) -> (String, Option<(&'static str, GeoCmd)>) {
    let kind = |kind| match kind {
        GeoFail::Network => "network",
        GeoFail::NotFound => "not found",
        GeoFail::NotYetPublished => "not yet published",
        GeoFail::TooLarge => "too large",
        GeoFail::Invalid => "invalid file",
        GeoFail::Disk => "disk",
    };
    match *state {
        GeoState::Absent => (
            ABSENT_LINE.into(),
            Some(("Show peers on a map", GeoCmd::Fetch)),
        ),
        GeoState::Fetching { done, total } => {
            let of = total.map_or(String::new(), |total| format!(" of {}", bytes(total)));
            let text = format!("Downloading DB-IP City Lite: {}{of}", bytes(done));
            (text, Some(("Cancel", GeoCmd::Cancel)))
        }
        GeoState::Building => ("Preparing the map (a few seconds)".into(), None),
        GeoState::Ready { newer: false } => (String::new(), None),
        GeoState::Ready { newer: true } => (
            "A newer GeoIP month is available".into(),
            Some(("Update", GeoCmd::Fetch)),
        ),
        GeoState::Failed { kind: fail } => (
            format!("The GeoIP download failed: {}", kind(fail)),
            Some(("Retry", GeoCmd::Fetch)),
        ),
    }
}

/// Why the crawl's toggles are off while a report has no crawl: the setting is off, where
/// headless.toml sets it when `file`, or it is on and the network is not Mainnet; on Mainnet the
/// crawl's first view is on its way.
fn crawl_off(on: bool, file: bool, network: Network) -> Option<&'static str> {
    let other = (network != Network::Mainnet).then_some(ONLY_MAINNET);
    let off = if file { NO_CRAWL_FILE } else { NO_CRAWL };
    (!on).then_some(off).or(other)
}

/// The crawl's lines: paused by the daily budget, waiting for the own nodes, or in its first
/// pass, then the listener.
fn crawl_lines(crawl: &CrawlLayer) -> Vec<String> {
    let found = thousands(crawl.current.saturating_add(crawl.behind));
    let first = crawl.at.saturating_sub(crawl.cost.since) < FIRST_PASS;
    let state = match (crawl.cost.paused, crawl.waiting) {
        (true, _) => Some("Paused: daily budget, resumes at 00:00 UTC".to_owned()),
        (false, Some(CrawlWait::NoOwnPeers)) => {
            Some("Paused: waiting for a running Mainnet node's peer list".to_owned())
        }
        (false, Some(CrawlWait::PeerSetsBuilding)) => {
            Some("Waiting: the own nodes are building their peer sets".to_owned())
        }
        (false, None) => first.then(|| format!("Crawling: first pass, {found} found")),
    };
    let [open, _, eligible] = crawl.sample;
    let listening = format!("Listening to {open} of {eligible} eligible");
    state.into_iter().chain([listening]).collect()
}

/// The legend's counts of the reachable nodes and the range's blocks: every one, with those that
/// have no place (before a GeoIP table, or with no row in it), which no dot shows.
fn crawl_counts(crawl: &CrawlLayer, blocks: &[Origin]) -> [String; 2] {
    let reachable = u64::from(crawl.current) + u64::from(crawl.behind);
    // One u32 count per place, and far fewer than 2^32 places: the sum fits.
    let placed: u64 = crawl.reachable.iter().map(|&(_, n)| u64::from(n)).sum();
    let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    let unplaced = count(blocks.iter().filter(|block| block.place.is_none()).count());
    let reachable = (reachable, reachable.saturating_sub(placed));
    [reachable, (count(blocks.len()), unplaced)].map(|(all, unplaced)| {
        let unplaced = (unplaced > 0).then(|| format!(" ({} not placed)", thousands(unplaced)));
        format!("{}{}", thousands(all), unplaced.unwrap_or_default())
    })
}

/// The crawler's cost (docs/MAP.md, "What it costs"): today's bytes against the daily budget, the
/// rest since crawling started.
pub(crate) fn cost_line(crawl: &CrawlLayer) -> String {
    let cost = crawl.cost;
    let secs = crawl.at.saturating_sub(cost.since).max(1);
    // f64 rounds past 2^53 ms of CPU or seconds of a run, so a share stays exact.
    let cpu = cost.cpu_ms as f64 / (secs as f64 * 10.0);
    let listening = crawl.sample[0];
    let probes = cost.open.saturating_sub(listening);
    let dials = thousands(cost.dials.saturating_mul(3_600) / secs);
    let (sent, got) = (bytes(cost.bytes_out), bytes(cost.bytes_in));
    let asked = thousands(cost.asked);
    format!(
        "P2P thread: {cpu:.3} % CPU · {got} in, {sent} out today (budget 100 MB) · {probes} + \
         {listening} connections · {dials} dials/h · {asked} requests from nodes, since crawling \
         started"
    )
}

/// The map card of the page's report, under its chips and set.
#[component]
pub(super) fn MapCard(
    page: PeersPage,
    network: Signal<Network>,
    banner: RwSignal<Option<String>>,
) -> impl IntoView {
    let layer = Memo::new(move |_| {
        let report = page.report.read();
        let (set, report) = report.as_ref()?;
        Some((*set, report.map.clone()?, chosen(report, &page.off.read())))
    });
    let (hidden, reachable) = (RwSignal::new([false; 3]), RwSignal::new(true));
    let origins = RwSignal::new(true);
    let crawl = move || layer.with(|held| Some(held.as_ref()?.1.crawl.as_ref()?.clone()));
    let crawling = move || layer.with(|held| held.as_ref().is_some_and(|l| l.1.crawl.is_some()));
    let (settings, now) = (AppState::get().settings, AppState::get().now);
    let owns = AppState::get().owns;
    // Fetch and Cancel write the server's GeoIP table, which a website viewer may not, and which
    // headless.toml's `[map] geoip` keeps current itself (Cancel would be refused).
    let may_fetch = move || backend::can_write() && !owns.with(|owns| owns.geoip);
    let on = move || settings.with(|s| s.as_ref().is_some_and(|s| s.crawl_network));
    // The network whose block origins the page shows and asks for every 10 s: each ask is for
    // those added since the last answer.
    let wanted = Memo::new(move |_| {
        let asked = page.wanted.with(Option::is_some) && origins.get() && crawling() && on();
        asked.then(|| network.get())
    });
    let held = RwSignal::new(Origins::default());
    let ask = move |&network: &Network| {
        let since = held.with_untracked(|held| held.at);
        spawn_local(async move {
            match page.failed(2, api::get_origins(network, since).await) {
                Ok(new) if wanted.try_get_untracked().flatten() == Some(network) => {
                    _ = held.try_update(|held| merge(held, since, new));
                }
                Ok(_) | Err(None) => {}
                Err(Some(error)) => banner.set(Some(format!("Reading the block origins: {error}"))),
            }
        })
    };
    // A new network or a new start asks for all of them again.
    let first = move |network: &Network| _ = (held.set(Origins::default()), ask(network));
    ask_while(wanted, ORIGINS_EVERY, first, ask);
    let blocks = Memo::new(move |_| {
        let now = now.get().duration_since(UNIX_EPOCH).unwrap_or_default();
        held.with(|held| in_range(&held.blocks, page.range.get(), now))
    });
    let first_by = Signal::derive(move || held.with(|held| held.first_by));
    let all = Memo::new(move |_| {
        let held = layer.read();
        let spots = |(_, layer, chosen): &(_, _, u8)| blocks.with(|b| spots(layer, *chosen, b));
        held.as_ref().map_or_else(Vec::new, spots)
    });
    let shown =
        Memo::new(move |_| shown(hidden.get(), [reachable.get(), origins.get()], crawling()));
    let hover = RwSignal::new(None::<u16>);
    let send = move |cmd| {
        spawn_local(async move {
            match api::geoip(cmd).await {
                // The report then shows the job: a page gone since asks nothing.
                Ok(()) => _ = (page.quick.try_get_value()).map(|q| page.ask_report(banner, q.0)),
                Err(error) => banner.set(Some(format!("The GeoIP download: {error}"))),
            }
        })
    };
    let open = move |target| {
        spawn_local(async move {
            if let Err(error) = api::open_path(target, None).await {
                banner.set(Some(error.to_string()));
            }
        })
    };
    let locate = move |ev: web_sys::PointerEvent| {
        let svg = ev.current_target().and_then(|svg| svg.dyn_into().ok());
        let Some(rect) = svg.map(|svg: web_sys::Element| svg.get_bounding_client_rect()) else {
            return;
        };
        // The svg keeps its view's aspect, so one scale serves both axes.
        let scale = 1_000.0 / rect.width().max(1.0);
        let x = (f64::from(ev.client_x()) - rect.left()) * scale;
        let y = (f64::from(ev.client_y()) - rect.top()) * scale;
        let cell =
            all.with_untracked(|all| nearest(all, shown.get_untracked(), (x, y), NEAR * scale));
        if hover.get_untracked() != cell {
            hover.set(cell);
        }
    };
    let tooltip = move || {
        let cell = hover.get()?;
        let spot = all.with(|all| all.iter().find(|spot| spot.cell == cell).cloned())?;
        let ((countries, rows), (x, y)) = (tip(&spot, shown.get())?, xy(cell));
        let side = if x > 500.0 { "left" } else { "right" };
        let row = |row| view! { <div class="chart-tooltip-row">{row}</div> };
        Some(view! {
            <div class=format!("chart-tooltip chart-tooltip-{side}")
                style:left=format!("{:.1}%", x / 10.0) style:top=format!("{:.1}%", y / 4.87)>
                <div class="chart-tooltip-time">{countries}</div>
                {rows.into_iter().map(row).collect_view()}
            </div>
        })
    };
    let drawn = move || {
        let paths = all.with(|all| paths(all, shown.get()));
        let path = |(d, (_, class)): (String, (&str, &'static str))| {
            (!d.is_empty()).then(move || view! { <path class=class d=d /> })
        };
        let layers = paths.into_iter().zip(LAYERS);
        layers.filter_map(path).collect_view()
    };
    let marks = move || {
        let query = window().match_media("(prefers-reduced-motion: reduce)");
        let reduced = query.ok().flatten().is_some_and(|query| query.matches());
        // The wall clock: a page shown again holds its own clock for up to 2 s.
        let now = clock::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let marks = shown.get()[4].then(|| blocks.with(|blocks| marks(blocks, reduced, now)));
        marks.unwrap_or_default()
    };
    let mark = |(class, _, cell)| {
        let (x, y) = xy(cell);
        view! { <circle class=class cx=x cy=y r="12" /> }
    };
    let swatch = |class| view! { <svg class="map-swatch" viewBox="0 0 12 12"><circle class=class cx="6" cy="6" r="4" /></svg> };
    let legend = move || {
        let held = layer.with(|held| held.as_ref().map(|l| (l.0, l.1.unplaced, l.1.trimmed)));
        let (set, unplaced, trimmed) = held?;
        let connected = set == PeerSetKind::Connected;
        let ages: &[usize] = if connected { &[0] } else { &[1, 2] };
        let age = move |&at: &usize| {
            let (label, class) = LAYERS[at];
            // A spot per cell, of a u32 count each: the sum fits.
            let total: u64 = all.with(|all| all.iter().map(|s| u64::from(s.counts[at])).sum());
            let toggle = move |_| hidden.update(|hidden| hidden[at] = !hidden[at]);
            view! {
                <button type="button" class="map-key" aria-pressed=move || (!hidden.get()[at]).to_string()
                    on:click=toggle>{swatch(class)}{label}" "{thousands(total)}</button>
            }
        };
        let shown = shown.get();
        let counts = crawl().map(|crawl| blocks.with(|blocks| crawl_counts(&crawl, blocks)));
        let crawl = [3, 4].map(|at| {
            let ((label, class), count) = (LAYERS[at], counts.as_ref()?[at - 3].clone());
            shown[at].then(|| view! { <span>{swatch(class)}{label}" "{count}</span> })
        });
        let unplaced = format!("not placed: {}", thousands(unplaced));
        let trimmed = (trimmed > 0).then(|| format!(", {} more not drawn", thousands(trimmed)));
        let ages = ages.iter().map(age).collect_view();
        Some(view! { {ages} {crawl} <span>{unplaced}{trimmed}</span> })
    };
    let geo = move || {
        let geo = layer.with(|held| Some(held.as_ref()?.1.geo.clone()))?;
        let (text, button) = geo_line(&geo);
        // The line before any table tells of a Fetch, which a website viewer does not have.
        let told = may_fetch() || geo != GeoState::Absent;
        // With no size known the bar has no value either, so it runs without one.
        let progress = match geo {
            GeoState::Fetching { done, total } => {
                Some(view! { <progress max=total value=total.map(|_| done) /> })
            }
            _ => None,
        };
        let button = button.filter(|_| may_fetch()).map(|(label, cmd)| {
            view! { <button type="button" on:click=move |_| send(cmd)>{label}</button> }
        });
        let any = (told && !text.is_empty()) || button.is_some();
        any.then(|| view! { <p class="map-state">{progress}{button}" "{text}</p> })
    };
    let notes = move || {
        let empty = layer.with(|held| {
            let layer = &held.as_ref()?.1;
            Some(layer.month.is_some() && layer.peers.is_empty() && layer.unplaced == 0)
        });
        let crawl_lines = crawl().map(|crawl| crawl_lines(&crawl)).unwrap_or_default();
        let nothing = (empty == Some(true)).then(|| NOTHING.to_owned());
        let line = |line| view! { <p class="muted">{line}</p> };
        let lines = nothing.into_iter().chain(crawl_lines);
        lines.map(line).collect_view()
    };
    let toggle = move |label: &'static str, on: RwSignal<bool>| {
        view! {
            <label><input type="checkbox" prop:checked=move || on.get() disabled=move || !crawling()
                on:change=move |_| on.update(|on| *on = !*on) />" "{label}</label>
        }
    };
    let month =
        move || layer.with(|held| Some(format!(" · GeoIP {}", held.as_ref()?.1.month.as_ref()?)));
    // Without a GeoIP database nothing can be placed: the card is one row with its button.
    let absent =
        move || layer.with(|held| held.as_ref().is_some_and(|l| l.1.geo == GeoState::Absent));
    let collapsed = move || {
        let fetch = may_fetch().then(|| {
            view! { <button type="button" on:click=move |_| send(GeoCmd::Fetch)>"Show peers on a map"</button> }
        });
        let text = if fetch.is_some() {
            ABSENT_LINE
        } else if owns.with(|owns| owns.geoip) {
            GEOIP_FILE
        } else {
            "Map: no GeoIP database yet"
        };
        view! {
            <section class="card peers-card map-card map-card-collapsed">
                <p class="map-state" title=ABSENT>{fetch}" "<span class="muted">{text}</span></p>
            </section>
        }
    };
    view! {
        <Show when=move || !absent() fallback=collapsed>
        <section class="card peers-card map-card">
            <div class="peers-head">
                <h2>"Map"</h2>
                <div class="map-toggles">
                    {toggle("Reachable nodes", reachable)} {toggle("Block origins", origins)}
                    {move || {
                        let file = owns.with(|owns| owns.crawl);
                        let off = (!crawling()).then(|| crawl_off(on(), file, network.get())).flatten();
                        off.map(|why| view! { <span class="muted">{why}</span> })
                    }}
                </div>
            </div>
            {geo}
            {notes}
            <div class="map-plot" on:pointerleave=move |_| hover.set(None)>
                <svg viewBox="0 0 1000 487" role="img" on:pointermove=locate
                    aria-label="World map of the peers by place; the legend below counts them">
                    <defs>
                        <pattern id="map-hatch" width="4" height="4" patternUnits="userSpaceOnUse">
                            <path class="map-hatch" d="M-1,1l2,-2M0,4l4,-4M3,5l2,-2" />
                        </pattern>
                    </defs>
                    <path class="map-land" d=LAND />
                    {drawn}
                    <For each=marks key=|&(class, at, _)| (class, at) children=mark />
                </svg>
                <div class="chart-tooltip-layer" role="status">{tooltip}</div>
            </div>
            <p class="peers-counts">{legend}</p>
            <p class="map-foot muted">
                "IP Geolocation by "
                <button type="button" class="link" on:click=move |_| open(OpenTarget::DbIp)>"DB-IP"</button>
                " (" <button type="button" class="link" on:click=move |_| open(OpenTarget::CcBy)>"CC BY 4.0"</button>
                "), reduced to 1° cells by Zeal · Land: Natural Earth" {month}
            </p>
            {move || crawl().map(|crawl| view! { <p class="map-foot muted">{cost_line(&crawl)}</p> })}
            {move || shown.get()[4].then(|| view! { <BlockList blocks first_by /> })}
        </section>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::{
        NodeKind,
        map::{MapCount, P2pCost, Place, cell},
    };

    use super::*;

    fn place(lat: f64, lon: f64, country: &[u8; 2]) -> Place {
        Place {
            cell: cell(lat, lon),
            country: Country(*country),
        }
    }

    fn count(place: Place, mask: u8, seen: Seen, count: u32) -> MapCount {
        MapCount {
            place,
            mask,
            seen,
            count,
        }
    }

    fn crawl(at: u64, since: u64, paused: bool) -> CrawlLayer {
        CrawlLayer {
            at,
            reachable: vec![(place(52.4, 4.9, b"NL"), 7)],
            known: 1_200,
            current: 90,
            behind: 12,
            implementations: [60, 40, 2, 0],
            sample: [6, 8, 31],
            cost: P2pCost {
                since,
                cpu_ms: 720,
                bytes_in: 2_500_000,
                bytes_out: 600_000,
                dials: 500,
                open: 9,
                asked: 14,
                paused,
            },
            waiting: None,
        }
    }

    /// A layer of 2 nodes' sets: Amsterdam in node 0's, Berlin in node 1's, Paris in both, and in
    /// Paris's cell a Belgian entry too; the crawl's when `crawling`.
    fn layer(crawling: bool) -> MapLayer {
        let (amsterdam, berlin, paris) = (
            place(52.4, 4.9, b"NL"),
            place(52.5, 13.4, b"DE"),
            place(48.9, 2.4, b"FR"),
        );
        let belgian = Place {
            country: Country(*b"BE"),
            ..paris
        };
        MapLayer {
            geo: GeoState::Ready { newer: false },
            month: Some("2026-12".into()),
            peers: vec![
                count(amsterdam, 0b01, Seen::Day, 4),
                count(berlin, 0b10, Seen::Older, 9),
                count(paris, 0b11, Seen::Day, 1),
                count(belgian, 0b01, Seen::Older, 2),
            ],
            unplaced: 3,
            trimmed: 0,
            crawl: crawling.then(|| crawl(10_000, 9_000, false)),
        }
    }

    /// The land lies in the view as `xy` places the cells: inside the 1000 × 487 box, with
    /// Antarctica on the pole line, the bottom row's.
    #[test]
    fn the_land_lies_in_the_view_as_cells_do() {
        let (mut low, mut high) = ((i64::MAX, i64::MAX), (0, 0));
        for ring in LAND.trim().split('z').filter(|ring| !ring.is_empty()) {
            let (start, steps) = ring[1..]
                .split_once('l')
                .expect("each ring moves, then lines");
            let numbers = |text: &str| {
                let text = text.replace('-', " -");
                let parse = |n: &str| n.parse::<i64>().expect("whole pixels");
                text.split_whitespace().map(parse).collect::<Vec<_>>()
            };
            let start = numbers(start);
            let mut at = (start[0], start[1]);
            for step in std::iter::once(&[0, 0][..]).chain(numbers(steps).chunks(2)) {
                at = (at.0 + step[0], at.1 + step[1]);
                low = (low.0.min(at.0), low.1.min(at.1));
                high = (high.0.max(at.0), high.1.max(at.1));
            }
        }
        assert_eq!((low, high), ((9, 2), (991, 487)));
        let (x, y) = xy(cell(-89.9, 0.0));
        assert!(x.round() == 501.0 && y.round() == 487.0, "the pole line");
    }

    /// A chip narrows each count's mask to the chosen nodes, as `project` does: a count is drawn
    /// when one of its nodes is chosen, and the cells gather their counts and countries.
    #[test]
    fn the_chips_project_the_masks() {
        let layer = layer(false);
        let both = spots(&layer, 0b11, &[]);
        assert_eq!(both.len(), 3);
        let paris = both.iter().find(|spot| spot.cell == cell(48.9, 2.4));
        let paris = paris.expect("Paris's cell");
        assert_eq!(paris.counts, [0, 1, 2, 0, 0]);
        let fr_be = [(Country(*b"FR"), 1), (Country(*b"BE"), 2)];
        assert_eq!(paris.countries, fr_be);
        let node_1 = spots(&layer, 0b10, &[]);
        let counts: Vec<_> = node_1.iter().map(|spot| (spot.cell, spot.counts)).collect();
        assert_eq!(
            counts,
            [
                (cell(48.9, 2.4), [0, 1, 0, 0, 0]),
                (cell(52.5, 13.4), [0, 0, 9, 0, 0])
            ]
        );
        assert!(spots(&layer, 0, &[]).is_empty(), "no chip on");
    }

    /// Each layer is one path, of a circle per cell with entries, at its centre and with its
    /// radius; the reachable nodes are drawn only while shown.
    #[test]
    fn each_layer_is_one_path_of_circles() {
        let all_spots = spots(&layer(true), 0b11, &[]);
        let all = shown([false; 3], [true, false], true);
        let drawn = paths(&all_spots, all);
        let circles = drawn.each_ref().map(|path| path.matches('M').count());
        assert_eq!(circles, [0, 2, 2, 1, 0]);
        let (x, y) = xy(cell(52.4, 4.9));
        let amsterdam = format!(
            "M{:.1} {y:.1}a4.4 4.4 0 1 0 8.8 0a4.4 4.4 0 1 0 -8.8 0",
            f64::from(x) - 4.4
        );
        assert!(drawn[1].contains(&amsterdam), "{}", drawn[1]);
        assert!(drawn[3].contains("a5.2 5.2"), "7 reachable: 2 + 1.2·√7");
        assert_eq!(
            (radius(1), radius(100), radius(u32::MAX)),
            (3.2, 10.0, 10.0)
        );
        let quiet = paths(&all_spots, shown([false; 3], [true, false], false));
        assert!(quiet[3].is_empty(), "crawling is off");
    }

    /// Clicking an age bucket hides it from the paths, the hover and the tooltip; the reachable
    /// nodes follow their toggle while crawling is on.
    #[test]
    fn the_legend_hides_an_age_bucket() {
        let spots = spots(&layer(true), 0b11, &[]);
        let older_hidden = shown([false, false, true], [false; 2], true);
        assert_eq!(older_hidden, [true, true, false, false, false]);
        let paths = paths(&spots, older_hidden);
        assert!(paths[2].is_empty() && paths[3].is_empty() && !paths[1].is_empty());
        let (x, y) = xy(cell(52.5, 13.4));
        let berlin = (f64::from(x), f64::from(y));
        assert_eq!(nearest(&spots, older_hidden, berlin, 10.0), None, "older");
        let all = shown([false; 3], [true, false], true);
        assert_eq!(nearest(&spots, all, berlin, 10.0), Some(cell(52.5, 13.4)));
        let paris = spots.iter().find(|spot| spot.cell == cell(48.9, 2.4));
        let paris = paris.expect("Paris's cell");
        let rows = ["seen within 24 h: 1", "older or no time: 2"].map(str::to_owned);
        assert_eq!(tip(paris, all), Some(("FR, BE".to_owned(), rows.to_vec())));
        let rows = vec!["seen within 24 h: 1".to_owned()];
        assert_eq!(tip(paris, older_hidden), Some(("FR".to_owned(), rows)));
        let berlin = spots.iter().find(|spot| spot.cell == cell(52.5, 13.4));
        let berlin = berlin.expect("Berlin's cell");
        assert_eq!(tip(berlin, older_hidden), None, "a hidden dot has no tip");
    }

    /// The legend counts every reachable node and every block of the range, with those no dot
    /// shows: before a GeoIP table the crawl places none of the nodes it found, and they still
    /// count (DESIGN-MAP §3.6).
    #[test]
    fn the_legend_counts_the_crawl_placed_or_not() {
        let mut before_a_table = crawl(10_000, 9_000, false);
        before_a_table.reachable.clear();
        let counts = crawl_counts(&before_a_table, &[block(1, None)]);
        assert_eq!(counts, ["102 (102 not placed)", "1 (1 not placed)"]);
        let paris = Some(place(48.9, 2.4, b"FR"));
        let blocks = [block(3, paris), block(2, None), block(1, paris)];
        let counts = crawl_counts(&crawl(10_000, 9_000, false), &blocks);
        assert_eq!(counts, ["102 (95 not placed)", "3 (1 not placed)"]);
        let mut all_placed = crawl(10_000, 9_000, false);
        (all_placed.current, all_placed.behind) = (5, 2);
        assert_eq!(crawl_counts(&all_placed, &blocks[..1]), ["7", "1"]);
    }

    /// The pointer finds the nearest cell within 10 px, and nothing farther.
    #[test]
    fn the_pointer_finds_the_nearest_cell_within_10_px() {
        let spots = spots(&layer(false), 0b11, &[]);
        let all = shown([false; 3], [false; 2], false);
        let (x, y) = xy(cell(52.4, 4.9));
        let (x, y) = (f64::from(x), f64::from(y));
        assert_eq!(
            nearest(&spots, all, (x + 6.0, y + 8.0), 10.0),
            Some(cell(52.4, 4.9))
        );
        assert_eq!(
            nearest(&spots, all, (x - 6.0, y - 8.1), 10.0),
            None,
            "10.06 px"
        );
        let (berlin_x, _) = xy(cell(52.5, 13.4));
        let between = (x + (f64::from(berlin_x) - x) * 0.4, y);
        assert_eq!(nearest(&spots, all, between, 10.0), Some(cell(52.4, 4.9)));
        assert_eq!(nearest(&[], all, (x, y), 10.0), None);
    }

    /// Every state of DESIGN-MAP §3.6 and of the crawl says what it is.
    #[test]
    fn every_state_has_its_text() {
        let text = |state| geo_line(&state);
        assert_eq!(
            text(GeoState::Absent),
            (
                ABSENT_LINE.into(),
                Some(("Show peers on a map", GeoCmd::Fetch))
            )
        );
        assert!(ABSENT.starts_with("Downloads DB-IP City Lite once (84 MB, CC BY 4.0)."));
        let fetching = GeoState::Fetching {
            done: 12_000_000,
            total: Some(84_542_583),
        };
        let fetching = text(fetching);
        assert_eq!(
            fetching.0,
            "Downloading DB-IP City Lite: 12.0 MB of 84.5 MB"
        );
        assert_eq!(fetching.1, Some(("Cancel", GeoCmd::Cancel)));
        let unknown = text(GeoState::Fetching {
            done: 0,
            total: None,
        });
        assert_eq!(unknown.0, "Downloading DB-IP City Lite: 0 bytes");
        assert_eq!(
            text(GeoState::Building),
            ("Preparing the map (a few seconds)".into(), None)
        );
        assert_eq!(
            text(GeoState::Ready { newer: false }),
            (String::new(), None)
        );
        let newer = text(GeoState::Ready { newer: true });
        assert_eq!(newer.1, Some(("Update", GeoCmd::Fetch)));
        let kinds = [
            (GeoFail::Network, "network"),
            (GeoFail::NotFound, "not found"),
            (GeoFail::NotYetPublished, "not yet published"),
            (GeoFail::TooLarge, "too large"),
            (GeoFail::Invalid, "invalid file"),
            (GeoFail::Disk, "disk"),
        ];
        for (kind, words) in kinds {
            let failed = text(GeoState::Failed { kind });
            assert_eq!(failed.0, format!("The GeoIP download failed: {words}"));
            assert_eq!(failed.1, Some(("Retry", GeoCmd::Fetch)));
        }
        assert_eq!(NOTHING, "No peers to place yet");
        assert_eq!(crawl_off(false, false, Network::Mainnet), Some(NO_CRAWL));
        assert_eq!(NO_CRAWL, "Turn on Network crawling in Zeal settings");
        // Where headless.toml sets crawling, the hint names the file: Settings cannot change it.
        assert_eq!(
            crawl_off(false, true, Network::Mainnet),
            Some(NO_CRAWL_FILE)
        );
        assert!(NO_CRAWL_FILE.contains("headless.toml") && !NO_CRAWL_FILE.contains("Settings"));
        assert_eq!(crawl_off(true, true, Network::Testnet), Some(ONLY_MAINNET));
        assert_eq!(ONLY_MAINNET, "Network crawling covers Mainnet only");
        assert_eq!(
            crawl_off(true, false, Network::Mainnet),
            None,
            "its first view comes"
        );

        let first = crawl_lines(&crawl(10_000, 9_000, false));
        assert_eq!(
            first,
            [
                "Crawling: first pass, 102 found",
                "Listening to 6 of 31 eligible"
            ]
        );
        let later = crawl_lines(&crawl(9_000 + FIRST_PASS, 9_000, false));
        assert_eq!(later, ["Listening to 6 of 31 eligible"]);
        let paused = crawl_lines(&crawl(10_000, 9_000, true));
        assert_eq!(paused[0], "Paused: daily budget, resumes at 00:00 UTC");
        // A crawl that waits says why, not that it crawls (review wave R52).
        for (waiting, says) in [
            (
                CrawlWait::NoOwnPeers,
                "Paused: waiting for a running Mainnet node's peer list",
            ),
            (
                CrawlWait::PeerSetsBuilding,
                "Waiting: the own nodes are building their peer sets",
            ),
        ] {
            let layer = CrawlLayer {
                waiting: Some(waiting),
                ..crawl(10_000, 9_000, false)
            };
            assert_eq!(crawl_lines(&layer)[0], says);
        }
        // 720 ms of CPU in 1,000 s: 0.072 %; 500 dials in 1,000 s: 1,800 an hour.
        assert_eq!(
            cost_line(&crawl(10_000, 9_000, false)),
            "P2P thread: 0.072 % CPU · 2.5 MB in, 600.0 kB out today (budget 100 MB) · 3 + 6 \
             connections · 1,800 dials/h · 14 requests from nodes, since crawling started"
        );
    }

    /// A block first announced at `at` (Unix ms) from `place`.
    fn block(at: u64, place: Option<Place>) -> Origin {
        Origin {
            height: 3_700_000,
            at,
            place,
            lead_ms: Some(40),
            heard: 2,
            sampled: 6,
            tag: None,
            template: Some(NodeKind::Zakura),
        }
    }

    /// The origins layer: a hatched bubble per place, sized by its blocks, an unplaced block in
    /// none; drawn while its toggle and crawling are on, and counted in the tooltip.
    #[test]
    fn block_origins_are_bubbles_by_place() {
        let (amsterdam, berlin) = (place(52.4, 4.9, b"NL"), place(52.5, 13.4, b"DE"));
        let blocks = [
            block(3_000, Some(amsterdam)),
            block(2_000, None),
            block(1_000, Some(amsterdam)),
            block(500, Some(berlin)),
        ];
        let spots = spots(&layer(true), 0b11, &blocks);
        let counts = |cell| {
            spots
                .iter()
                .find(|spot| spot.cell == cell)
                .map(|s| s.counts)
        };
        assert_eq!(counts(amsterdam.cell), Some([0, 4, 0, 7, 2]));
        assert_eq!(counts(berlin.cell), Some([0, 0, 9, 0, 1]));
        let on = shown([false; 3], [false, true], true);
        assert_eq!(on, [true, true, true, false, true]);
        let drawn = paths(&spots, on);
        assert_eq!(drawn[4].matches('M').count(), 2);
        assert!(drawn[4].contains("a3.7 3.7"), "2 blocks: 2 + 1.2·√2");
        assert!(paths(&spots, shown([false; 3], [false, true], false))[4].is_empty());
        let amsterdam_spot = spots.iter().find(|spot| spot.cell == amsterdam.cell);
        let rows = tip(amsterdam_spot.expect("Amsterdam's cell"), on)
            .expect("rows")
            .1;
        assert_eq!(rows.last().map(String::as_str), Some("block origins: 2"));
        assert_eq!(LAYERS[4], ("block origins", "map-origins"));
    }

    /// The page's range sets the window: blocks first announced within it, newest first; All
    /// keeps every block held.
    #[test]
    fn the_range_sets_the_window_of_origins() {
        let now = 10_000_000;
        let held = [
            block(now - 20 * 60_000, None),
            block(now - 60_000, None),
            block(now - 2 * 3_600_000, None),
            block(now - 5 * 60_000, None),
        ];
        let ats = |range| {
            in_range(&held, range, Duration::from_millis(now))
                .iter()
                .map(|b| now - b.at)
                .collect::<Vec<_>>()
        };
        assert_eq!(ats(Range::Min15), [60_000, 300_000]);
        assert_eq!(ats(Range::Hour1), [60_000, 300_000, 1_200_000]);
        assert_eq!(ats(Range::Hour4), [60_000, 300_000, 1_200_000, 7_200_000]);
        assert_eq!(ats(Range::All), ats(Range::Hour4));
        assert!(in_range(&[], Range::All, Duration::from_millis(now)).is_empty());
    }

    /// Each answer extends the blocks held when it answers their `at`, newest first and 1,000 at
    /// most, with its counts; an answer to an older ask is dropped.
    #[test]
    fn an_answer_extends_the_blocks_held() {
        let answer = |at, blocks: Vec<Origin>, skipped| Origins {
            at,
            blocks,
            skipped,
            ..Origins::default()
        };
        let mut held = Origins::default();
        merge(
            &mut held,
            0,
            answer(100, vec![block(90, None), block(80, None)], 1),
        );
        merge(&mut held, 100, answer(200, vec![block(150, None)], 2));
        merge(&mut held, 100, answer(210, vec![block(150, None)], 2));
        let held_now = held.clone();
        let ats: Vec<u64> = held_now.blocks.iter().map(|b| b.at).collect();
        assert_eq!(
            (held_now.at, ats, held_now.skipped),
            (200, vec![150, 90, 80], 2)
        );
        let many = (0..1_200).rev().map(|at| block(1_000 + at, None)).collect();
        merge(&mut held, 200, answer(300, many, 2));
        let held_now = held;
        assert_eq!(held_now.blocks.len(), KEEP);
        assert_eq!(held_now.blocks.first().map(|b| b.at), Some(2_199));
    }

    /// The newest placed block pulses once, then keeps a ring; under reduced motion only the
    /// static ring is drawn, as it is for a block a minute old when drawn (the tab opened, or
    /// the layer turned on, long after it arrived). A new block gives new keys, so its pulse is
    /// a new element.
    #[test]
    fn the_pulse_is_static_under_reduced_motion() {
        let (paris, berlin) = (place(48.9, 2.4, b"FR"), place(52.5, 13.4, b"DE"));
        let blocks = [
            block(30, None),
            block(20, Some(paris)),
            block(10, Some(berlin)),
        ];
        let now = Duration::from_millis(20) + Duration::from_secs(35);
        let moving = vec![("map-pulse", 20, paris.cell), ("map-ring", 20, paris.cell)];
        assert_eq!(marks(&blocks, false, now), moving);
        assert_eq!(marks(&blocks, true, now), [("map-ring", 20, paris.cell)]);
        let ring = [("map-ring", 20, paris.cell)];
        let old = Duration::from_millis(20) + FRESH;
        assert_eq!(marks(&blocks, false, old), ring, "a block a minute old");
        let hours = Duration::from_secs(3 * 3_600);
        assert_eq!(marks(&blocks, false, hours), ring, "hours old");
        assert!(marks(&blocks[..1], false, now).is_empty(), "none placed");
        assert!(marks(&[], true, now).is_empty());
    }
}

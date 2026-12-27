//! The block list under the map (docs/PEERS.md#the-block-list): the last 10 blocks of the
//! page's range by first announcement, the first sightings by implementation, and the captions
//! of docs/MAP.md#block-origins. A tag is the miner's own text, so it is shown as text only.

use std::{cmp::Reverse, time::Duration, time::SystemTime, time::UNIX_EPOCH};

use launcher_types::map::Origin;
use leptos::prelude::*;

use crate::{app::AppState, format::relative};
use launcher_types::thousands;

/// The rows shown, the newest blocks'.
const ROWS: usize = 10;
const HEADS: &str = "Height,Age,Tag,Template,First announced in,Lead,Heard from";
/// The announcers' implementations, in `Origins::first_by`'s order.
const KINDS: [&str; 4] = ["Zebra", "Zakura", "zcashd", "other"];
const WAITING: &str = "Waiting for the next block";
/// The card's one line under the table; [`CAPTIONS`] are its tooltip.
const LINE: &str = "Where blocks first reached this computer, not where they were mined";
/// The captions of docs/MAP.md#block-origins, a paragraph each.
const CAPTIONS: &str = "Where blocks entered the network as seen from this computer, not where \
    they were mined. Pools publish through gateways, often in data centres, and may run several.
Zakura nodes tell their nearest peers first, so blocks tend to appear first from nodes near this \
    computer.
Pool names come from the miner's own coinbase text and can be faked. 'Untagged' does not mean solo.
Some blocks travel on paths Zeal cannot see (compact relay, Zakura P2P v2), so they may first \
    appear from a relay.
Kept in memory only, and reset when crawling turns off or Zeal restarts. Transaction \
    announcements are never timed or recorded.";

/// A block's cells as text at `now`, blank where it has no value (a block too large to read has
/// no height), and its caption.
fn row(origin: &Origin, now: SystemTime) -> ([String; 7], String) {
    let ms = |ms: u32| format!("{} ms", thousands(ms));
    let country = origin.place.map(|p| String::from(p.country));
    let lead = origin.lead_ms.map(ms);
    let heard = format!("{} of {}", origin.heard, origin.sampled);
    let caption = format!(
        "First announced by a node in {}. Lead {}; heard from {heard} sampled nodes. One vantage \
         point.",
        country.as_deref().unwrap_or("an unknown country"),
        lead.as_deref().unwrap_or("none"),
    );
    let height = (origin.height > 0).then(|| thousands(origin.height));
    let at = UNIX_EPOCH.checked_add(Duration::from_millis(origin.at));
    let (age, tag) = (at.map(|at| relative(at, now)), origin.tag.clone());
    let template = origin.template.map(|kind| kind.label().to_owned());
    let cells = [height, age, tag, template, country, lead, Some(heard)];
    (cells.map(Option::unwrap_or_default), caption)
}

/// A row of `cells`, each a text child (a tag's markup too), with its caption as its title.
fn line((cells, caption): ([String; 7], String)) -> impl IntoView {
    view! { <tr title=caption>{cells.map(|cell| view! { <td>{cell}</td> })}</tr> }
}

/// "First heard from: Zakura 69 %, Zebra 30 %, zcashd 1 %": the first sightings by the
/// announcer's implementation, most first; none before the first.
fn first_heard(first_by: [u32; 4]) -> Option<String> {
    let all: u64 = first_by.iter().map(|&n| u64::from(n)).sum();
    let kinds = first_by.into_iter().zip(KINDS);
    let mut kinds: Vec<_> = kinds.filter(|(n, _)| *n > 0).collect();
    kinds.sort_by_key(|&(n, _)| Reverse(n));
    // Only kinds with sightings are here, so `all` is at least 1.
    let share = |(n, kind)| format!("{kind} {} %", (u64::from(n) * 100 + all / 2) / all);
    let shares: Vec<String> = kinds.into_iter().map(share).collect();
    (all > 0).then(|| format!("First heard from: {}", shares.join(", ")))
}

/// The `blocks` of the page's range, newest first, and the first sightings of `first_by`.
#[component]
pub(super) fn BlockList(blocks: Memo<Vec<Origin>>, first_by: Signal<[u32; 4]>) -> impl IntoView {
    let now = AppState::get().now;
    let rows = move || {
        let now = now.get();
        let rows: Vec<_> = blocks.with(|b| b.iter().take(ROWS).map(|b| row(b, now)).collect());
        rows.into_iter().map(line).collect_view()
    };
    view! {
        <Show when=move || blocks.with(|blocks| !blocks.is_empty())
            fallback=|| view! { <p class="muted">{WAITING}</p> }>
            <table class="map-blocks">
                <thead><tr>{HEADS.split(',').map(|h| view! { <th scope="col">{h}</th> }).collect_view()}</tr></thead>
                <tbody>{rows}</tbody>
            </table>
        </Show>
        <p class="muted">{move || first_heard(first_by.get())}</p>
        <p class="map-caption muted" title=CAPTIONS.replace('\n', " ")>{LINE}</p>
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::{
        NodeKind,
        map::{Country, Place, cell},
    };

    use super::*;

    fn origin(tag: Option<&str>, place: Option<Place>, lead_ms: Option<u32>) -> Origin {
        Origin {
            height: 3_700_123,
            at: 1_800_000_000_000,
            place,
            lead_ms,
            heard: 3,
            sampled: 7,
            tag: tag.map(str::to_owned),
            template: Some(NodeKind::Zakura),
        }
    }

    /// Two minutes after the fixtures' announcement.
    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_800_000_120_000)
    }

    /// A row's columns, blank where a block has no value, and its caption (DESIGN-MAP §5.5).
    #[test]
    fn a_row_has_its_columns_and_caption() {
        let amsterdam = Place {
            cell: cell(52.4, 4.9),
            country: Country(*b"NL"),
        };
        let (cells, caption) = row(&origin(Some("Luxor"), Some(amsterdam), Some(1_250)), now());
        let want = [
            "3,700,123",
            "2 min ago",
            "Luxor",
            "Zakura",
            "NL",
            "1,250 ms",
            "3 of 7",
        ];
        assert_eq!(cells, want.map(str::to_owned));
        assert_eq!(
            caption,
            "First announced by a node in NL. Lead 1,250 ms; heard from 3 of 7 sampled nodes. \
             One vantage point."
        );
        let mut large = origin(Some("too large to read"), None, None);
        (large.height, large.template) = (0, None);
        let (cells, caption) = row(&large, now());
        let want = ["", "2 min ago", "too large to read", "", "", "", "3 of 7"];
        assert_eq!(cells, want.map(str::to_owned));
        assert!(caption.starts_with("First announced by a node in an unknown country. Lead none;"));
        let untagged = row(&origin(None, None, None), now()).0;
        assert_eq!(untagged[2], "", "no coinbase text read");
    }

    /// A tag is the miner's text: it reaches its cell unchanged, as a text child, which a DOM
    /// text node never parses and HTML escapes; nothing in the list sets inner HTML.
    #[test]
    fn a_hostile_tag_renders_literally() {
        let hostile = "<b>Pool</b><script>alert(1)</script><img src=x onerror=alert(2)>";
        let (cells, _) = row(&origin(Some(hostile), None, None), now());
        assert_eq!(cells[2], hostile);
        assert_eq!(
            cells[2].clone().to_html(),
            "&lt;b&gt;Pool&lt;/b&gt;&lt;script&gt;alert(1)&lt;/script&gt;&lt;img src=x \
             onerror=alert(2)&gt;"
        );
        assert!(!include_str!("blocks.rs").contains(concat!("inner", "_html")));
    }

    /// The footer's shares of the first sightings, most first, rounded; none before the first.
    #[test]
    fn first_sightings_by_implementation() {
        assert_eq!(first_heard([0; 4]), None);
        assert_eq!(
            first_heard([30, 69, 1, 0]).as_deref(),
            Some("First heard from: Zakura 69 %, Zebra 30 %, zcashd 1 %")
        );
        assert_eq!(
            first_heard([0, 0, 0, 2]).as_deref(),
            Some("First heard from: other 100 %")
        );
        assert_eq!(
            first_heard([1, 2, 0, 0]).as_deref(),
            Some("First heard from: Zakura 67 %, Zebra 33 %")
        );
        assert_eq!(WAITING, "Waiting for the next block");
        assert_eq!(ROWS, 10);
    }
}

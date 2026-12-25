//! The world map's payloads (M4.6), never an IP, and each `Eq` so a peer report can carry it.

use serde::{Deserialize, Serialize};

use crate::NodeKind;

/// The 1° cells: 180 rows of latitude from the south pole, by 360 columns of longitude.
pub const CELLS: u16 = 64_800;

/// A country's ISO 3166-1 code, "US" on the wire, where only 2 ASCII capitals are accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Country(pub [u8; 2]);

impl From<Country> for String {
    fn from(country: Country) -> String {
        country.0.iter().map(|&byte| char::from(byte)).collect()
    }
}

impl TryFrom<String> for Country {
    type Error = &'static str;

    fn try_from(code: String) -> Result<Self, Self::Error> {
        match *code.as_bytes() {
            [a, b] if a.is_ascii_uppercase() && b.is_ascii_uppercase() => Ok(Country([a, b])),
            _ => Err("a country is 2 ASCII capital letters"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Place {
    pub cell: u16,
    pub country: Country,
}

/// `Now` if connected; a book entry by its `last_response`: within 24 h, else older or no time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Seen {
    Now,
    Day,
    Older,
}

/// The entries at a place, seen alike, in the sets of exactly the report's nodes in `mask`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapCount {
    pub place: Place,
    pub mask: u8,
    pub seen: Seen,
    pub count: u32,
}

/// A peer report's map: the GeoIP job, and the month ("2026-12") of the table in use whatever the
/// job does, `None` before one; at most 2,048 counts, largest first; the entries with no place and
/// those of the counts left out; the crawl, `None` while crawling is off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapLayer {
    pub geo: GeoState,
    pub month: Option<String>,
    pub peers: Vec<MapCount>,
    pub unplaced: u32,
    pub trimmed: u32,
    pub crawl: Option<CrawlLayer>,
}

/// The crawl at `at` (Unix seconds): reachable nodes by place; the table's size; the reachable
/// within 1,000 blocks of the own tip, behind it, and by implementation (Zebra, Zakura, zcashd,
/// other); the listener's connections open, its target and the nodes eligible; and why it
/// dials nothing for now, besides the daily budget (`cost.paused`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrawlLayer {
    pub at: u64,
    pub reachable: Vec<(Place, u32)>,
    pub known: u32,
    pub current: u32,
    pub behind: u32,
    pub implementations: [u32; 4],
    pub sample: [u16; 3],
    pub cost: P2pCost,
    #[serde(default)]
    pub waiting: Option<CrawlWait>,
}

/// Why the crawl dials nothing for now, other than the daily budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrawlWait {
    /// No Running Mainnet node with a peer list: Zeal must know the own nodes' peers to leave
    /// them alone.
    NoOwnPeers,
    /// The first pass waits while an own node builds its peer set.
    PeerSetsBuilding,
}

/// What Zeal's P2P thread has cost since `since` (Unix seconds), but for the bytes in and out,
/// today's against the daily budget (from 00:00 UTC, or `since` on its first day); `asked` counts
/// the requests remotes sent, and `paused` holds until 00:00 UTC once that budget is spent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct P2pCost {
    pub since: u64,
    pub cpu_ms: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub dials: u64,
    pub open: u16,
    pub asked: u64,
    pub paused: bool,
}

/// The GeoIP job, tagged by `state`; `Absent` and `Ready` are idle without and with a table,
/// `Building` is also Zeal's start until the table in use opens, and `newer` says a later month
/// is out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GeoState {
    Absent,
    Fetching { done: u64, total: Option<u64> },
    Building,
    Ready { newer: bool },
    Failed { kind: GeoFail },
}

/// Why a GeoIP job failed; `Disk` is a local write, rename or space error, which a retry repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeoFail {
    Network,
    NotFound,
    NotYetPublished,
    TooLarge,
    Invalid,
    Disk,
}

/// Fetch the newest month that is newer than the table in use, or Cancel its download: what
/// `geoip` takes, "fetch" or "cancel" on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeoCmd {
    Fetch,
    Cancel,
}

/// A best-chain block first announced to Zeal at `at` (Unix ms) from `place`, `lead_ms` before
/// the next announcement, by `heard` of the `sampled` connections; `template` is its 🦓 or 🌸 mark.
/// A block too large to read has height 0 and the tag "too large to read".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub height: u32,
    pub at: u64,
    pub place: Option<Place>,
    pub lead_ms: Option<u32>,
    pub heard: u8,
    pub sampled: u8,
    pub tag: Option<String>,
    pub template: Option<NodeKind>,
}

/// What `get_origins` answers as of `at` (Unix ms), which strictly grows with each change: at most
/// 1,000 blocks added after `since`, an earlier answer's `at` (when added, not `Origin::at`: blocks
/// are added 10 s or more after their announcement, out of order); the blocks skipped and stale,
/// and the first announcers by implementation, as the crawl's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origins {
    pub at: u64,
    pub blocks: Vec<Origin>,
    pub skipped: u32,
    pub stale: u32,
    pub first_by: [u32; 4],
}

/// The cell of a point: row ⌊lat + 90⌋ × 360 + column ⌊lon + 180⌋, each clamped to the grid.
pub fn cell(lat: f64, lon: f64) -> u16 {
    // A float's `as` saturates, with NaN as 0, and `min` keeps it on the grid.
    ((lat + 90.0).floor() as u16).min(179) * 360 + ((lon + 180.0).floor() as u16).min(359)
}

/// A cell's centre in a 1000 × 487 viewBox, north up, the equator spanning the width: Equal
/// Earth (doi:10.1080/13658816.2018.1504949) with the constants of d3-geo's equalEarth.js
/// (https://github.com/d3/d3-geo/blob/main/src/projection/equalEarth.js). Past the grid: last row.
pub fn xy(cell: u16) -> (f32, f32) {
    let (a1, a2, a3, a4, m) = (1.340264, -0.081106, 0.000893, 0.003796, 3f64.sqrt() / 2.0);
    let lat = (f64::from((cell / 360).min(179)) - 89.5).to_radians();
    let lon = (f64::from(cell % 360) - 179.5).to_radians();
    let l = (m * lat.sin()).asin();
    let (l2, l6) = (l * l, l.powi(6));
    let x = lon * l.cos() / (m * (a1 + 3.0 * a2 * l2 + l6 * (7.0 * a3 + 9.0 * a4 * l2)));
    let y = l * (a1 + a2 * l2 + l6 * (a3 + a4 * l2));
    let scale = 500.0 * m * a1 / std::f64::consts::PI;
    // Both are within the viewBox, where f32 rounds by far less than a pixel.
    ((500.0 + scale * x) as f32, (243.5 - scale * y) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `a` is within 0.01 of `b` in both coordinates.
    fn near((x, y): (f32, f32), (bx, by): (f32, f32)) -> bool {
        (x - bx).abs() <= 0.01 && (y - by).abs() <= 0.01
    }

    #[test]
    fn cells_clamp_at_the_poles_and_the_antimeridian() {
        assert_eq!(cell(-90.0, -180.0), 0);
        assert_eq!(cell(0.0, 0.0), 90 * 360 + 180);
        assert_eq!(cell(-0.5, -0.5), 89 * 360 + 179);
        assert_eq!(cell(90.0, 180.0), CELLS - 1);
        assert_eq!(cell(89.99, 179.99), CELLS - 1);
        assert_eq!(cell(90.0, -180.0), 179 * 360);
        assert_eq!(cell(-90.0, 180.0), 359);
        assert_eq!(cell(91.0, 200.0), CELLS - 1);
        assert_eq!(cell(-91.0, -200.0), 0);
        assert_eq!(cell(f64::NAN, f64::NAN), 0);
    }

    #[test]
    fn equal_earth_puts_the_centre_and_the_edges_at_the_view_box_ones() {
        // Each expected point is d3-geo's `equalEarthRaw` at the cell's centre, at a scale of
        // 500 · √3/2 · A1 / π about (500, 243.5), from Python. A centre is half a degree in.
        assert!(near(xy(cell(0.0, 0.0)), (501.389, 241.629)));
        assert!(near(xy(cell(-0.1, -0.1)), (498.611, 245.371)));
        assert!(near(xy(cell(0.0, 180.0)), (998.602, 241.629)));
        assert!(near(xy(cell(-0.1, -180.0)), (1.398, 245.371)));
        assert!(near(xy(cell(90.0, 0.0)), (500.823, 0.155)));
        assert!(near(xy(cell(-90.0, -180.0)), (204.557, 486.845)));
        assert_eq!(xy(CELLS + 400), xy(179 * 360 + 40));
        // The outermost centres are half a degree inside the edges: 1.4 px from the sides at
        // the equator, and 0.15 px from the poles, which are lines 486.7 apart.
        let (mut low, mut high) = ((f32::MAX, f32::MAX), (0.0f32, 0.0f32));
        for (x, y) in (0..CELLS).map(xy) {
            (low, high) = ((low.0.min(x), low.1.min(y)), (high.0.max(x), high.1.max(y)));
        }
        assert!(near(low, (1.398, 0.155)) && near(high, (998.602, 486.845)));
    }

    #[test]
    fn equal_earth_is_symmetric_about_the_centre() {
        for row in (0..180).step_by(7) {
            for column in (0..360).step_by(11) {
                let (x, y) = xy(row * 360 + column);
                let (mirror_x, mirror_y) = xy((179 - row) * 360 + (359 - column));
                assert!((x + mirror_x - 1000.0).abs() < 1e-3, "{row} {column}");
                assert!((y + mirror_y - 487.0).abs() < 1e-3, "{row} {column}");
            }
        }
    }

    #[test]
    fn countries_are_two_capitals_on_the_wire() {
        let us = Country(*b"US");
        assert_eq!(serde_json::to_string(&us).expect("serializes"), r#""US""#);
        assert_eq!(
            serde_json::from_str::<Country>(r#""US""#).expect("capitals"),
            us
        );
        for refused in [
            r#""u1""#, r#""a1""#, r#""USA""#, r#""U""#, r#""us""#, r#""ÜS""#, "7",
        ] {
            assert!(
                serde_json::from_str::<Country>(refused).is_err(),
                "{refused}"
            );
        }
        let place = Place {
            cell: 7,
            country: us,
        };
        let json = serde_json::to_string(&place).expect("serializes");
        assert_eq!(json, r#"{"cell":7,"country":"US"}"#);
        assert_eq!(
            serde_json::from_str::<Place>(&json).expect("round trip"),
            place
        );
    }

    #[test]
    fn geo_states_are_tagged_by_state() {
        for (state, json) in [
            (GeoState::Absent, r#"{"state":"absent"}"#),
            (
                GeoState::Fetching {
                    done: 5,
                    total: None,
                },
                r#"{"state":"fetching","done":5,"total":null}"#,
            ),
            (GeoState::Building, r#"{"state":"building"}"#),
            (
                GeoState::Ready { newer: true },
                r#"{"state":"ready","newer":true}"#,
            ),
            (
                GeoState::Failed {
                    kind: GeoFail::NotYetPublished,
                },
                r#"{"state":"failed","kind":"not_yet_published"}"#,
            ),
            (
                GeoState::Failed {
                    kind: GeoFail::Disk,
                },
                r#"{"state":"failed","kind":"disk"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&state).expect("serializes"), json);
            assert_eq!(
                serde_json::from_str::<GeoState>(json).expect("round trip"),
                state
            );
        }
    }

    #[test]
    fn geoip_commands_are_snake_case_on_the_wire() {
        for (cmd, json) in [
            (GeoCmd::Fetch, r#""fetch""#),
            (GeoCmd::Cancel, r#""cancel""#),
        ] {
            assert_eq!(serde_json::to_string(&cmd).expect("serializes"), json);
            assert_eq!(serde_json::from_str::<GeoCmd>(json).expect("parses"), cmd);
        }
    }

    #[test]
    fn a_failed_update_keeps_the_installed_month() {
        // 1 Jan, 03:00 UTC: DB-IP has not published January yet, and December still places peers.
        let layer = MapLayer {
            geo: GeoState::Failed {
                kind: GeoFail::NotYetPublished,
            },
            month: Some("2026-12".into()),
            peers: Vec::new(),
            unplaced: 0,
            trimmed: 0,
            crawl: None,
        };
        let json = serde_json::to_string(&layer).expect("serializes");
        assert_eq!(
            json,
            r#"{"geo":{"state":"failed","kind":"not_yet_published"},"month":"2026-12","peers":[],"unplaced":0,"trimmed":0,"crawl":null}"#
        );
        assert_eq!(
            serde_json::from_str::<MapLayer>(&json).expect("round trip"),
            layer
        );
    }
}

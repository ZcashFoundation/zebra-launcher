//! What Zeal learns about a node's peers, in counts only.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    NodeId,
    history::{GAP_STEPS, Row},
};

/// How often Zeal asks each Running node for its connected peers (`getpeerinfo`).
pub const PEERS_EVERY: Duration = Duration::from_secs(60);

/// The most Running nodes of one network that a peer report compares: a node is a bit of a `u8`.
pub const MAX_COMPARED: usize = 8;

/// A node's address-book gauges from its metrics page ([`crate::MetricsSnapshot::peers`]):
/// zebrad's and Zakura's `candidate_set_*` families, and Zakura's P2P v2 connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGauges {
    /// The book's entries by state: live, stale, pending, new and failed (`recently_live`,
    /// `disconnected`, `pending`, `gossiped` and `failed`). They add up to the book's size.
    pub book: [u16; 5],
    /// Zakura's P2P v2 connections (`zakura_p2p_conn_active`); `None` for zebrad.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2: Option<u32>,
}

/// The most columns a peer history has: as many as the log activity chart draws.
pub const COLUMNS: usize = 60;

/// One column of a node's peer history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerColumn {
    /// Its start, in Unix seconds: a multiple of its width, so every node's columns line up.
    pub t: u64,
    /// The newest address book of its rows ([`Row::book`]).
    pub book: Option<[u16; 5]>,
    /// The peers that joined and left in it: how far [`Row::churn`] grew since the column before
    /// with rows. `None` when that one starts more than [`GAP_STEPS`] columns earlier, or when a
    /// counter fell.
    pub churn: Option<[u32; 4]>,
}

/// The peer history of a network's Running nodes, from the Recorder's stored rows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHistory {
    /// When the newest row it reads was taken, as [`crate::history::SeriesReply::at`].
    pub at: u64,
    /// The `since` asked for, as [`crate::history::SeriesReply::since`]: `Some` when the columns
    /// start at the one holding it, and replace the chart's from there.
    pub since: Option<u64>,
    /// Each node's columns, oldest first, in the order asked.
    pub nodes: Vec<(NodeId, Vec<PeerColumn>)>,
}

/// The columns `width` seconds wide that a node's `rows` (in the order they were taken) fall
/// in, from the one holding `from`, at most [`COLUMNS`] of the newest. Rows before `from` count
/// only toward the first column's churn. After the clock stepped back, the rows taken since
/// replace the columns they reach again.
pub fn peer_columns(rows: &[Row], width: u64, from: u64) -> Vec<PeerColumn> {
    let width = width.max(1);
    let mut columns: Vec<Column> = Vec::new();
    for row in rows {
        let t = row.t - row.t % width;
        while columns.last().is_some_and(|column| column.0 > t) {
            columns.pop();
        }
        match columns.last_mut() {
            Some((start, book, counted)) if *start == t => {
                *book = row.book.or(*book);
                *counted = row.churn.or(*counted);
            }
            _ => columns.push((t, row.book, row.churn)),
        }
    }
    let first = from - from % width;
    let reach = width.saturating_mul(GAP_STEPS);
    let mut before: Option<(u64, Option<[u32; 4]>)> = None;
    let mut out = Vec::new();
    for (t, book, counted) in columns {
        let joined = before.filter(|(then, _)| t.abs_diff(*then) <= reach);
        let churn = joined.and_then(|(_, was)| grew(counted?, was?));
        before = Some((t, counted));
        if t >= first {
            out.push(PeerColumn { t, book, churn });
        }
    }
    let older = out.len().saturating_sub(COLUMNS);
    out.split_off(older)
}

/// A column's start, and the newest address book and lifetime counter of its rows.
type Column = (u64, Option<[u16; 5]>, Option<[u32; 4]>);

/// How far each of `now` grew from `before`; `None` if one fell.
fn grew(now: [u32; 4], before: [u32; 4]) -> Option<[u32; 4]> {
    let mut growth = [0; 4];
    for ((grown, now), before) in growth.iter_mut().zip(now).zip(before) {
        *grown = now.checked_sub(before)?;
    }
    Some(growth)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A multiple of every width here.
    const T0: u64 = 1_800_000_000;

    /// The minute row `i` after `T0`: `i` peers joined and left of each kind but outbound
    /// departures, and `i` live entries in the book, which row 3 lacks.
    fn row(i: u32) -> Row {
        Row {
            t: T0 + 60 * u64::from(i),
            churn: Some([i, 2 * i, 0, i]),
            book: (i != 3).then_some([u16::try_from(i).expect("a short test"), 0, 0, 0, 0]),
            ..Row::default()
        }
    }

    #[test]
    fn columns_line_up_and_hold_the_newest_book_and_the_churn_since_the_one_before() {
        // Rows 0 to 11, a hole of 4 minutes, 16 and 17, a hole of 8 minutes, then 26 to 29
        // with the counter of 29 fallen.
        let mut rows: Vec<Row> = (0..=11).chain(16..=17).chain(26..=29).map(row).collect();
        rows.last_mut().expect("rows").churn = Some([0; 4]);
        let columns = peer_columns(&rows, 120, T0 + 130);
        let at = |i: u64| T0 + 120 * i;
        let (book, churn): (Vec<_>, Vec<_>) = columns
            .iter()
            .map(|column| ((column.t, column.book.map(|book| book[0])), column.churn))
            .unzip();
        // From the column holding `from`, the second; one per two minutes with rows; the
        // newest book of each, row 3's empty one skipped.
        let want = [
            (1, 2),
            (2, 5),
            (3, 7),
            (4, 9),
            (5, 11),
            (8, 17),
            (13, 27),
            (14, 29),
        ];
        assert_eq!(book, want.map(|(i, row)| (at(i), Some(row))));
        // Two rows' growth a column, from the row before `from` on too, and across a hole of
        // three columns; none across a longer one, or where the counter fell.
        let two = Some([2, 4, 0, 2]);
        assert_eq!(
            churn,
            [two, two, two, two, two, Some([6, 12, 0, 6]), None, None]
        );

        // At most 60 columns: the newest, every one of them a minute.
        let rows: Vec<Row> = (0..180).map(row).collect();
        let columns = peer_columns(&rows, 60, T0);
        assert_eq!(columns.len(), COLUMNS);
        assert_eq!(columns[0].t, T0 + 120 * 60);
        assert!(columns.windows(2).all(|pair| pair[1].t == pair[0].t + 60));
    }
}

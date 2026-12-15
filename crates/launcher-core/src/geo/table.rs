//! The GeoIP table: DB-IP City Lite's CSV reduced to a (1° cell, country) pair per run of rows,
//! and read one block at a time, so a lookup takes `&self` and holds no lock.
//!
//! ```text
//! header  64 B       "ZEALGEO1", format u32, "YYYY-MM", n4 u32, n6 u32, np u32, zeros
//! ipv4    n4 × 6 B   first address u32, pair u16
//! ipv6    n6 × 10 B  first /64 prefix u64, pair u16
//! pairs   np × 4 B   cell u16, country 2 ASCII capitals
//! ```
//!
//! Numbers are big-endian. A record's pair holds from its key up to the next key; a pair index of
//! np or more, such as [`NONE`] for a gap or a `ZZ` row, is no place.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufWriter, Read, Seek, SeekFrom, Write};
use std::{fmt, fs::File, net::IpAddr, path::Path};

use launcher_types::map::{CELLS, Country, Place, cell};

/// "ZEALGEO1", then format 1.
const MAGIC: &[u8; 12] = b"ZEALGEO1\0\0\0\x01";
const HEADER: u64 = 64;
/// The pair index of a gap or a `ZZ` row; the most pairs a table holds.
const NONE: u16 = u16::MAX;
/// Records per index entry: a lookup reads one block of them, 3 KB for IPv4 or 5 KB for IPv6.
const BLOCK: usize = 512;
/// The longest line, with its `\n`.
const LINE: u64 = 1025;
/// Per family (IPv4, IPv6): a key's bytes, the bits a key drops from an address, its last address.
const KEY: [usize; 2] = [4, 8];
const SHIFT: [u32; 2] = [0, 64];
const LAST: [u128; 2] = [0xffff_ffff, u128::MAX];

/// The caps of [`build`], which tests lower: rows, decompressed bytes, and the fewest countries.
pub struct Limits {
    pub rows: u32,
    pub bytes: u64,
    pub countries: usize,
}

pub const LIMITS: Limits = Limits {
    rows: 16_000_000,
    bytes: 1536 << 20,
    countries: 200,
};

/// Why a CSV or a table is refused: the rule it breaks, never its text.
#[derive(Debug, thiserror::Error)]
pub enum TableError {
    #[error("invalid GeoIP data: {0}")]
    Invalid(&'static str),
    #[error("GeoIP data over the cap of {0}")]
    TooLarge(&'static str),
    #[error("GeoIP table I/O: {0}")]
    Io(#[from] io::Error),
}

/// Writes the table of a decompressed DB-IP City Lite CSV to `out`, holding one line and the pairs.
/// A row is `start,end,continent,country,…,lat,lon`, read from the left and, as a city may hold
/// commas, from the right. IPv4 rows come first, then IPv6, each after the last one's end. Runs
/// with the same pair merge; gaps, `ZZ` rows (DB-IP's reserved ranges, at 0°, 0°) and rows that
/// `public` refuses at either end are no place. IPv6 is keyed by /64, and a /64 takes the place of
/// the row or gap that holds its first address. A read error of `reader` is an invalid file.
pub fn build(
    mut reader: impl BufRead,
    out: impl Write + Seek,
    month: &str,
    limits: &Limits,
    public: fn(IpAddr) -> bool,
) -> Result<(), TableError> {
    let (bad, none) = (TableError::Invalid, usize::from(NONE));
    let month: &[u8; 7] = month.as_bytes().try_into().map_err(|_| bad("a month"))?;
    let mut out = BufWriter::new(out);
    out.write_all(&[0; 64])?;
    let (mut counts, mut run, mut index) = ([0u32; 2], None, HashMap::new());
    // Writes `pair` at the first key whose first address is in `from..=to`, unless a run goes on.
    let mut span = |family: usize, from: u128, to: u128, pair: usize| -> Result<(), TableError> {
        let mask = (1u128 << SHIFT[family]) - 1;
        let Some(first) = from.checked_add(mask).map(|from| from & !mask) else {
            return Ok(());
        };
        if first > to || run == Some((family, pair)) {
            return Ok(());
        }
        run = Some((family, pair));
        // At most 2 records a row and 1 a family, of at most 16 M rows.
        counts[family] += 1;
        // The shift leaves at most 64 bits, and a pair is at most NONE.
        let key = (first >> SHIFT[family]) as u64;
        out.write_all(&key.to_be_bytes()[8 - KEY[family]..])?;
        Ok(out.write_all(&(pair as u16).to_be_bytes())?)
    };
    let (mut line, mut rows, mut read) = (Vec::new(), 0u32, 0u64);
    // The last row's family and end.
    let mut prev: Option<(usize, u128)> = None;
    loop {
        line.clear();
        let n = reader.by_ref().take(LINE).read_until(b'\n', &mut line);
        // At most LINE bytes.
        let n = n.map_err(|_| bad("the file does not read"))? as u64;
        if n == 0 {
            break;
        }
        (read, rows) = (read.saturating_add(n), rows.saturating_add(1));
        if read > limits.bytes || rows > limits.rows.min(LIMITS.rows) {
            return Err(TableError::TooLarge("its size"));
        }
        if n == LINE && line.last() != Some(&b'\n') {
            return Err(bad("a line over 1 KiB"));
        }
        let (family, start, end, place) = row(&line, public)?;
        match prev {
            Some((last, _)) if family < last => return Err(bad("an IPv4 row after IPv6")),
            // The last row is IPv4, so the sum does not overflow.
            Some((last, last_end)) if family > last => span(last, last_end + 1, LAST[last], none)?,
            Some((_, last_end)) if start <= last_end => return Err(bad("rows out of order")),
            // `last_end` < `start`: neither the sum nor the difference overflows.
            Some((_, last_end)) => span(family, last_end + 1, start - 1, none)?,
            None => {}
        }
        let next = index.len();
        let pair = place.map_or(none, |place| *index.entry(place).or_insert(next));
        if index.len() > usize::from(NONE) {
            return Err(TableError::TooLarge("its pairs"));
        }
        span(family, start, end, pair)?;
        prev = Some((family, end));
    }
    if let Some((family, end)) = prev {
        // Past u128::MAX, `span` finds no key.
        span(family, end.saturating_add(1), LAST[family], none)?;
    }
    if counts.contains(&0) {
        return Err(bad("a file has IPv4 and IPv6 rows"));
    }
    let countries: HashSet<_> = index.keys().map(|place| place.country).collect();
    if countries.len() < limits.countries {
        return Err(bad("too few countries"));
    }
    let mut pairs: Vec<_> = index.into_iter().collect();
    pairs.sort_unstable_by_key(|&(_, pair)| pair);
    for (place, _) in &pairs {
        out.write_all(&place.cell.to_be_bytes())?;
        out.write_all(&place.country.0)?;
    }
    // At most NONE pairs.
    let numbers = [counts[0], counts[1], pairs.len() as u32].map(u32::to_be_bytes);
    out.seek(SeekFrom::Start(0))?;
    out.write_all(&[MAGIC.as_slice(), month, &numbers.concat()].concat())?;
    Ok(out.flush()?)
}

/// A row's family, first and last address, and place: `None` for `ZZ` or when `public` refuses
/// either end.
fn row(line: &[u8], public: fn(IpAddr) -> bool) -> Result<Row, TableError> {
    let bad = TableError::Invalid;
    let (line, comma) = (line.trim_ascii_end(), |byte: &u8| *byte == b',');
    let (mut left, mut right) = (line.splitn(5, comma), line.rsplitn(3, comma));
    let ips: Option<(IpAddr, IpAddr)> = parse(left.next()).zip(parse(left.next()));
    let ips = ips.ok_or(bad("an address"))?;
    let (family, start, end) = match ips {
        (IpAddr::V4(s), IpAddr::V4(e)) => (0, s.to_bits().into(), e.to_bits().into()),
        (IpAddr::V6(s), IpAddr::V6(e)) => (1, s.to_bits(), e.to_bits()),
        _ => return Err(bad("a row's ends are of two families")),
    };
    if end < start {
        return Err(bad("a row ends before it starts"));
    }
    let country = left.nth(1).unwrap_or_default();
    let at = parse(right.next()).zip(parse(right.next()));
    let (lon, lat): (f64, f64) = at.unwrap_or((f64::NAN, f64::NAN));
    // `contains` is false for NaN, and the infinities are out of range.
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err(bad("a latitude or longitude"));
    }
    let place = place(cell(lat, lon), country.try_into().unwrap_or_default());
    let place = place.ok_or(bad("a country is 2 capitals"))?;
    let gone = country == b"ZZ" || !public(ips.0) || !public(ips.1);
    Ok((family, start, end, (!gone).then_some(place)))
}

/// A row's family (0 for IPv4, 1 for IPv6), first and last address, and place.
type Row = (usize, u128, u128, Option<Place>);

/// A field as a `T`, `None` if it is missing or does not parse.
fn parse<T: std::str::FromStr>(field: Option<&[u8]>) -> Option<T> {
    std::str::from_utf8(field?).ok()?.parse().ok()
}

/// A place, if `cell` is on the grid and `country` is 2 capitals.
fn place(cell: u16, country: [u8; 2]) -> Option<Place> {
    let country = Country(country);
    let ok = cell < CELLS && country.0.iter().all(u8::is_ascii_uppercase);
    ok.then_some(Place { cell, country })
}

/// The big-endian number in `bytes`, at most 8 of them.
fn be(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |n, &byte| n << 8 | u64::from(byte))
}

/// A table [`build`] wrote, open for lookups through `&self`.
pub struct GeoTable {
    file: File,
    month: String,
    /// Per family: the first record's offset, the record count, and every [`BLOCK`]th key.
    families: [(u64, u64, Vec<u64>); 2],
    pairs: Vec<Place>,
    public: fn(IpAddr) -> bool,
}

impl GeoTable {
    /// Opens a table, checking its header, its length, each pair, and that the index's keys
    /// strictly increase; `public` gates every lookup.
    pub fn open(path: &Path, public: fn(IpAddr) -> bool) -> Result<Self, TableError> {
        let bad = TableError::Invalid;
        let file = File::open(path)?;
        let (len, mut head) = (file.metadata()?.len(), [0; 31]);
        if len < HEADER {
            return Err(bad("a table's length"));
        }
        read_at(&file, &mut head, 0)?;
        // The month is "YYYY-MM".
        let digits = |at: std::ops::Range<usize>| head[at].iter().all(u8::is_ascii_digit);
        if head[..12] != MAGIC[..] || !digits(12..16) || head[16] != b'-' || !digits(17..19) {
            return Err(bad("not a Zeal GeoIP table"));
        }
        let (n4, n6, np) = (be(&head[19..23]), be(&head[23..27]), be(&head[27..]));
        // Counts below 2^32: no sum or product overflows.
        let (at6, at_pairs) = (HEADER + 6 * n4, HEADER + 6 * n4 + 10 * n6);
        if np > u64::from(NONE) || len != at_pairs + 4 * np {
            return Err(bad("a table's length"));
        }
        // At most NONE pairs.
        let mut raw = vec![0; 4 * np as usize];
        read_at(&file, &mut raw, at_pairs)?;
        let pair = |p: &[u8]| place(u16::from_be_bytes([p[0], p[1]]), [p[2], p[3]]);
        let pairs: Option<Vec<_>> = raw.chunks_exact(4).map(pair).collect();
        let pairs = pairs.ok_or(bad("a pair out of range"))?;
        let (index4, index6) = (index::<6>(&file, HEADER, n4)?, index::<10>(&file, at6, n6)?);
        let families = [(HEADER, n4, index4), (at6, n6, index6)];
        let month = String::from_utf8_lossy(&head[12..19]).into_owned();
        Ok(Self {
            file,
            month,
            families,
            pairs,
            public,
        })
    }

    /// The table's month, "YYYY-MM".
    pub fn month(&self) -> &str {
        &self.month
    }

    /// Where `ip` is: an IPv4-mapped IP as the IPv4 one, and one that `public` refuses is no place
    /// without a read. One block is read; a read error is logged by kind and is no place.
    pub fn lookup(&self, ip: IpAddr) -> Option<Place> {
        self.place(self.pair(ip))
    }

    /// [`GeoTable::lookup`] as 2 bytes: the index of `ip`'s place in this table, `u16::MAX` for none.
    pub fn pair(&self, ip: IpAddr) -> u16 {
        let ip = ip.to_canonical();
        let found = match ip {
            _ if !(self.public)(ip) => None,
            IpAddr::V4(ip) => self.find::<6>(0, ip.to_bits().into()),
            // The shift leaves 64 bits.
            IpAddr::V6(ip) => self.find::<10>(1, (ip.to_bits() >> 64) as u64),
        };
        found.unwrap_or(NONE)
    }

    /// The place of a [`GeoTable::pair`]: `None` past the pairs, as `u16::MAX` is.
    pub fn place(&self, pair: u16) -> Option<Place> {
        self.pairs.get(usize::from(pair)).copied()
    }

    /// The pair of the last record of `family` keyed at or before `key`, from one block.
    fn find<const N: usize>(&self, family: usize, key: u64) -> Option<u16> {
        let (at, count, index) = &self.families[family];
        let block = index.partition_point(|&k| k <= key).checked_sub(1)?;
        // The index holds a key per BLOCK records, so `first` < `count`, a u64, and the block's
        // records are at most BLOCK; N is 6 or 10, and a pair 2 bytes.
        let first = (block * BLOCK) as u64;
        let (mut records, at) = ([[0; N]; BLOCK], at + first * N as u64);
        let records = &mut records[..(count - first).min(BLOCK as u64) as usize];
        let read = read_at(&self.file, records.as_flattened_mut(), at);
        read.inspect_err(|error| tracing::debug!(%error, "a GeoIP read failed"))
            .ok()?;
        let i = records.partition_point(|record| be(&record[..N - 2]) <= key);
        // A record's last 2 bytes.
        Some(be(&records[i.checked_sub(1)?][N - 2..]) as u16)
    }
}

/// Counts only: a table holds no peer's IP, and printing none keeps it so.
impl fmt::Debug for GeoTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ([(_, n4, _), (_, n6, _)], np) = (&self.families, self.pairs.len());
        let month = &self.month;
        write!(f, "GeoTable({month}: {n4} IPv4, {n6} IPv6, {np} pairs)")
    }
}

/// Every [`BLOCK`]th key of `count` records of `N` bytes at `at`, which must strictly increase.
fn index<const N: usize>(file: &File, at: u64, count: u64) -> Result<Vec<u64>, TableError> {
    let (mut index, mut key) = (Vec::new(), [0; N]);
    for first in (0..count).step_by(BLOCK) {
        // N is 6 or 10.
        read_at(file, &mut key[..N - 2], at + first * N as u64)?;
        if index.last().is_some_and(|&last| last >= be(&key[..N - 2])) {
            return Err(TableError::Invalid("keys out of order"));
        }
        index.push(be(&key[..N - 2]));
    }
    Ok(index)
}

/// Fills `buf` from `offset` through `&File`, so lookups share the table with no lock.
#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

/// Fills `buf` from `offset` through `&File`, so lookups share the table with no lock; the file's
/// cursor moves, but no read uses it.
#[cfg(windows)]
fn read_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        // At most `buf`'s length.
        (buf, offset) = (&mut buf[n..], offset + n as u64);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, net::Ipv4Addr};

    use tempfile::NamedTempFile;

    use super::*;
    use crate::net::public;

    /// Rows over the documentation ranges, and over 10/8 and 127/8 to show that a lookup never
    /// reads them. 192.0.2.0/25 is two rows with one pair, then `ZZ`; a gap follows each placed
    /// run. In IPv6, /64 1 takes the place of the row holding its first address, the JP row going
    /// on past it takes /64 2, and the AU row ends inside a /64. One line ends with CRLF, the last
    /// with nothing.
    const FIXTURE: &str = "\
10.0.0.0,10.255.255.255,EU,DE,Berlin,Berlin,52.52,13.4
127.0.0.0,127.255.255.255,EU,DE,Berlin,Berlin,52.52,13.4
192.0.2.0,192.0.2.63,NA,US,\"District of Columbia\",\"Washington, D.C.\",38.9,-77.04
192.0.2.64,192.0.2.127,NA,US,\"District of Columbia\",Washington,38.9,-77.04\r
192.0.2.128,192.0.2.255,ZZ,ZZ,,,0,0
198.51.100.0,198.51.100.255,OC,AU,Queensland,\"South Brisbane\",-27.47,153.02
203.0.113.0,203.0.113.127,AS,JP,Tokyo,Tokyo,35.68,139.69
203.0.113.128,203.0.113.255,NA,US,\"District of Columbia\",Washington,38.9,-77.04
2001:db8::,2001:db8::ffff:ffff:ffff:ffff,EU,FR,Île-de-France,Paris,48.86,2.35
2001:db8:0:1::,2001:db8:0:1:7fff:ffff:ffff:ffff,EU,DE,Berlin,Berlin,52.52,13.4
2001:db8:0:1:8000::,2001:db8:0:2:ffff:ffff:ffff:ffff,AS,JP,Tokyo,Tokyo,35.68,139.69
2001:db8:0:5::,2001:db8:0:5:7fff:ffff:ffff:ffff,OC,AU,Queensland,Brisbane,-27.47,153.02
2001:db8:0:9::,2001:db8:ffff:ffff:ffff:ffff:ffff:ffff,NA,US,\"District of Columbia\",Washington,38.9,-77.04";

    const SMALL: Limits = Limits {
        rows: 100,
        bytes: 1 << 20,
        countries: 5,
    };

    /// [`public`], and the documentation ranges.
    fn documentation(ip: IpAddr) -> bool {
        public(ip)
            || match ip {
                IpAddr::V4(ip) => {
                    matches!(
                        ip.octets(),
                        [192, 0, 2, _] | [198, 51, 100, _] | [203, 0, 113, _]
                    )
                }
                IpAddr::V6(ip) => ip.segments()[..2] == [0x2001, 0xdb8],
            }
    }

    fn all(_: IpAddr) -> bool {
        true
    }

    /// `csv`'s table, built with `admit` as `public`, in a temporary file.
    fn built(csv: &str, limits: &Limits, admit: fn(IpAddr) -> bool) -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("a temporary file");
        build(csv.as_bytes(), file.as_file_mut(), "2026-12", limits, admit).expect("a valid CSV");
        file
    }

    fn open(file: &NamedTempFile, admit: fn(IpAddr) -> bool) -> GeoTable {
        GeoTable::open(file.path(), admit).expect("a valid table")
    }

    fn at(table: &GeoTable, ip: &str) -> Option<Place> {
        table.lookup(ip.parse().expect("a test address"))
    }

    fn placed(lat: f64, lon: f64, country: &[u8; 2]) -> Option<Place> {
        Some(Place {
            cell: cell(lat, lon),
            country: Country(*country),
        })
    }

    #[test]
    fn lookups_find_each_place_to_its_edges_with_runs_merged_and_gaps_keyed() {
        let table = open(&built(FIXTURE, &SMALL, all), documentation);
        // 10/8, gap, 127/8, gap, 192.0.2.0/25, ZZ and the gap after it, 198.51.100/24, gap, JP,
        // US, gap; FR, DE, JP, gap, AU, gap, US, gap.
        let counts = "GeoTable(2026-12: 11 IPv4, 8 IPv6, 5 pairs)";
        assert_eq!(format!("{table:?}"), counts);
        assert_eq!(table.month(), "2026-12");

        let us = placed(38.9, -77.04, b"US");
        let (au, jp) = (placed(-27.47, 153.02, b"AU"), placed(35.68, 139.69, b"JP"));
        let (fr, de) = (placed(48.86, 2.35, b"FR"), placed(52.52, 13.4, b"DE"));
        let expected = [
            ("8.8.8.8", None),
            ("192.0.2.0", us),
            ("192.0.2.127", us),
            ("::ffff:192.0.2.1", us),
            ("192.0.2.128", None),
            ("192.0.2.255", None),
            ("192.0.3.0", None),
            ("198.51.99.255", None),
            ("198.51.100.0", au),
            ("198.51.100.255", au),
            ("198.51.101.0", None),
            ("203.0.112.255", None),
            ("203.0.113.0", jp),
            ("203.0.113.127", jp),
            ("203.0.113.128", us),
            ("203.0.113.255", us),
            ("203.0.114.0", None),
            ("2001:db8::", fr),
            ("2001:db8::ffff:ffff:ffff:ffff", fr),
            ("2001:db8:0:1::", de),
            ("2001:db8:0:1:9000::", de),
            ("2001:db8:0:2::", jp),
            ("2001:db8:0:2:ffff:ffff:ffff:ffff", jp),
            ("2001:db8:0:3::", None),
            ("2001:db8:0:4:ffff:ffff:ffff:ffff", None),
            ("2001:db8:0:5::", au),
            ("2001:db8:0:5:ffff::", au),
            ("2001:db8:0:6::", None),
            ("2001:db8:0:9::", us),
            ("2001:db8:ffff:ffff:ffff:ffff:ffff:ffff", us),
            ("2001:db9::", None),
        ];
        for (ip, place) in expected {
            assert_eq!(at(&table, ip), place, "{ip}");
        }
    }

    #[test]
    fn special_purpose_ips_are_no_place_without_a_lookup() {
        let file = built(FIXTURE, &SMALL, all);
        let de = placed(52.52, 13.4, b"DE");
        let everything = open(&file, all);
        assert_eq!(
            [at(&everything, "10.0.0.1"), at(&everything, "127.0.0.1")],
            [de, de]
        );
        assert_eq!(at(&everything, "192.0.2.200"), None, "ZZ");

        let table = open(&file, public);
        for ip in [
            "10.0.0.1",
            "127.0.0.1",
            "::ffff:127.0.0.1",
            "192.0.2.1",
            "2001:db8::1",
        ] {
            assert_eq!(at(&table, ip), None, "{ip}");
        }

        let documented = open(&built(FIXTURE, &SMALL, documentation), all);
        assert_eq!(
            at(&documented, "10.0.0.1"),
            None,
            "the build's `public` refuses 10/8"
        );
        assert_eq!(at(&documented, "192.0.2.1"), placed(38.9, -77.04, b"US"));
    }

    #[test]
    fn a_csv_breaking_a_rule_is_refused() {
        let v4 = "192.0.2.0,192.0.2.63,NA,US,DC,Washington,38.9,-77.04\n";
        let v6 = "2001:db8::,2001:db8::ffff,EU,FR,IDF,Paris,48.86,2.35\n";
        let rows = |rows: &[&str]| rows.concat();
        let row = |from: &str, to: &str, rest: &str| format!("{from},{to},EU,{rest}\n");
        let cases = [
            (
                "out of order",
                rows(&[&row("192.0.2.64", "192.0.2.127", "FR,a,b,48,2"), v4, v6]),
            ),
            (
                "overlapping",
                rows(&[v4, &row("192.0.2.63", "192.0.2.99", "FR,a,b,48,2"), v6]),
            ),
            (
                "ends before it starts",
                rows(&[&row("192.0.2.9", "192.0.2.1", "FR,a,b,48,2"), v6]),
            ),
            (
                "two families",
                rows(&[&row("192.0.2.1", "2001:db8::", "FR,a,b,48,2"), v6]),
            ),
            (
                "IPv4 after IPv6",
                rows(&[v4, v6, &row("198.51.100.0", "198.51.100.9", "FR,a,b,4,2")]),
            ),
            (
                "latitude 91",
                rows(&[&row("192.0.2.0", "192.0.2.1", "FR,a,b,91,2"), v6]),
            ),
            (
                "longitude -180.5",
                rows(&[&row("192.0.2.0", "192.0.2.1", "FR,a,b,4,-180.5"), v6]),
            ),
            (
                "latitude NaN",
                rows(&[&row("192.0.2.0", "192.0.2.1", "FR,a,b,NaN,2"), v6]),
            ),
            (
                "country u1",
                rows(&[&row("192.0.2.0", "192.0.2.1", "u1,a,b,48,2"), v6]),
            ),
            (
                "5 fields",
                rows(&[&row("192.0.2.0", "192.0.2.1", "FR,48"), v6]),
            ),
            (
                "an address",
                rows(&[&row("192.0.2", "192.0.2.1", "FR,a,b,48,2"), v6]),
            ),
            ("IPv4 only", rows(&[v4])),
            ("too few countries", rows(&[v4, v6])),
        ];
        let errors = [
            "invalid GeoIP data: rows out of order",
            "invalid GeoIP data: rows out of order",
            "invalid GeoIP data: a row ends before it starts",
            "invalid GeoIP data: a row's ends are of two families",
            "invalid GeoIP data: an IPv4 row after IPv6",
            "invalid GeoIP data: a latitude or longitude",
            "invalid GeoIP data: a latitude or longitude",
            "invalid GeoIP data: a latitude or longitude",
            "invalid GeoIP data: a country is 2 capitals",
            "invalid GeoIP data: a latitude or longitude",
            "invalid GeoIP data: an address",
            "invalid GeoIP data: a file has IPv4 and IPv6 rows",
            "invalid GeoIP data: too few countries",
        ];
        let limits = Limits {
            countries: 3,
            ..SMALL
        };
        for ((case, csv), error) in cases.into_iter().zip(errors) {
            let result = build(
                csv.as_bytes(),
                Cursor::new(Vec::new()),
                "2026-12",
                &limits,
                all,
            );
            assert_eq!(result.expect_err(case).to_string(), error, "{case}");
        }
        // A row that `public` refuses, which has no place, is checked all the same.
        let csv = rows(&[&row("10.0.0.0", "10.0.0.1", "u1,a,b,48,2"), v6]);
        let result = build(
            csv.as_bytes(),
            Cursor::new(Vec::new()),
            "2026-12",
            &limits,
            public,
        );
        let error = result
            .expect_err("a refused row with country u1")
            .to_string();
        assert_eq!(error, "invalid GeoIP data: a country is 2 capitals");

        let over = |limits: Limits| {
            let result = build(
                FIXTURE.as_bytes(),
                Cursor::new(Vec::new()),
                "2026-12",
                &limits,
                all,
            );
            result.expect_err("over a cap").to_string()
        };
        let rows = over(Limits { rows: 12, ..SMALL });
        assert_eq!(rows, "GeoIP data over the cap of its size");
        let bytes = over(Limits {
            bytes: 500,
            ..SMALL
        });
        assert_eq!(bytes, "GeoIP data over the cap of its size");
        let bytes = u64::try_from(FIXTURE.len()).expect("a short fixture");
        built(
            FIXTURE,
            &Limits {
                rows: 13,
                bytes,
                ..SMALL
            },
            all,
        );
    }

    /// A `BufRead` over `data` that counts the bytes consumed.
    struct Counting<'a> {
        data: &'a [u8],
        consumed: usize,
    }

    impl Read for Counting<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.fill_buf()?.read(buf)?;
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for Counting<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Ok(self.data)
        }

        fn consume(&mut self, n: usize) {
            self.data = &self.data[n..];
            self.consumed += n;
        }
    }

    #[test]
    fn a_line_over_1_kib_is_refused_after_reading_1025_bytes() {
        let line = vec![b'1'; 2 << 20];
        let mut reader = Counting {
            data: &line,
            consumed: 0,
        };
        let result = build(&mut reader, Cursor::new(Vec::new()), "2026-12", &SMALL, all);
        assert!(matches!(
            result,
            Err(TableError::Invalid("a line over 1 KiB"))
        ));
        assert_eq!(reader.consumed, 1025);

        // A line of 1,024 bytes and its `\n` is the longest kept.
        let (head, tail) = FIXTURE.split_at(FIXTURE.find("Tokyo,Tokyo").expect("a JP row"));
        let longest = |pad| format!("{head}{}{tail}", "x".repeat(pad));
        let pad = 1024 - "203.0.113.0,203.0.113.127,AS,JP,Tokyo,Tokyo,35.68,139.69".len();
        built(&longest(pad), &SMALL, all);
        let result = build(
            longest(pad + 1).as_bytes(),
            Cursor::new(Vec::new()),
            "2026-12",
            &SMALL,
            all,
        );
        assert!(matches!(
            result,
            Err(TableError::Invalid("a line over 1 KiB"))
        ));
    }

    /// The fixture's rows up to the FR IPv6 row: both families and 5 countries, a valid CSV.
    fn head_of_fixture() -> &'static str {
        let end = FIXTURE.find("Paris,48.86,2.35\n").expect("an FR IPv6 row");
        &FIXTURE[..end + "Paris,48.86,2.35\n".len()]
    }

    /// A reader that fails, as a decoder does at a bad CRC or a cut.
    struct Failing;

    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::InvalidData.into())
        }
    }

    impl BufRead for Failing {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Err(io::ErrorKind::InvalidData.into())
        }

        fn consume(&mut self, _: usize) {}
    }

    #[test]
    fn a_read_error_after_valid_rows_is_an_invalid_file_not_its_end() {
        let head = head_of_fixture();
        built(head, &SMALL, all);
        let reader = head.as_bytes().chain(Failing);
        let result = build(reader, Cursor::new(Vec::new()), "2026-12", &SMALL, all);
        assert!(matches!(
            result,
            Err(TableError::Invalid("the file does not read"))
        ));
    }

    /// The download's decoder, as the Geo actor wraps it, refuses each cut of a `.gz`, though the
    /// rows before many cuts, in the IPv6 rows among them, would build.
    #[test]
    fn no_cut_of_a_gz_builds() {
        use flate2::{Compression, read::GzDecoder, write::GzEncoder};

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(head_of_fixture().as_bytes())
            .expect("in memory");
        let gz = encoder.finish().expect("in memory");
        let decoded = |gz| io::BufReader::new(GzDecoder::new(gz));
        let whole = build(
            decoded(&gz[..]),
            Cursor::new(Vec::new()),
            "2026-12",
            &SMALL,
            all,
        );
        whole.expect("the whole file builds");
        for cut in 0..gz.len() {
            let out = Cursor::new(Vec::new());
            let result = build(decoded(&gz[..cut]), out, "2026-12", &SMALL, all);
            assert!(
                matches!(result, Err(TableError::Invalid("the file does not read"))),
                "a cut at {cut} of {}: {result:?}",
                gz.len()
            );
        }
    }

    /// `n` single-address IPv4 rows, each with a pair of its own: the cells in turn, `AA` then `AB`.
    fn distinct_pairs(n: u32) -> String {
        let mut csv: String = (0..n)
            .map(|i| {
                let ip = Ipv4Addr::from_bits(0x0100_0000 + i);
                let (cell, country) = (
                    i % u32::from(CELLS),
                    if i < u32::from(CELLS) { "AA" } else { "AB" },
                );
                let (lat, lon) = (f64::from(cell / 360) - 89.5, f64::from(cell % 360) - 179.5);
                format!("{ip},{ip},EU,{country},a,b,{lat},{lon}\n")
            })
            .collect();
        csv.push_str("2001:db8::,2001:db8::1,EU,AA,a,b,0,0\n");
        csv
    }

    #[test]
    fn a_table_holds_at_most_65535_pairs() {
        let limits = Limits {
            countries: 1,
            ..LIMITS
        };
        let table = open(&built(&distinct_pairs(65_535), &limits, all), all);
        assert!(format!("{table:?}").ends_with(", 65535 pairs)"));
        let last = Ipv4Addr::from_bits(0x0100_0000 + 65_534).into();
        let cell = u16::try_from(65_534 - u32::from(CELLS)).expect("a cell");
        assert_eq!(
            table.lookup(last),
            Some(Place {
                cell,
                country: Country(*b"AB")
            })
        );

        let csv = distinct_pairs(65_536);
        let result = build(
            csv.as_bytes(),
            Cursor::new(Vec::new()),
            "2026-12",
            &limits,
            all,
        );
        assert!(matches!(result, Err(TableError::TooLarge("its pairs"))));
    }

    /// A change to a table's bytes.
    type Damage<'a> = &'a dyn Fn(&mut Vec<u8>);

    #[test]
    fn a_damaged_table_is_refused_on_open() {
        // 600 IPv4 records, so the IPv4 index holds 2 keys.
        let csv = distinct_pairs(600);
        let limits = Limits {
            countries: 1,
            ..LIMITS
        };
        let good = std::fs::read(built(&csv, &limits, all).path()).expect("the table reads");
        let np = u32::from_be_bytes(good[27..31].try_into().expect("4 bytes"));
        let pairs = good.len() - 4 * usize::try_from(np).expect("a small count");
        let damaged = |damage: Damage| {
            let mut bytes = good.clone();
            damage(&mut bytes);
            let file = NamedTempFile::new().expect("a temporary file");
            std::fs::write(file.path(), bytes).expect("the table writes");
            GeoTable::open(file.path(), all).map(|table| format!("{table:?}"))
        };
        assert!(damaged(&|_| {}).is_ok());
        let cases: [(&str, Damage); 5] = [
            ("a table's length", &|bytes| bytes.push(0)),
            ("not a Zeal GeoIP table", &|bytes| bytes[0] = b'X'),
            ("keys out of order", &|bytes| {
                bytes[64 + 6 * 512..][..4].fill(0)
            }),
            ("a pair out of range", &|bytes| {
                bytes[pairs..][..2].copy_from_slice(&CELLS.to_be_bytes())
            }),
            ("a pair out of range", &|bytes| {
                bytes[pairs + 2..][..2].copy_from_slice(b"a1")
            }),
        ];
        for (rule, damage) in cases {
            let error = damaged(damage).expect_err(rule);
            assert!(
                matches!(error, TableError::Invalid(found) if found == rule),
                "{rule}: {error}"
            );
        }
    }

    /// The real file at `$ZEAL_DBIP_CSV_GZ` builds and opens; prints counts and times only. Run with
    /// `cargo test -p launcher-core --lib a_real_file -- --ignored --nocapture`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a DB-IP City Lite download"]
    fn a_real_file_builds() {
        use std::{net::Ipv6Addr, time::Instant};

        let gz = std::env::var("ZEAL_DBIP_CSV_GZ").expect("ZEAL_DBIP_CSV_GZ names a .csv.gz");
        let gz = File::open(gz).expect("the file opens");
        let csv = io::BufReader::new(flate2::read::GzDecoder::new(gz));
        let mut file = NamedTempFile::new().expect("a temporary file");
        let started = Instant::now();
        build(csv, file.as_file_mut(), "2026-12", &LIMITS, public).expect("it builds");
        let built = started.elapsed();
        let table = open(&file, public);
        let size = file.as_file().metadata().expect("a table").len();
        let started = Instant::now();
        let ips = (0..1000u32).map(|i| match i % 2 {
            0 => IpAddr::from(Ipv4Addr::from_bits(i.wrapping_mul(2_654_435_761))),
            _ => IpAddr::from(Ipv6Addr::from_bits(u128::from(i) << 112 | 0x2400 << 112)),
        });
        let placed = ips.filter_map(|ip| table.lookup(ip)).count();
        let looked = started.elapsed();
        println!(
            "{table:?}: {size} B, built in {built:?}, 1,000 lookups in {looked:?}, {placed} placed"
        );
    }
}

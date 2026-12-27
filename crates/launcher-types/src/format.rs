//! Sizes, rates and CPU figures in words, and the Now table's figures of a node or of Zeal
//! ([`NowFigures`]). The UI and `zeal-headless top` share them, so both read the same.

use crate::{
    status::{NodeStatus, ZealStatus},
    thousands,
};

/// A size in decimal units, as disks are sold, with one decimal: `512 bytes`, `1.5 kB`,
/// `12.3 MB`, `1,834.5 GB`.
pub fn bytes(value: u64) -> String {
    const UNITS: [(u128, &str); 3] = [(1_000_000_000, "GB"), (1_000_000, "MB"), (1_000, "kB")];
    for (unit, name) in UNITS {
        let tenths = (u128::from(value) * 10 + unit / 2) / unit;
        if tenths >= 10 {
            let whole = u64::try_from(tenths / 10).unwrap_or(u64::MAX);
            return format!("{}.{} {name}", thousands(whole), tenths % 10);
        }
    }
    match value {
        1 => "1 byte".to_owned(),
        _ => format!("{value} bytes"),
    }
}

const KIB: u128 = 1024;
const MIB: u128 = KIB * 1024;
const GIB: u128 = MIB * 1024;

/// Tenths as `6.1`, or `16` when the decimal is zero.
fn tenths_text(tenths: u128) -> String {
    let whole = thousands(u64::try_from(tenths / 10).unwrap_or(u64::MAX));
    match tenths % 10 {
        0 => whole,
        decimal => format!("{whole}.{decimal}"),
    }
}

/// `value` in tenths of `unit`, rounded.
fn in_tenths(value: u64, unit: u128) -> u128 {
    (u128::from(value) * 10 + unit / 2) / unit
}

/// A memory size in binary units, as the OS tools count it: `6.1 GiB`, `16 GiB`, `650 MiB`,
/// `512 KiB`, `300 bytes`. One decimal from 1 GiB up, without a `.0`, so 16 GiB of RAM reads
/// `16 GiB`; whole MiB and KiB below. Disk sizes stay decimal ([`bytes`]).
pub fn mem_bytes(value: u64) -> String {
    if in_tenths(value, GIB) >= 10 {
        return format!("{} GiB", tenths_text(in_tenths(value, GIB)));
    }
    for (unit, name) in [(MIB, "MiB"), (KIB, "KiB")] {
        let whole = (u128::from(value) + unit / 2) / unit;
        if whole >= 1 {
            return format!("{whole} {name}");
        }
    }
    match value {
        1 => "1 byte".to_owned(),
        _ => format!("{value} bytes"),
    }
}

/// A part of a memory size, both in the whole's unit: `0.3 of 2 GiB`, `14.1 of 24 GiB`,
/// `300 of 900 MiB`.
pub fn mem_of(part: u64, whole: u64) -> String {
    if in_tenths(whole, GIB) >= 10 {
        return format!(
            "{} of {} GiB",
            tenths_text(in_tenths(part, GIB)),
            tenths_text(in_tenths(whole, GIB))
        );
    }
    let mib = |value: u64| (u128::from(value) + MIB / 2) / MIB;
    format!("{} of {} MiB", mib(part), mib(whole))
}

/// [`cores`] without the unit: one decimal (`2.4`), two below 0.1 (`0.05`).
pub fn cores_number(value: f64) -> String {
    let value = if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    };
    if value < 0.095 {
        format!("{value:.2}")
    } else {
        format!("{value:.1}")
    }
}

/// Logical CPUs kept busy: `2.4 cores`; 1.0 is one CPU fully busy.
pub fn cores(value: f64) -> String {
    format!("{} cores", cores_number(value))
}

/// Bytes a second, `—` when not measured.
pub fn per_sec(value: Option<u64>) -> String {
    value.map_or_else(|| "—".to_owned(), |v| format!("{}/s", bytes(v)))
}

/// A node's figures now, as the Now table and its Total row add them: its CPU, memory, data,
/// disk I/O (read and written) and network traffic (in and out), each a second.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NowFigures {
    pub cpu: Option<f64>,
    pub rss: Option<u64>,
    pub data: Option<u64>,
    pub disk: Option<u64>,
    pub net: Option<u64>,
}

/// The sum of the values known, `None` while none is.
fn add<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

impl NowFigures {
    /// A node's, from its entry in the status document; only its data while it does not run
    /// (`live`), as its last run's rates are not now.
    pub fn of(doc: Option<&NodeStatus>, live: bool) -> Self {
        let data = doc.and_then(|d| d.data_bytes);
        let Some(now) = doc.and_then(|d| d.now).filter(|_| live) else {
            return NowFigures {
                data,
                ..NowFigures::default()
            };
        };
        NowFigures {
            cpu: now.cpu_cores,
            rss: now.rss,
            data,
            disk: add(now.read_bps, now.write_bps),
            net: add(now.net_in_bps, now.net_out_bps),
        }
    }

    /// Zeal's own: it writes, and its reads and traffic are not measured.
    pub fn zeal(zeal: &ZealStatus) -> Self {
        NowFigures {
            cpu: zeal.cpu_cores,
            rss: zeal.rss,
            disk: zeal.written_bps,
            ..NowFigures::default()
        }
    }

    fn plus(self, other: Self) -> Self {
        NowFigures {
            cpu: add(self.cpu, other.cpu),
            rss: add(self.rss, other.rss),
            data: add(self.data, other.data),
            disk: add(self.disk, other.disk),
            net: add(self.net, other.net),
        }
    }

    /// The sum of `all`.
    pub fn total(all: impl IntoIterator<Item = Self>) -> Self {
        all.into_iter().fold(NowFigures::default(), Self::plus)
    }

    /// Its cells: CPU, Memory, Chain size, Disk I/O, Network.
    pub fn cells(&self) -> [String; 5] {
        let dash = || "—".to_owned();
        [
            self.cpu.map_or_else(dash, cores),
            self.rss.map_or_else(dash, mem_bytes),
            self.data.map_or_else(dash, bytes),
            per_sec(self.disk),
            per_sec(self.net),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_sizes() {
        assert_eq!(bytes(0), "0 bytes");
        assert_eq!(bytes(1), "1 byte");
        assert_eq!(bytes(949), "949 bytes");
        assert_eq!(bytes(1_500), "1.5 kB");
        assert_eq!(bytes(12_345_678), "12.3 MB");
        assert_eq!(bytes(999_999_999), "1.0 GB");
        assert_eq!(bytes(299_960_000_000), "300.0 GB");
        assert_eq!(bytes(1_834_512_000_000), "1,834.5 GB");
        assert_eq!(bytes(u64::MAX), "18,446,744,073.7 GB");
    }

    #[test]
    fn memory_sizes_are_binary() {
        const GIB: u64 = 1 << 30;
        assert_eq!(mem_bytes(16 * GIB), "16 GiB");
        assert_eq!(mem_bytes(6_549_000_000), "6.1 GiB");
        assert_eq!(mem_bytes(GIB + GIB / 2), "1.5 GiB");
        assert_eq!(mem_bytes(1_234 * GIB), "1,234 GiB");
        assert_eq!(mem_bytes(650 << 20), "650 MiB");
        assert_eq!(mem_bytes(40 << 20), "40 MiB");
        // Just under 1 GiB rounds to it rather than to 1,024 MiB.
        assert_eq!(mem_bytes(GIB - 1), "1 GiB");
        assert_eq!(mem_bytes(300 << 10), "300 KiB");
        assert_eq!(mem_bytes(300), "300 bytes");
        assert_eq!(mem_bytes(1), "1 byte");
        assert_eq!(mem_bytes(0), "0 bytes");
        assert_eq!(mem_of(GIB * 3 / 10, 2 * GIB), "0.3 of 2 GiB");
        assert_eq!(mem_of(14 * GIB + GIB / 10, 24 * GIB), "14.1 of 24 GiB");
        assert_eq!(mem_of(0, 2 * GIB), "0 of 2 GiB");
        assert_eq!(mem_of(300 << 20, 900 << 20), "300 of 900 MiB");
    }
}

//! GeoIP: where an IP is, to a 1° cell and a country, from DB-IP City Lite (CC BY 4.0) reduced to
//! Zeal's own [`table`]. Lookups read that file on this computer, so no IP is sent anywhere
//! ([SECURITY.md](../../../docs/SECURITY.md#untrusted-input)).

pub mod table;

pub use table::{GeoTable, Limits, TableError};

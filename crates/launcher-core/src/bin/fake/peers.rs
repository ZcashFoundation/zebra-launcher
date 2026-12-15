//! fake-zebrad's peers, from the JSON file `FAKE_ZEBRAD_PEERS` names, read again at each request
//! so a test can change them while the fake runs: `getpeerinfo`, `getnodeaddresses` in both
//! modes, and the address-book gauges on `/metrics`. The file's keys are in fake-zebrad's doc
//! table. Included by fake-zebrad with `#[path]`.

use std::borrow::Cow;

use serde_json::{Map, Value};

/// A JSON-RPC error: its code and message.
pub type Refusal = (i64, String);

/// The gauges `gauges` sets, in its order, and the one `v2` sets.
const GAUGES: [&str; 6] = [
    "candidate_set_recently_live",
    "candidate_set_disconnected",
    "candidate_set_pending",
    "candidate_set_gossiped",
    "candidate_set_failed",
    "zakura_p2p_conn_active",
];

/// The fields of a book entry that the default answer keeps.
const GOSSIPED_FIELDS: [&str; 5] = ["time", "services", "address", "port", "network"];

/// The file: `None` without the variable, the error's text when it cannot be read.
fn read() -> Option<Result<Map<String, Value>, String>> {
    let path = std::env::var_os("FAKE_ZEBRAD_PEERS")?;
    let bytes = std::fs::read(&path).map_err(|err| format!("the peers file: {err}"));
    Some(bytes.and_then(|bytes| {
        serde_json::from_slice(&bytes).map_err(|err| format!("the peers file: {err}"))
    }))
}

/// The file's list under `key`, empty when it has none.
fn list(file: &mut Map<String, Value>, key: &str) -> Vec<Value> {
    match file.remove(key) {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    }
}

/// `getpeerinfo` from the file's `peers`; `None` without the variable, for the canned list.
pub fn peer_info() -> Option<Result<Value, Refusal>> {
    let file = read()?.map_err(|err| (-32000, err));
    Some(file.map(|mut file| Value::Array(list(&mut file, "peers"))))
}

/// `getnodeaddresses` with `params`: absent as Zakura and without the variable, else as the
/// file's `verbose` switch says. With `verbose` (the third parameter) the answer is the file's
/// `book`; without, its entries that are not `inbound`, with the fields zebrad gossips.
pub fn node_addresses(params: Option<&Value>, zakura: bool) -> Result<Value, Refusal> {
    let absent = || (-32601, "Method not found".to_owned());
    let file = match read() {
        Some(file) if !zakura => file.map_err(|err| (-32000, err)),
        _ => Err(absent()),
    };
    let mut file = file?;
    let verbose = params.and_then(|params| params.get(2)) == Some(&Value::Bool(true));
    let switch = file
        .get("verbose")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let book = list(&mut file, "book");
    match (switch.as_deref(), verbose) {
        (Some("absent"), _) => Err(absent()),
        (Some("refuse"), true) => Err((
            -8,
            "verbose needs RPC authentication: set rpc.enable_cookie_auth".to_owned(),
        )),
        (None, true) => Ok(Value::Array(book)),
        _ => Ok(book
            .into_iter()
            .filter(|entry| entry.get("inbound") != Some(&Value::Bool(true)))
            .map(|entry| {
                let kept = GOSSIPED_FIELDS
                    .iter()
                    .filter_map(|&field| Some((field.to_owned(), entry.get(field)?.clone())));
                Value::Object(kept.collect())
            })
            .collect()),
    }
}

/// `page` with the values of the file's `gauges` and `v2` in place of its own, its labels kept,
/// and the file's `metrics` text after it; as it is without the file or those keys.
pub fn metrics(page: &'static str) -> Cow<'static, str> {
    let Some(Ok(file)) = read() else {
        return page.into();
    };
    let gauges = file.get("gauges").and_then(Value::as_array);
    let mut values = gauges.cloned().unwrap_or_default();
    values.resize(5, Value::Null);
    values.push(file.get("v2").cloned().unwrap_or(Value::Null));
    let lines = page.lines().map(|line| {
        let name = line.split(['{', ' ']).next().unwrap_or_default();
        let value = (GAUGES.iter().position(|gauge| *gauge == name))
            .and_then(|i| values.get(i))
            .filter(|value| !value.is_null());
        match (value, line.rsplit_once(' ')) {
            (Some(value), Some((series, _))) => format!("{series} {value}\n"),
            _ => format!("{line}\n"),
        }
    });
    let mut page = lines.collect::<String>();
    page.push_str(
        file.get("metrics")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    page.into()
}

//! The website's backend (docs/WEB.md). A command goes as `POST /api/v1/invoke/<cmd>` with
//! Tauri's argument object. While the page is shown, `web_poll` comes every 5 s (every second
//! while one of its writes runs, and once after) and answers `{server_now_ms, nodes, statuses,
//! herds, owns, tick}`: the `nodes`, `status` (`{node, value}`), `herd` and `owns` (what
//! headless.toml owns) handlers get what changed, then `tick` the full tick; and `log_history` comes every second for the log streamed. Nothing
//! feeds the other events: no stale process (`Status.stale` says it), update or window.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, SystemTime},
};

use launcher_types::events::{HERD, NODES, STATUS, TICK};
use launcher_types::{
    FirstRunInfo, NodeId, OpenTarget, UpdateInfo, UpdateMode, UpdateState,
    web::{OWNS, WRITES, WebSession},
};
use leptos::task::spawn_local;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, RequestInit, Response};

use crate::{
    api::HistoryArgs,
    app::{App, WAKE_SLACK},
    clock,
    pages::sign_in::SignIn,
    tauri,
};

/// A `log_history` answer this long was cut at the server's 256 KiB: the next comes at once.
const CUT: usize = 192 * 1024;
const RELEASES_URL: &str = "https://github.com/ZcashFoundation/zebra-launcher/releases";

/// The events `web_poll` feeds, each with its key in the answer and whether that key holds a
/// list of them. The tests list the events it does not feed.
const FED: [(&str, &str, bool); 5] = [
    (NODES, "nodes", false),
    (STATUS, "statuses", true),
    (HERD, "herds", true),
    (OWNS, OWNS, false),
    (TICK, "tick", false),
];

/// An event and its value's JSON: one part of a `web_poll` answer.
type Part = (&'static str, String);

/// How long the shown page goes without a `web_poll` answer before it says it lost contact
/// with the server: three polls' time.
const LOST_AFTER: Duration = Duration::from_secs(15);

/// When the page last heard from the server: the last `web_poll` answer by the wall clock, and
/// by the page's monotonic clock the time its wait for one counts from, that answer or the
/// polls' last start since.
#[derive(Default)]
struct Contact {
    mono: Duration,
    wall: Option<SystemTime>,
    /// An answer came since the polls' last start, or since a sleep.
    answered: bool,
    /// The clocks at the last [`Contact::step`]: monotonic, then wall.
    read: Option<(Duration, SystemTime)>,
}

impl Contact {
    /// A `web_poll` answer at `mono` and `wall`.
    fn heard(&mut self, mono: Duration, wall: SystemTime) {
        (self.mono, self.wall, self.answered) = (mono, Some(wall), true);
    }

    /// The polls start at `mono` and `wall`: the page is shown again, or signed in again. The
    /// wait counts from now, but the values are still the last answer's, as old as its time;
    /// with no answer yet, the start is that time.
    fn shown(&mut self, mono: Duration, wall: SystemTime) {
        self.mono = mono;
        self.wall.get_or_insert(wall);
        self.answered = false;
    }

    /// The page's step each second at `mono` and `wall`. A step much longer by the wall clock
    /// than by the monotonic one spanned a sleep of the browser's computer, which may send no
    /// `visibilitychange` for it: the last answer is as old as the sleep, so the clock waits
    /// for the next one. Returns whether the step spanned a sleep.
    fn step(&mut self, mono: Duration, wall: SystemTime) -> bool {
        let slept = self.read.is_some_and(|(last_mono, last_wall)| {
            let walled = wall.duration_since(last_wall).unwrap_or_default();
            walled > mono.saturating_sub(last_mono) + WAKE_SLACK
        });
        self.read = Some((mono, wall));
        if slept {
            self.answered = false;
        }
        slept
    }

    /// Whether the page's clock waits at `mono`: no answer came since the polls' start, or
    /// none for [`LOST_AFTER`]. Moved on, it would read the values as that old.
    fn holds(&self, mono: Duration) -> bool {
        !self.answered || self.lost(mono).is_some()
    }

    /// Since when the page has heard nothing, once its wait is [`LOST_AFTER`] or more at `mono`.
    fn lost(&self, mono: Duration) -> Option<SystemTime> {
        self.wall
            .filter(|_| mono.saturating_sub(self.mono) >= LOST_AFTER)
    }
}

/// The page's polls. `polls` and `logs` are bumped at each start: a loop of an older one ends.
#[derive(Default)]
struct Feed {
    handlers: HashMap<String, Vec<js_sys::Function>>,
    shown: bool,
    polls: u32,
    logs: u32,
    /// A poll is due at once: a write ended, or the page asked (`set_ui_visible(true)`).
    due: bool,
    writes: u32,
    /// The log streamed: its node, the next `seq` to ask for, and its handler.
    log: Option<(NodeId, u64, js_sys::Function)>,
    /// The parts of the last `web_poll` answer.
    last: HashSet<Part>,
    /// The server's clock less the browser's at the last 12 answers, in ms.
    offsets: VecDeque<i64>,
    /// When the page last heard from the server ([`lost_contact`]).
    contact: Contact,
    /// The sign-in page is up: nothing more is asked.
    signed_out: bool,
    /// `GET /api/v1/session`'s answer, once the app is mounted.
    session: Option<WebSession>,
}

thread_local! {
    static FEED: RefCell<Feed> = RefCell::default();
}

fn with<R>(change: impl FnOnce(&mut Feed) -> R) -> R {
    FEED.with(|feed| change(&mut feed.borrow_mut()))
}

/// Reads the session, then mounts the app, or the sign-in page without one.
pub async fn start() {
    let session = match fetch("GET", "/api/v1/session", None).await {
        Ok((200, text)) => js_sys::JSON::parse(&text).and_then(tauri::from_js::<WebSession>),
        Ok((401, _)) => return signed_out(None),
        _ => Err(JsValue::NULL),
    };
    match session {
        Ok(session) => {
            with(|feed| feed.session = Some(session));
            leptos::mount::mount_to_body(App);
        }
        Err(_) => signed_out(Some("Zeal did not answer: reload the page to try again.")),
    }
}

/// Shows the sign-in page over the app, which turns inert, once, and stops asking the server
/// until a sign-in [`resume`]s.
fn signed_out(note: Option<&'static str>) {
    if !with(|feed| std::mem::replace(&mut feed.signed_out, true)) {
        let app = web_sys::window().and_then(|w| w.document()?.query_selector(".app").ok()?);
        let _ = app.map(|app| app.set_attribute("inert", ""));
        leptos::mount::mount_to_body(move || leptos::view! { <SignIn note /> });
    }
}

/// Whether a sign-in that gave `after` may carry on in the page mounted for `before`, keeping
/// what the pages hold (an unsaved node Settings or Zeal settings draft): the same session but for its
/// time left. A page with no app yet, or one for another role or another server, reloads.
fn resumes(before: Option<&WebSession>, after: &WebSession) -> bool {
    before.is_some_and(|before| {
        let before = WebSession {
            expires_in: after.expires_in,
            ..before.clone()
        };
        before == *after
    })
}

/// After a sign-in over the app: carries on in the page, which turns live again and polls,
/// when the new session [`resumes`] the one it was mounted for, and returns whether it did; the
/// caller reloads otherwise.
pub async fn resume() -> bool {
    let session = match fetch("GET", "/api/v1/session", None).await {
        Ok((200, text)) => js_sys::JSON::parse(&text).and_then(tauri::from_js::<WebSession>),
        _ => return false,
    };
    let Ok(session) = session else {
        return false;
    };
    let resumed = with(|feed| {
        let resumed = resumes(feed.session.as_ref(), &session);
        if resumed {
            (feed.session, feed.signed_out) = (Some(session), false);
        }
        resumed
    });
    if resumed {
        let app = web_sys::window().and_then(|w| w.document()?.query_selector(".app").ok()?);
        let _ = app.map(|app| app.remove_attribute("inert"));
        if let Some(loops) = with(|feed| feed.shown.then(|| next_loops(feed))) {
            spawn_loops(loops);
        }
    }
    resumed
}

/// Sends `body` as JSON to the server's `path`, and returns the answer's status and text.
pub async fn fetch(method: &str, path: &str, body: Option<&str>) -> Result<(u16, String), JsValue> {
    let init = RequestInit::new();
    init.set_method(method);
    if let Some(body) = body {
        let headers = Headers::new()?;
        headers.set("Content-Type", "application/json")?;
        init.set_headers(&headers);
        init.set_body(&JsValue::from_str(body));
    }
    let window = web_sys::window().ok_or("no window")?;
    let response: Response = JsFuture::from(window.fetch_with_str_and_init(path, &init))
        .await?
        .dyn_into()?;
    let text = JsFuture::from(response.text()?).await?;
    Ok((response.status(), text.as_string().unwrap_or_default()))
}

/// What an invoke's status gives its caller: the value (200); the command's error as Tauri
/// rejects with it, which `ApiError` and `ApplyError` read (422); the sign-in page (401); or a
/// fixed message, never the answer's body (a proxy's 504 says the command may still be at work).
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Value,
    Error,
    SignedOut,
    Refused(&'static str),
}

fn outcome(status: u16) -> Outcome {
    match status {
        200 => Outcome::Value,
        422 => Outcome::Error,
        401 => Outcome::SignedOut,
        403 => Outcome::Refused("this session may not do that"),
        503 => Outcome::Refused("Zeal is busy: try again in a moment"),
        // The proxy in front stopped waiting: a start that downloads its release, or a stop
        // with a long grace, goes on on the server.
        504 => Outcome::Refused(
            "the proxy stopped waiting, but Zeal may still be at it: watch the node's status",
        ),
        // The website's limits (docs/WEB.md, "Commands"): a retry fails the same way.
        413 => Outcome::Refused(
            "the request is too large for the website: a config may have at most 64 KiB",
        ),
        400 | 404 | 405 | 408 => Outcome::Refused("the website refused the request"),
        _ => Outcome::Refused("Zeal did not answer the request"),
    }
}

/// Invokes `cmd` and returns its value's JSON; none once signed out, as the pages' timers run on.
async fn call(cmd: &str, args: &JsValue) -> Result<String, JsValue> {
    if with(|feed| feed.signed_out) {
        return Err("not signed in".into());
    }
    let (status, text) = fetch("POST", &format!("/api/v1/invoke/{cmd}"), Some(&json(args))).await?;
    match outcome(status) {
        Outcome::Value => Ok(text),
        Outcome::Error => Err(js_sys::JSON::parse(&text)?),
        Outcome::SignedOut => {
            signed_out(None);
            Err("not signed in".into())
        }
        Outcome::Refused(message) => Err(message.into()),
    }
}

/// Invokes `cmd` with Tauri's argument object, and returns its value or its error.
pub async fn invoke(cmd: &str, args: &JsValue) -> Result<JsValue, JsValue> {
    // While a write runs, `web_poll` comes every second, and once more after.
    let write = WRITES.contains(&cmd);
    with(|feed| feed.writes += u32::from(write));
    let text = call(cmd, args).await;
    with(|feed| {
        feed.writes -= u32::from(write);
        feed.due |= write;
    });
    if cmd == "list_nodes" {
        // Its caller applies this list now, with no await between: the next poll feeds its
        // own list, so a list older than the last poll's cannot stay.
        with(|feed| forget_nodes(&mut feed.last));
    }
    js_sys::JSON::parse(&text?)
}

/// Forgets the last poll's node list in its parts `last`: the next poll feeds its list again,
/// over a list applied outside the polls (`list_nodes`), which may be older.
fn forget_nodes(last: &mut HashSet<Part>) {
    last.retain(|part| part.0 != NODES);
}

/// Keeps `handler` for the `event`s the polls feed.
pub fn listen(event: &str, handler: &js_sys::Function) {
    let handler = handler.clone();
    with(|feed| feed.handlers.entry(event.into()).or_default().push(handler));
}

/// Starts the polls, with one at once, while the page is `shown` (`set_ui_visible`).
pub fn set_shown(shown: bool) {
    let start = with(|feed| {
        let start = shown && !feed.shown;
        (feed.shown, feed.due) = (shown, !start);
        start.then(|| next_loops(feed))
    });
    if let Some(loops) = start {
        spawn_loops(loops);
    }
}

/// Ends the polls' loops under way, and returns the generations of the next.
fn next_loops(feed: &mut Feed) -> (u32, u32) {
    feed.polls = feed.polls.wrapping_add(1);
    feed.logs = feed.logs.wrapping_add(1);
    (feed.polls, feed.logs)
}

/// Starts the polls' loops of generations `polls` and `logs`, with one poll at once.
fn spawn_loops((polls, logs): (u32, u32)) {
    // A page shown again, or signed in again, counts its wait for an answer from now.
    with(|feed| feed.contact.shown(clock::mono(), clock::now()));
    spawn_local(poll_loop(polls));
    spawn_local(log_loop(logs));
}

fn running(feed: &Feed, loop_of: u32, current: u32) -> bool {
    feed.shown && !feed.signed_out && loop_of == current
}

async fn poll_loop(generation: u32) {
    let mut waited = 5;
    while with(|feed| running(feed, generation, feed.polls)) {
        if with(|feed| std::mem::take(&mut feed.due) | (waited >= 5) | (feed.writes > 0)) {
            waited = 0;
            poll(generation).await;
        }
        clock::sleep(1000).await;
        waited += 1;
    }
}

/// Since when the shown page has heard nothing from the server, once that is [`LOST_AFTER`] or
/// more: Zeal on the server stopped, the network dropped, or the proxy answers an error. `None`
/// while the page is hidden or signed out, which asks nothing.
pub fn lost_contact() -> Option<SystemTime> {
    let mono = clock::mono();
    with(|feed| {
        (feed.shown && !feed.signed_out)
            .then(|| feed.contact.lost(mono))
            .flatten()
    })
}

/// The page's step each second, at `now` and `mono`: after a sleep of the browser's computer
/// the clock waits for an answer ([`Contact::step`]), and a poll is due at once.
pub fn wake_check(now: SystemTime, mono: Duration) {
    with(|feed| {
        if feed.contact.step(mono, now) {
            feed.due = true;
        }
    });
}

/// Whether the shown page's clock waits for the server: no `web_poll` answer came since the
/// page was shown or signed in again, or none for a while ([`lost_contact`]). Its values are
/// as old as the last answer.
pub fn holds_clock() -> bool {
    let mono = clock::mono();
    with(|feed| feed.shown && !feed.signed_out && feed.contact.holds(mono))
}

/// Asks for `web_poll` and feeds what changed. A refusal or a failure waits for the next poll;
/// with none answered for a while the page has lost contact ([`lost_contact`]).
async fn poll(generation: u32) {
    let text = call("web_poll", &js_sys::Object::new()).await;
    let Some(answer) = text.ok().and_then(|text| js_sys::JSON::parse(&text).ok()) else {
        return;
    };
    let local = js_sys::Date::now();
    let tick = get(&answer, "tick");
    let values = by_event(|key, list| match get(&answer, key) {
        value if value.is_undefined() => Vec::new(),
        value if list => value
            .dyn_into::<js_sys::Array>()
            .map_or(Vec::new(), |list| list.to_vec()),
        value => vec![value],
    });
    let parts: Vec<Part> = values
        .iter()
        .map(|(event, value)| (*event, json(value)))
        .collect();
    let feeds = with(|feed| {
        if !running(feed, generation, feed.polls) {
            return Vec::new();
        }
        feed.contact.heard(clock::mono(), clock::now());
        for server in [get(&answer, "server_now_ms"), get(&tick, "at_ms")] {
            if let Some(server) = server.as_f64() {
                // The difference of two times in ms is far inside i64; a float saturates anyway.
                clock::set_offset(offset(&mut feed.offsets, (server - local) as i64));
            }
        }
        let feeds: Vec<usize> = fed(&feed.last, &parts).collect();
        feed.last = parts.into_iter().collect();
        feeds
    });
    for (event, value) in feeds.into_iter().map(|index| &values[index]) {
        let handlers = with(|feed| feed.handlers.get(*event).cloned().unwrap_or_default());
        let wrapped = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&wrapped, &"payload".into(), value);
        for handler in handlers {
            // A handler reports its own failures.
            let _ = handler.call1(&JsValue::NULL, &wrapped);
        }
    }
}

/// An answer's values in [`FED`]'s order, each with its event. `values(key, list)` gives a key's
/// values: none for a key the answer lacks.
fn by_event<V>(mut values: impl FnMut(&str, bool) -> Vec<V>) -> Vec<(&'static str, V)> {
    let mut by_event = Vec::new();
    for (event, key, list) in FED {
        by_event.extend(values(key, list).into_iter().map(|value| (event, value)));
    }
    by_event
}

/// Which of an answer's `parts` are fed after the last answer's `last`: the node list, each
/// status and each herd when the last answer had no part with the same JSON, and the tick always.
fn fed<'a>(last: &'a HashSet<Part>, parts: &'a [Part]) -> impl Iterator<Item = usize> + 'a {
    let keep = |(_, part): &(usize, &Part)| part.0 == TICK || !last.contains(*part);
    parts
        .iter()
        .enumerate()
        .filter(keep)
        .map(|(index, _)| index)
}

/// Adds a sample of the server's clock less the browser's, and returns the largest of the last
/// 12: each is the true offset less an answer's delay, and the last 12 follow a clock that steps.
fn offset(samples: &mut VecDeque<i64>, sample: i64) -> i64 {
    if samples.len() == 12 {
        samples.pop_front();
    }
    samples.push_back(sample);
    samples.iter().copied().max().unwrap_or(sample)
}

fn get(object: &JsValue, key: &str) -> JsValue {
    js_sys::Reflect::get(object, &key.into()).unwrap_or(JsValue::UNDEFINED)
}

/// The JSON of `value`: empty for one JSON has none, such as `undefined`.
pub fn json(value: &JsValue) -> String {
    let text = js_sys::JSON::stringify(value).ok();
    text.and_then(|text| text.as_string()).unwrap_or_default()
}

/// Streams a log from its `seq` to its handler while the page is shown (`subscribe_logs`), in
/// place of any other, or none (`unsubscribe_logs`).
pub fn stream_logs(log: Option<(NodeId, u64, js_sys::Function)>) {
    let generation = with(|feed| {
        feed.log = log;
        feed.logs = feed.logs.wrapping_add(1);
        feed.logs
    });
    spawn_local(log_loop(generation));
}

/// Asks for the log's lines every second, and at once after an answer that was cut, each time
/// from the last line's `seq` + 1, so no line comes twice.
async fn log_loop(generation: u32) {
    while let Some(args) = with(|feed| {
        let (node, since, _) = feed
            .log
            .as_ref()
            .filter(|_| running(feed, generation, feed.logs))?;
        tauri::to_js(&HistoryArgs {
            node,
            since: *since,
        })
        .ok()
    }) {
        let text = call("log_history", &args).await.unwrap_or_default();
        if !(feed_log(generation, &text) && text.len() >= CUT) {
            clock::sleep(1000).await;
        }
    }
}

/// Passes a `log_history` answer to the log's handler unless the stream changed meanwhile, and
/// returns whether it did.
fn feed_log(generation: u32, text: &str) -> bool {
    let lines = js_sys::JSON::parse(text).and_then(|lines| lines.dyn_into::<js_sys::Array>());
    let Ok(lines) = lines else {
        return false;
    };
    let seq = get(&lines.at(-1), "seq").as_f64();
    let handler = with(|feed| {
        let current = running(feed, generation, feed.logs);
        let (_, since, handler) = feed.log.as_mut().filter(|_| current)?;
        // A seq is a whole number below 2^53, as JSON carries it; a float saturates anyway.
        *since = seq.map_or(*since, |seq| (seq as u64).saturating_add(1));
        Some(handler.clone())
    });
    if let Some(handler) = &handler
        && lines.length() > 0
    {
        // The handler reports a batch that does not deserialize.
        let _ = handler.call1(&JsValue::NULL, &lines);
    }
    handler.is_some()
}

/// Asks for a path on the server (`pick_data_dir`, `pick_program`), which the server checks as
/// the desktop does: `None` when cancelled or left empty.
pub fn ask_path(question: &str) -> Option<String> {
    let answer = web_sys::window()?.prompt_with_message(question).ok()??;
    Some(answer.trim().to_owned()).filter(|path| !path.is_empty())
}

/// Opens a web target of `open_path` in a new tab; the server's folders and pages open nowhere.
pub fn open(target: OpenTarget) -> Result<(), String> {
    let url = match target {
        OpenTarget::ReleasesPage => RELEASES_URL,
        OpenTarget::Repo => "https://github.com/ZcashFoundation/zebra-launcher",
        OpenTarget::DbIp => "https://db-ip.com",
        OpenTarget::CcBy => "https://creativecommons.org/licenses/by/4.0/",
        _ => return Err("only the desktop app opens that".into()),
    };
    let window = web_sys::window().ok_or("no window")?;
    let opened = window.open_with_url_and_target_and_features(url, "_blank", "noopener");
    opened
        .map(drop)
        .map_err(|_| "the browser did not open it".into())
}

/// Whether the session is an admin's, who may change things: a viewer only reads.
pub fn is_admin() -> bool {
    with(|feed| {
        feed.session
            .as_ref()
            .is_some_and(|s| s.role == launcher_types::web::Role::Admin)
    })
}

/// Whether the server runs the releases Zeal downloads: zeal-headless runs on Linux only, where
/// Zebra and Zakura publish binaries, so once the session is read it always does.
pub fn releases_offered() -> bool {
    with(|feed| feed.session.is_some())
}

/// The name the server's config gives this Zeal, once a session told it: a sign-in after one
/// ended names the server, a first one cannot (without a session the server tells nothing).
pub fn server_name() -> Option<String> {
    Some(session(|s| s.name.clone())).filter(|name| !name.is_empty())
}

/// A text of the session's, `""` before it is read.
fn session(text: impl FnOnce(&WebSession) -> String) -> String {
    with(|feed| feed.session.as_ref().map(text).unwrap_or_default())
}

/// `get_first_run_info` on the website: never a first run, and the server's data folder.
pub fn first_run_info() -> FirstRunInfo {
    FirstRunInfo {
        is_first_run: false,
        default_data_dir: session(|s| s.default_data_dir.clone()),
        free_bytes_at_default: None,
    }
}

/// `get_update_info` on the website: the server's version, which no browser updates.
pub fn update_info() -> UpdateInfo {
    UpdateInfo {
        state: UpdateState::Idle,
        mode: UpdateMode::Off,
        current_version: session(|s| s.version.clone()),
        last_successful_check: None,
        stale_check_warning: false,
        can_install: false,
        releases_url: RELEASES_URL.into(),
        health_failure: None,
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::events;

    use super::*;

    #[test]
    fn statuses_map_to_a_value_an_error_the_sign_in_page_or_a_fixed_message() {
        assert_eq!(outcome(200), Outcome::Value);
        assert_eq!(outcome(422), Outcome::Error);
        assert_eq!(outcome(401), Outcome::SignedOut);
        for status in [403, 503, 400, 404, 413, 500] {
            assert!(matches!(outcome(status), Outcome::Refused(_)), "{status}");
        }
        assert_ne!(outcome(403), outcome(503));
    }

    /// W24 (bug sweep 5): a `web_poll` that failed (Zeal on the server stopped, the network
    /// dropped, the proxy answered 502) or never answered went unnoticed: the page showed its
    /// last poll as live while its clock ran on, so every running node read "RPC not answering",
    /// then a Problem with a Restart that could not reach the server. Three polls' time with no
    /// answer is now lost contact, since the last answer, until the next.
    #[test]
    fn a_page_that_hears_nothing_says_since_when() {
        let wall = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let mono = Duration::from_secs;
        let mut contact = Contact::default();
        contact.heard(mono(100), wall(1_000));
        assert_eq!(contact.lost(mono(105)), None);
        assert_eq!(contact.lost(mono(114)), None);
        assert_eq!(contact.lost(mono(115)), Some(wall(1_000)));
        assert_eq!(contact.lost(mono(400)), Some(wall(1_000)));
        contact.heard(mono(401), wall(1_301));
        assert_eq!(contact.lost(mono(402)), None);
    }

    /// R15: a browser that sends no `visibilitychange` before a suspend kept the page shown
    /// through an hour's sleep, its monotonic clock stood still, and its last answer still
    /// counted: the clock jumped an hour over values from before the sleep, so healthy nodes
    /// read "RPC not answering" until the next poll landed. A step that spanned a sleep holds
    /// the clock until an answer comes, and asks for one at once.
    #[test]
    fn a_sleep_holds_the_clock_until_an_answer() {
        let wall = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let mono = Duration::from_secs;
        let mut contact = Contact::default();
        contact.heard(mono(100), wall(1_000));
        assert!(!contact.step(mono(100), wall(1_000)));
        assert!(!contact.step(mono(101), wall(1_001)));
        assert!(!contact.holds(mono(101)));
        // The lid closed for an hour; performance.now() did not move.
        assert!(contact.step(mono(102), wall(1_002 + 3_600)), "a sleep");
        assert!(contact.holds(mono(102)));
        assert!(!contact.step(mono(103), wall(1_003 + 3_600)));
        contact.heard(mono(104), wall(1_004 + 3_600));
        assert!(!contact.holds(mono(105)));
    }

    /// W24 (bug sweep 5, review): a page shown again with the server down said "no answer
    /// since" the show, and its clock ran on from 2 s after the show over values from before
    /// the hide, so every running node read "RPC not answering" until the banner came. A show
    /// counts the wait from then but keeps the last answer's time, and holds the clock until an
    /// answer comes. A first start, with no answer yet, counts from the start.
    #[test]
    fn a_page_shown_again_waits_for_an_answer() {
        let wall = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let mono = Duration::from_secs;
        let mut contact = Contact::default();
        contact.shown(mono(0), wall(900));
        assert!(contact.holds(mono(1)), "no answer yet");
        assert_eq!(contact.lost(mono(15)), Some(wall(900)));
        contact.heard(mono(16), wall(1_000));
        assert!(!contact.holds(mono(17)));
        // Hidden, then shown again 10 minutes on, with the server down.
        contact.shown(mono(616), wall(1_600));
        assert!(contact.holds(mono(620)), "the clock waits for an answer");
        assert_eq!(contact.lost(mono(630)), None);
        assert_eq!(
            contact.lost(mono(631)),
            Some(wall(1_000)),
            "since the last answer"
        );
        assert!(contact.holds(mono(700)));
        contact.heard(mono(701), wall(1_685));
        assert!(!contact.holds(mono(702)));
        assert_eq!(contact.lost(mono(702)), None);
    }

    /// W26 (bug sweep 5): a sign-in after the session ended mid-use (its 8 h passed, a newer
    /// sign-in ended it, or the token was rotated) reloaded the page, which dropped unsaved
    /// node Settings (with its config draft) and Zeal settings drafts. The same session but for its time left now
    /// carries on in the page; another role or another server still reloads.
    #[test]
    fn a_sign_in_to_the_same_session_keeps_the_page() {
        let admin = WebSession {
            role: launcher_types::web::Role::Admin,
            expires_in: 10,
            name: "zeal".into(),
            version: "1.0.0".into(),
            ui_build: Some("abc".into()),
            default_data_dir: "/var/lib/zeal".into(),
        };
        let renewed = WebSession {
            expires_in: 28_800,
            ..admin.clone()
        };
        assert!(resumes(Some(&admin), &renewed));
        assert!(!resumes(None, &renewed), "no app was mounted");
        let viewer = WebSession {
            role: launcher_types::web::Role::Viewer,
            ..renewed.clone()
        };
        assert!(!resumes(Some(&admin), &viewer));
        let upgraded = WebSession {
            ui_build: Some("def".into()),
            ..renewed
        };
        assert!(!resumes(Some(&admin), &upgraded));
    }

    /// W27 (bug sweep 5): a proxy that stopped waiting (504) for a Start that downloads its
    /// release, or a Stop with a long grace, said Zeal "did not answer the request", while the
    /// command went on and succeeded on the server. It now says the command may still be at
    /// work there.
    #[test]
    fn a_proxy_timeout_says_the_command_may_still_be_at_work() {
        let Outcome::Refused(message) = outcome(504) else {
            panic!("504 is refused with a fixed message");
        };
        assert_ne!(outcome(504), outcome(502));
        assert!(message.contains("may still be"), "{message}");
    }

    /// R36 (review wave): a config over 64 KiB (413), and a request the server refused (400,
    /// 404, 405, 408), said Zeal "did not answer the request", which blames reachability while
    /// every retry fails the same way. "Did not answer" is kept for other statuses.
    #[test]
    fn a_refused_or_too_large_request_says_so() {
        let message = |status| match outcome(status) {
            Outcome::Refused(message) => message,
            other => panic!("{status}: {other:?}"),
        };
        assert!(message(413).contains("64 KiB"), "{}", message(413));
        for status in [400, 404, 405, 408] {
            assert!(
                message(status).contains("refused"),
                "{status}: {}",
                message(status)
            );
        }
        for status in [500, 502] {
            assert!(message(status).contains("did not answer"), "{status}");
        }
    }

    fn parts(parts: &[(&'static str, &str)]) -> Vec<Part> {
        parts
            .iter()
            .map(|(event, json)| (*event, json.to_string()))
            .collect()
    }

    #[test]
    fn a_poll_feeds_what_changed_then_the_tick() {
        let first = parts(&[
            (NODES, "[a,b]"),
            (STATUS, "a1"),
            (STATUS, "b1"),
            (HERD, "main1"),
            (TICK, "t1"),
        ]);
        let all: Vec<usize> = fed(&HashSet::new(), &first).collect();
        assert_eq!(all, [0, 1, 2, 3, 4], "the first answer feeds everything");

        let last = first.into_iter().collect();
        let same = parts(&[
            (NODES, "[a,b]"),
            (STATUS, "a1"),
            (STATUS, "b1"),
            (HERD, "main1"),
            (TICK, "t2"),
        ]);
        assert_eq!(fed(&last, &same).collect::<Vec<_>>(), [4], "only the tick");

        let changed = parts(&[
            (NODES, "[a,b,c]"),
            (STATUS, "a1"),
            (STATUS, "b2"),
            (STATUS, "c1"),
            (HERD, "main1"),
            (HERD, "test1"),
            (TICK, "t1"),
        ]);
        let feeds: Vec<&str> = fed(&last, &changed)
            .map(|index| changed[index].1.as_str())
            .collect();
        assert_eq!(feeds, ["[a,b,c]", "b2", "c1", "test1", "t1"]);
    }

    /// R17: a `list_nodes` answer applied outside the polls (after an add, or a change this
    /// window made) can be older than the last poll's: it brought back a node removed
    /// meanwhile, and every later poll equalled the last, so the ghost stayed. Applying such a
    /// list forgets the last poll's node list, and the next poll feeds its own again.
    #[test]
    fn a_list_from_outside_the_polls_is_corrected_by_the_next_poll() {
        let answer = parts(&[(NODES, "[a]"), (STATUS, "a1"), (TICK, "t1")]);
        let mut last: HashSet<Part> = answer.iter().cloned().collect();
        assert_eq!(
            fed(&last, &answer).collect::<Vec<_>>(),
            [2],
            "only the tick"
        );
        forget_nodes(&mut last);
        assert_eq!(
            fed(&last, &answer).collect::<Vec<_>>(),
            [0, 2],
            "the list again"
        );
    }

    #[test]
    fn an_answer_without_a_key_feeds_nothing_for_it() {
        let answer = HashMap::from([
            ("nodes", vec!["[a,b]"]),
            ("statuses", vec!["a1", "b1"]),
            ("tick", vec!["t1"]),
        ]);
        let values = by_event(|key, _| answer.get(key).cloned().unwrap_or_default());
        let expected = [
            (NODES, "[a,b]"),
            (STATUS, "a1"),
            (STATUS, "b1"),
            (TICK, "t1"),
        ];
        assert_eq!(values, expected, "no herd part, and the tick last");
    }

    #[test]
    fn every_event_is_fed_from_web_poll_or_listed_as_not_fed() {
        let not_fed = [
            events::UPDATE_STATE,
            events::UPDATE_INFO,
            events::UPDATE_HEALTH_FAILED,
            events::WINDOW_SHOWN,
        ];
        let polled: HashSet<&str> = FED.iter().map(|(event, ..)| *event).collect();
        assert_eq!(polled.len(), FED.len(), "each event comes from one key");

        // Every `pub const` of launcher-types' `events` module.
        let source = include_str!("../../crates/launcher-types/src/lib.rs");
        let module = source
            .split("pub mod events {")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("launcher-types has an events module");
        let names: Vec<&str> = module
            .lines()
            .filter_map(|line| line.trim().strip_prefix("pub const "))
            .filter_map(|line| line.split('"').nth(1))
            .collect();
        assert_eq!(names.len(), 8, "{names:?}");
        for name in names {
            assert!(
                polled.contains(name) != not_fed.contains(&name),
                "{name} must be fed from web_poll or listed as not fed, not both"
            );
        }
    }

    #[test]
    fn the_clock_offset_is_the_largest_of_the_last_12_samples() {
        let mut samples = VecDeque::new();
        assert_eq!(offset(&mut samples, -40), -40);
        assert_eq!(offset(&mut samples, 900), 900, "the largest");
        assert_eq!(offset(&mut samples, -10), 900);
        // Ten more keep the 900 among the last 12; the next pushes it out, as when the server's
        // clock stepped back.
        for sample in 0..10 {
            assert_eq!(offset(&mut samples, -100 - sample), 900);
        }
        assert_eq!(offset(&mut samples, -500), -10);
    }
}

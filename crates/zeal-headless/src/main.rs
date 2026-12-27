//! `zeal-headless`: Zeal without a window, for a Linux server under systemd (docs/HEADLESS.md,
//! which lists its exit codes), on the same core as the desktop app.

#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod reconcile;
#[cfg(target_os = "linux")]
mod sd_notify;
#[cfg(target_os = "linux")]
mod top;
#[cfg(target_os = "linux")]
mod web;

use std::process::ExitCode;

/// Zebra and Zakura publish Linux binaries only, and systemd is Linux's.
#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("zeal-headless runs on Linux only");
    ExitCode::from(2)
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (cmd, path) = match args.split_first() {
        Some((first, rest)) if first == "run" => ("run", rest),
        Some((first, rest)) if first == "check" => ("check", rest),
        Some((first, rest)) if first == "notify-test" => ("notify-test", rest),
        Some((first, [])) if first == "--version" => ("--version", &[][..]),
        Some((first, rest)) if first == "top" => return ExitCode::from(top::main(rest)),
        Some((first, [role])) if first == "token" && (role == "admin" || role == "viewer") => {
            return ExitCode::from(headless::token(role == "admin"));
        }
        _ => ("run", &args[..]),
    };
    let path = match path {
        [] => None,
        [flag, path] if flag == "--config" => Some(std::path::PathBuf::from(path)),
        _ => {
            eprintln!(
                "usage: zeal-headless [run] [--config PATH] | check [--config PATH] | \
                 notify-test [--config PATH] | token admin|viewer | {} | --version",
                top::USAGE
            );
            return ExitCode::from(headless::INVALID);
        }
    };
    if cmd == "--version" {
        let ui = web::assets::EMBEDDED.build;
        let ui = ui.map_or("ui: placeholder".into(), |build| format!("ui {build}"));
        println!("zeal-headless {}\n{ui}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let config = match config::load(&headless::config_path(path)) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("zeal-headless: {err}");
            return ExitCode::from(headless::INVALID);
        }
    };
    match cmd {
        "check" => match headless::check(&config) {
            Ok((saved, status_addr, grace)) => {
                for warning in config.warnings(status_addr) {
                    eprintln!("zeal-headless: {warning}");
                }
                println!("{}\n{saved}", config.plan(grace));
                ExitCode::SUCCESS
            }
            Err(code) => ExitCode::from(code),
        },
        "notify-test" => ExitCode::from(headless::notify_test(&config)),
        _ => ExitCode::from(headless::run(config)),
    }
}

#[cfg(target_os = "linux")]
mod headless {
    use std::{
        net::SocketAddr,
        path::{Path, PathBuf},
        sync::Arc,
        time::Duration,
    };

    use launcher_core::{
        alerts::notifier,
        geo,
        instance::{self, ClaimError},
        logging::{NOTE_QUEUE, NoteLayer, RoutedNote, forwarded},
        panics,
        paths::Paths,
        registry,
        settings::{self, SettingsError},
        zeal::{self, StartupError, Zeal, ZealConfig},
    };
    use launcher_types::{DEFAULT_STOP_GRACE_SECS, Settings, alerts::AlertSettings, status::Mode};
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use tokio::{
        signal::unix::{SignalKind, signal},
        sync::{mpsc, watch},
    };
    use tracing_subscriber::{EnvFilter, Layer, filter, fmt, prelude::*};

    use crate::{
        config::Config,
        reconcile,
        sd_notify::notify,
        web::{self, auth},
    };

    pub const FAILED: u8 = 1;
    pub const INVALID: u8 = 2;
    pub const TAKEN: u8 = 3;
    /// How long the stop waits for the webhook's outbox to empty.
    pub(crate) const DRAIN: Duration = Duration::from_secs(10);

    /// `--config`, else `$ZEAL_CONFIG`, else `/etc/zeal/headless.toml` if it exists, else
    /// `~/.config/zeal/headless.toml`.
    pub fn config_path(given: Option<PathBuf>) -> PathBuf {
        let system = PathBuf::from("/etc/zeal/headless.toml");
        let user = || dirs::config_dir().map(|dir| dir.join("zeal").join("headless.toml"));
        given
            .or_else(|| {
                std::env::var_os("ZEAL_CONFIG")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| (!system.exists()).then(user).flatten())
            .unwrap_or(system)
    }

    /// Zeal's directories in the data folder: `launcher.json` and `zeal.lock` go straight in it.
    pub(crate) fn paths(data: &Path) -> Paths {
        Paths::new(data, data, data.join("logs"))
    }

    /// `token admin|viewer`: a new token on stdout, then the line that puts its hash in
    /// `headless.toml`. It reads and writes no file.
    pub fn token(admin: bool) -> u8 {
        let roles = [("zeal_v_", "viewer_token"), ("zeal_a_", "admin_token")];
        let (prefix, key) = roles[usize::from(admin)];
        let Ok(random) = auth::random() else {
            eprintln!("zeal-headless: the system gave no random bytes");
            return FAILED;
        };
        let token = format!("{prefix}{random}");
        eprintln!("Sign in with the first line, and put the second in headless.toml's [web] table");
        println!(
            "{token}\n{key} = \"{}\"",
            auth::TokenHash::of(&token).in_file()
        );
        0
    }

    /// `check`'s test of `launcher.json`: the config applied to it as a start applies it, saving
    /// nothing. The plan's last line and the status address in use, or the exit code once the
    /// mistake is printed. A file this user cannot read is only noted: the service's user may.
    pub fn check(config: &Config) -> Result<(String, Option<SocketAddr>, Duration), u8> {
        let err = match zeal::check_headless(&paths(&config.data_dir), &config.zeal) {
            Ok((settings, nodes)) => {
                let grace = nodes.iter().map(|node| node.stop_grace_secs).max();
                let grace = grace.unwrap_or(DEFAULT_STOP_GRACE_SECS);
                return Ok((
                    "launcher.json takes the config".into(),
                    settings.status_addr,
                    Duration::from_secs(grace),
                ));
            }
            Err(StartupError::Settings(SettingsError::Io(err))) => {
                let line = format!("launcher.json not read ({err}): a start may refuse it");
                return Ok((line, None, Duration::from_secs(DEFAULT_STOP_GRACE_SECS)));
            }
            // The settings' own words, without a start's "could not load the launcher settings".
            Err(StartupError::Settings(err)) => err.to_string(),
            Err(err) => err.to_string(),
        };
        eprintln!("zeal-headless: {err}");
        Err(INVALID)
    }

    /// Logs to stderr, filtered by `$ZEAL_LOG` (`info` by default), and each event about a node
    /// to that node's log too ([`launcher_core::logging`]).
    fn logging() -> mpsc::Receiver<RoutedNote> {
        let level = EnvFilter::try_from_env("ZEAL_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
        let stderr = fmt::layer().with_ansi(false).with_writer(std::io::stderr);
        let (tx, notes) = mpsc::channel(NOTE_QUEUE);
        tracing_subscriber::registry()
            .with(stderr.with_filter(level))
            .with(NoteLayer { tx }.with_filter(filter::filter_fn(forwarded)))
            .init();
        panics::install_hook();
        notes
    }

    /// Runs Zeal until a signal, and returns the exit code.
    pub fn run(config: Config) -> u8 {
        let notes = logging();
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime,
            Err(err) => {
                tracing::error!(%err, "could not start the async runtime");
                return FAILED;
            }
        };
        let code = runtime.block_on(serve(config, notes));
        // The nodes have stopped and the history is on disk: what is left is not waited for.
        runtime.shutdown_timeout(Duration::from_secs(1));
        code
    }

    /// `notify-test`: one TEST alert to the webhook and one GET of the heartbeat URL, with the
    /// alert settings a start would use (`launcher.json`'s, the file's over them, then the
    /// environment's URLs), each answer printed without its URL. 0 when each URL set answered
    /// 2xx, 1 otherwise or with neither set.
    pub fn notify_test(config: &Config) -> u8 {
        let saved = settings::peek(&paths(&config.data_dir), Mode::Headless);
        let (mut settings, mut nodes) = saved.unwrap_or_else(|err| {
            eprintln!("zeal-headless: launcher.json not read ({err}): only the config's URLs");
            let alerts = AlertSettings::for_mode(Mode::Headless);
            (
                Settings {
                    alerts,
                    ..Settings::default()
                },
                Vec::new(),
            )
        });
        if let Err(err) = config.zeal.reconcile(&mut settings, &mut nodes) {
            eprintln!("zeal-headless: {err}");
            return INVALID;
        }
        let Ok(runtime) = tokio::runtime::Runtime::new() else {
            eprintln!("zeal-headless: could not start the async runtime");
            return FAILED;
        };
        let alerts = config.zeal.urls.over(settings.alerts);
        let answers = runtime.block_on(notifier::send_test(&alerts, &config.zeal.name));
        let mut ok = answers.iter().any(Option::is_some);
        for (what, answer) in ["webhook", "heartbeat"].into_iter().zip(answers) {
            let said = match answer {
                None => "not set".into(),
                Some(Ok(status)) => {
                    ok &= (200..300).contains(&status);
                    status.to_string()
                }
                Some(Err(err)) => {
                    ok = false;
                    err
                }
            };
            println!("{what:<9} {said}");
        }
        if ok { 0 } else { FAILED }
    }

    async fn serve(config: Config, notes: mpsc::Receiver<RoutedNote>) -> u8 {
        let (Ok(mut term), Ok(mut int), Ok(hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
            signal(SignalKind::hangup()),
        ) else {
            tracing::error!("could not handle SIGTERM, SIGINT and SIGHUP");
            return FAILED;
        };
        let data = config.data_dir.clone();
        if let Err(err) = std::fs::create_dir_all(&data) {
            tracing::error!(dir = %data.display(), %err, "could not create the data folder");
            return FAILED;
        }
        let paths = paths(&data);
        let _lock = match instance::claim(&paths, Duration::ZERO).await {
            Ok(lock) => lock,
            Err(err @ ClaimError::AlreadyRunning { .. }) => {
                tracing::error!(%err);
                return TAKEN;
            }
            Err(err) => {
                tracing::error!(%err, "could not lock the data folder");
                return FAILED;
            }
        };
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            config = %config.path.display(),
            data_dir = %data.display(),
            "zeal-headless starting"
        );
        let config = Arc::new(config);
        let started = zeal::start(ZealConfig {
            paths: paths.clone(),
            // A bundled program never gets here: `start` refuses it in headless.
            resolver: Arc::new(|spec| registry::resolve_program(spec, |_| PathBuf::new())),
            customize: None,
            zebra_cache_dir: None,
            notes: Some(notes),
            headless: Some(config.zeal.clone()),
        })
        .await;
        let zeal = match started {
            Ok(zeal) => zeal,
            Err(err) => {
                tracing::error!(%err, "Zeal could not start");
                let invalid = matches!(
                    err,
                    StartupError::Config(_)
                        | StartupError::Settings(
                            SettingsError::Nodes(_)
                                | SettingsError::InvalidWebhookUrl
                                | SettingsError::Newer { .. }
                        )
                );
                return if invalid { INVALID } else { FAILED };
            }
        };
        for warning in config.warnings(zeal.settings.current().status_addr) {
            tracing::warn!("{warning}");
        }
        // The newest file loaded, whose tokens the website reads, and the one applied, which owns
        // what it names there: SIGHUP sends each.
        let (loaded, newest) = watch::channel(Arc::clone(&config));
        let (applied, running) = watch::channel(Arc::clone(&config));
        let site = web::spawn(newest, running, zeal.clone(), paths).await;
        // `[map] geoip`: DB-IP's table, fetched when absent and each month.
        if config.geoip {
            geo::keep_current(zeal.geo.clone(), geo::RETRY, std::time::SystemTime::now);
        }
        let (settings, nodes) = (zeal.settings.current(), zeal.registry.nodes());
        for node in nodes.iter().filter(|node| node.spec().autostart) {
            node.clone().start_detached(settings.clone(), false);
        }
        let reloads = tokio::spawn(reconcile::on_sighup(zeal.clone(), hup, loaded, applied));
        tracing::info!(nodes = nodes.len(), "zeal-headless is ready");
        notify("READY=1");
        // The Alerts task publishes the status document at each tick: the watchdog's beat.
        let mut ticks = zeal.status.clone();
        let name = loop {
            tokio::select! {
                Ok(()) = ticks.changed() => notify("WATCHDOG=1"),
                _ = term.recv() => break "SIGTERM",
                _ = int.recv() => break "SIGINT",
            }
        };
        tracing::info!("{name}: stopping the nodes");
        notify("STOPPING=1");
        reloads.abort();
        let (site, writes) = site.unzip();
        if let Some(site) = site {
            site.abort();
        }
        // The website's writes in flight end first: its kept-alive connections outlive it.
        let stopped = async {
            if let Some(writes) = &writes {
                web::drain(writes).await;
            }
            stop(&zeal).await;
        };
        tokio::select! {
            () = stopped => 0,
            _ = term.recv() => kill_nodes(&zeal),
            _ = int.recv() => kill_nodes(&zeal),
        }
    }

    /// Stops every node within its grace, side by side, writes the history, and gives the
    /// webhook's outbox up to [`DRAIN`].
    async fn stop(zeal: &Zeal) {
        zeal.registry.shutdown().await;
        tracing::info!("the nodes have stopped");
        if !zeal.recorder.flush().await {
            tracing::warn!("the history's last rows may not be on disk");
        }
        let mut health = zeal.notifier.clone();
        let empty = health.wait_for(|h| h.webhook.as_ref().is_none_or(|q| q.pending == 0));
        if tokio::time::timeout(DRAIN, empty).await.is_err() {
            tracing::warn!("the webhook's outbox still holds alerts: they go after the next start");
        }
    }

    /// A second signal: kills every node at once, and returns the exit code.
    fn kill_nodes(zeal: &Zeal) -> u8 {
        tracing::warn!("a second signal: killing the nodes");
        for node in zeal.registry.nodes().iter() {
            let pid = node.supervisor.status().pid;
            if let Some(pid) = pid.and_then(|pid| i32::try_from(pid).ok()) {
                let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
            }
        }
        FAILED
    }
}

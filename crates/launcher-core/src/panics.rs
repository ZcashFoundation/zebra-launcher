//! Panics in the launcher log.

/// Routes panics to the log, so a crash leaves a trace for support.
pub fn install_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(%info, "the launcher panicked");
        previous(info);
    }));
}

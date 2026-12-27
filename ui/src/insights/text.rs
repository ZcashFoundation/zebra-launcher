//! The head of the "This run" card, from [`crate::insights`]. Pure Rust, tested natively.

use crate::insights::Run;

/// `zebrad 7.0.0 on Mainnet` with whatever the metadata lines gave.
pub fn run_head(run: &Run) -> String {
    match (&run.version, &run.network) {
        (Some(version), Some(network)) => format!("zebrad {version} on {network}"),
        (Some(version), None) => format!("zebrad {version}"),
        (None, Some(network)) => format!("zebrad on {network}"),
        (None, None) => "zebrad".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[test]
    fn heads() {
        let run = Run {
            started_at: UNIX_EPOCH,
            version: Some("7.0.0".into()),
            network: Some("Mainnet".into()),
            milestones: Vec::new(),
            shutdown_reason: Some("SIGTERM".into()),
            exit: None,
            stopped_at: Some(UNIX_EPOCH + Duration::from_secs(60)),
        };
        assert_eq!(run_head(&run), "zebrad 7.0.0 on Mainnet");
        assert_eq!(
            run_head(&Run {
                version: None,
                ..run.clone()
            }),
            "zebrad on Mainnet"
        );
        assert_eq!(
            run_head(&Run {
                network: None,
                ..run.clone()
            }),
            "zebrad 7.0.0"
        );
        assert_eq!(
            run_head(&Run {
                version: None,
                network: None,
                ..run
            }),
            "zebrad"
        );
    }
}

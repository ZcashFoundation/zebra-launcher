//! What the sidebar and the node header share: the arrow keys of a row of tabs, the tab badges
//! and the network pill.

use launcher_types::Network;
use wasm_bindgen::JsCast;

use crate::app::{Badge, Tab};

/// True on macOS, where the tab shortcuts use the Command key.
pub(crate) fn is_mac() -> bool {
    web_sys::window()
        .and_then(|window| window.navigator().platform().ok())
        .is_some_and(|platform| platform.contains("Mac"))
}

/// The tab a key moves to from `current` among `tabs`, the node header's: the neighbours for the
/// arrow keys (wrapping around), the first and last tab for Home and End; `None` for any other
/// key.
pub(crate) fn tab_for_key_in(tabs: &[Tab], current: Tab, key: &str) -> Option<Tab> {
    let index = tabs.iter().position(|tab| *tab == current)?;
    let next = match key {
        "ArrowRight" => (index + 1) % tabs.len(),
        "ArrowLeft" => (index + tabs.len() - 1) % tabs.len(),
        "Home" => 0,
        "End" => tabs.len() - 1,
        _ => return None,
    };
    tabs.get(next).copied()
}

/// Moves keyboard focus to `tab`'s button.
pub(crate) fn focus_tab(tab: Tab) {
    let button = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id(&tab.button_id()))
        .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok());
    if let Some(button) = button {
        let _ = button.focus();
    }
}

/// The classes of a tab badge: a dot, or a pill with a number.
pub(crate) fn badge_class(badge: Badge) -> &'static str {
    match badge {
        Badge::Dot => "tab-badge tab-badge-dot",
        Badge::Count(_) => "tab-badge tab-badge-count",
    }
}

/// The classes of the network pill: Testnet stands out in the warning tone.
pub(crate) fn network_class(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "network-pill network-mainnet",
        Network::Testnet => "network-pill network-testnet",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrow_keys_step_and_home_end_jump() {
        let tabs = Tab::NODE;
        let key = |current, key| tab_for_key_in(&tabs, current, key);
        assert_eq!(key(Tab::Dashboard, "ArrowRight"), Some(Tab::Peers));
        assert_eq!(key(Tab::Logs, "ArrowLeft"), Some(Tab::Peers));
        // From the ends, the arrows wrap around the row.
        assert_eq!(key(Tab::NodeSettings, "ArrowRight"), Some(Tab::Dashboard));
        assert_eq!(key(Tab::Dashboard, "ArrowLeft"), Some(Tab::NodeSettings));
        assert_eq!(key(Tab::Logs, "Home"), Some(Tab::Dashboard));
        assert_eq!(key(Tab::Logs, "End"), Some(Tab::NodeSettings));
        // Other keys are left to the browser (Enter and Space activate the button).
        assert_eq!(key(Tab::Logs, "ArrowDown"), None);
        assert_eq!(key(Tab::Logs, "Enter"), None);
        assert_eq!(key(Tab::Logs, "Tab"), None);
        // A node without offline docs has no Docs tab, and the arrows step over it.
        let undocumented = [Tab::Logs, Tab::Configure, Tab::NodeSettings];
        assert_eq!(
            tab_for_key_in(&undocumented, Tab::Configure, "ArrowRight"),
            Some(Tab::NodeSettings)
        );
    }

    #[test]
    fn pill_classes() {
        assert_eq!(
            network_class(Network::Testnet),
            "network-pill network-testnet"
        );
        assert_eq!(badge_class(Badge::Dot), "tab-badge tab-badge-dot");
        assert_eq!(badge_class(Badge::Count(2)), "tab-badge tab-badge-count");
    }
}

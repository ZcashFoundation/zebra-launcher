//! Network upgrades: their activation heights and the target block spacing they set, as
//! zebrad 8.0.0 builds them in (zebra-chain/src/parameters/constants.rs): 7.0.0's and NU8's.

use launcher_types::Network;

/// The network upgrades Zeal knows, in activation order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Upgrade {
    Overwinter,
    Sapling,
    Blossom,
    Heartwood,
    Canopy,
    Nu5,
    Nu6,
    Nu6_1,
    Nu6_2,
    /// Ironwood.
    Nu6_3,
    Nu7,
    Nu8,
}

impl Upgrade {
    /// Every upgrade, in activation order.
    pub const ALL: [Upgrade; 12] = [
        Upgrade::Overwinter,
        Upgrade::Sapling,
        Upgrade::Blossom,
        Upgrade::Heartwood,
        Upgrade::Canopy,
        Upgrade::Nu5,
        Upgrade::Nu6,
        Upgrade::Nu6_1,
        Upgrade::Nu6_2,
        Upgrade::Nu6_3,
        Upgrade::Nu7,
        Upgrade::Nu8,
    ];

    /// zebrad's name, as `getblockchaininfo` prints it.
    pub fn name(self) -> &'static str {
        match self {
            Upgrade::Overwinter => "Overwinter",
            Upgrade::Sapling => "Sapling",
            Upgrade::Blossom => "Blossom",
            Upgrade::Heartwood => "Heartwood",
            Upgrade::Canopy => "Canopy",
            Upgrade::Nu5 => "NU5",
            Upgrade::Nu6 => "NU6",
            Upgrade::Nu6_1 => "NU6.1",
            Upgrade::Nu6_2 => "NU6.2",
            Upgrade::Nu6_3 => "NU6.3",
            Upgrade::Nu7 => "NU7",
            Upgrade::Nu8 => "NU8",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Seconds between blocks before Blossom.
pub const PRE_BLOSSOM_SPACING: u32 = 150;
/// Seconds between blocks from Blossom.
pub const POST_BLOSSOM_SPACING: u32 = 75;
/// Seconds between blocks from NU7 (ZIP 218); NU8 keeps it.
pub const POST_NU7_SPACING: u32 = 25;

/// zebrad 8.0.0's Mainnet activation heights, in [`Upgrade::ALL`]'s order.
const MAINNET: [u32; 12] = [
    347_500, 419_200, 653_600, 903_000, 1_046_400, 1_687_104, 2_726_400, 3_146_400, 3_364_600,
    3_428_143, 3_543_405, 3_685_000,
];

/// zebrad 8.0.0's Testnet activation heights, in [`Upgrade::ALL`]'s order.
const TESTNET: [u32; 12] = [
    207_500, 280_000, 584_000, 903_800, 1_028_500, 1_842_420, 2_976_000, 3_536_500, 4_052_000,
    4_134_000, 4_465_026, 4_726_000,
];

/// Where each upgrade activates on one network; `None` for an upgrade without a height there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeHeights {
    heights: [Option<u32>; 12],
}

impl UpgradeHeights {
    /// The heights zebrad 8.0.0 builds in for `network`.
    pub fn defaults(network: Network) -> Self {
        let table = match network {
            Network::Mainnet => MAINNET,
            Network::Testnet => TESTNET,
        };
        Self {
            heights: table.map(Some),
        }
    }

    /// Where `upgrade` activates.
    pub fn height(&self, upgrade: Upgrade) -> Option<u32> {
        self.heights[upgrade.index()]
    }

    /// Whether `upgrade`'s rules apply at `height`.
    pub fn is_active(&self, upgrade: Upgrade, height: u32) -> bool {
        self.height(upgrade).is_some_and(|start| height >= start)
    }

    /// The target seconds between the block at `height` and its parent.
    pub fn target_spacing(&self, height: u32) -> u32 {
        if self.is_active(Upgrade::Nu7, height) {
            POST_NU7_SPACING
        } else if self.is_active(Upgrade::Blossom, height) {
            POST_BLOSSOM_SPACING
        } else {
            PRE_BLOSSOM_SPACING
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_zebrads() {
        assert_eq!(
            Upgrade::ALL.map(Upgrade::name),
            [
                "Overwinter",
                "Sapling",
                "Blossom",
                "Heartwood",
                "Canopy",
                "NU5",
                "NU6",
                "NU6.1",
                "NU6.2",
                "NU6.3",
                "NU7",
                "NU8"
            ]
        );
    }

    #[test]
    fn heights_per_network() {
        let main = UpgradeHeights::defaults(Network::Mainnet);
        assert_eq!(main.height(Upgrade::Blossom), Some(653_600));
        assert_eq!(main.height(Upgrade::Nu7), Some(3_543_405));
        assert!(!main.is_active(Upgrade::Nu7, 3_543_404));
        assert!(main.is_active(Upgrade::Nu7, 3_543_405));
        assert_eq!(main.height(Upgrade::Nu8), Some(3_685_000));
        assert!(!main.is_active(Upgrade::Nu8, 3_684_999));
        assert!(main.is_active(Upgrade::Nu8, 3_685_000));
        let test = UpgradeHeights::defaults(Network::Testnet);
        assert_eq!(test.height(Upgrade::Nu7), Some(4_465_026));
        assert_eq!(test.height(Upgrade::Nu8), Some(4_726_000));
    }

    #[test]
    fn spacing_follows_the_eras() {
        let main = UpgradeHeights::defaults(Network::Mainnet);
        assert_eq!(main.target_spacing(653_599), 150);
        assert_eq!(main.target_spacing(653_600), 75);
        assert_eq!(main.target_spacing(3_543_404), 75);
        assert_eq!(main.target_spacing(3_543_405), 25);
        // NU8 keeps NU7's spacing.
        assert_eq!(main.target_spacing(3_685_000), 25);
        let test = UpgradeHeights::defaults(Network::Testnet);
        assert_eq!(test.target_spacing(3_543_405), 75);
        assert_eq!(test.target_spacing(4_465_026), 25);
        assert_eq!(test.target_spacing(4_726_000), 25);
    }
}

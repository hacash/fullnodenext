use crate::StoragePlan;
use app::config::RuntimeConfig;
use mainnet::{PoolConfig, PoolPolicyConfig};

/// Fullnode configuration independent of CLI, environment and INI files.
pub struct FullnodeSettings {
    pub runtime: RuntimeConfig,
    pub storage: StoragePlan,
    pub chain: ChainSettings,
    pub pool: PoolCapacities,
    pub minimum_fee_purity: u64,
    pub p2p: hacash_net::Config,
    pub mining: MiningConfig,
    pub display: DisplayConfig,
    pub server: crate::ServerConfig,
    /// Literal credential for contract log deletion over the loopback API.
    pub log_delete_auth_hash: Option<String>,
}

#[derive(Default)]
pub struct PoolCapacities {
    /// None selects the usual capacity based on whether block mining is enabled.
    /// Zero means unlimited.
    pub normal: Option<usize>,
    pub diamond: Option<usize>,
}

impl PoolCapacities {
    pub(crate) fn resolve(&self, mining: bool) -> PoolConfig {
        let (normal, diamond) = if mining { (2000, 100) } else { (10, 10) };
        PoolConfig::new(
            self.normal.unwrap_or(normal),
            self.diamond.unwrap_or(diamond),
        )
    }
}

pub struct ChainSettings {
    pub unstable_block: u64,
    pub options: chain::ChainOptions,
}

impl Default for ChainSettings {
    fn default() -> Self {
        Self {
            unstable_block: 4,
            options: Default::default(),
        }
    }
}

#[derive(Default)]
pub struct DisplayConfig {
    /// Enable the block display and host lifecycle status lines.
    pub enable: bool,
    pub show_miner_name: bool,
}

#[derive(Default)]
pub struct MiningConfig {
    pub block: Option<miner::BlockMinerConfig>,
    pub bid: Option<BidSettings>,
}

const MAINNET_BOOT_NODES: [&str; 3] = [
    "182.92.163.225:3337",
    "54.193.49.59:3337",
    "54.219.80.127:3337",
];

impl FullnodeSettings {
    /// Mainnet settings with temporary storage. P2P is enabled with the
    /// mainnet boot peers by default; set p2p.enable to false for offline use.
    pub fn memory() -> Self {
        Self::new(StoragePlan::Memory { receipts: None })
    }

    pub fn new(storage: StoragePlan) -> Self {
        Self {
            runtime: RuntimeConfig::default(),
            storage,
            chain: ChainSettings::default(),
            pool: PoolCapacities::default(),
            minimum_fee_purity: PoolPolicyConfig::default().minimum_fee_purity,
            p2p: hacash_net::Config {
                user_agent: "hacash/0.1",
                boot_nodes: MAINNET_BOOT_NODES
                    .iter()
                    .map(|node| (*node).to_owned())
                    .collect(),
                ..Default::default()
            },
            mining: MiningConfig::default(),
            display: DisplayConfig::default(),
            server: Default::default(),
            log_delete_auth_hash: None,
        }
    }
}

impl Default for FullnodeSettings {
    fn default() -> Self {
        Self::memory()
    }
}

pub struct BidSettings {
    pub config: miner::BidConfig,
    pub account: sys::Account,
    pub diamond: bool,
    pub auto_bid: bool,
}

mod actions;
mod coinbase;
#[cfg(feature = "execute")]
mod config;
pub mod diamond;
#[cfg(feature = "chain")]
mod difficulty;
#[cfg(feature = "chain")]
pub use difficulty::u32_to_hash as difficulty_target;
#[cfg(feature = "execute")]
mod genesis;
#[cfg(feature = "chain")]
mod rules;
#[cfg(feature = "chain")]
pub use rules::MainnetRules;
#[cfg(feature = "chain")]
mod bidding;
#[cfg(feature = "chain")]
mod hooks;
#[cfg(feature = "chain")]
pub use hooks::MainnetHooks;
#[cfg(feature = "execute")]
mod hacd;
#[cfg(feature = "execute")]
mod host;
#[cfg(feature = "node")]
mod node_config;
pub mod params;
pub mod supply;
pub use protocol::mainnet::receipt;
mod pow;
#[cfg(feature = "node")]
pub mod production;
#[cfg(feature = "txpool")]
mod txpool;
#[cfg(feature = "execute")]
mod vm;

#[cfg(feature = "txpool")]
pub use self::txpool::{MainnetTxPool, PoolConfig, HACD_MINT, NORMAL};
pub use actions::{AstIf, AstSelect, MainnetAction};
pub use coinbase::CoinbaseTx;
#[cfg(feature = "node")]
pub use node_config::{
    MainnetNetworkConfig, MainnetNode, MainnetNodeConfig, PoolPolicyConfig,
    DIAMOND_RELAY_SERVICE_BIT,
};
pub use params::{MAX_TX_SIZE, MINIMUM_FEE_PURITY};
pub use pow::{block_hash, block_hash_repeat, X16rs};

pub struct Mainnet;

base::chain_types! {
    config: Mainnet,
    action: MainnetAction,
    prelude: CoinbaseTx,
    engine,
    #[cfg(feature = "chain")]
    chain: MainnetChain,
    node("node"): node_config::MainnetNetworkConfig,
}

#[cfg(feature = "chain")]
pub struct MainnetChain;
pub const STATE_DB_VERSION: u32 = 2;
#[cfg(feature = "chain")]
impl chain::ChainConfig for MainnetChain {
    type Engine = Mainnet;
    type Validator = rules::MainnetRules;
    type Admission = MainnetHooks;
    type Choice = base::consensus::LongestHeightForkChoice;
}

#[cfg(feature = "chain")]
pub fn boot_chain(
    store: &dyn engine::storage::BootStore,
    window: u64,
    stopping: impl Fn() -> bool + Sync,
) -> sys::Ret<Chain> {
    boot_chain_with_options(store, window, stopping, Default::default(), |_| {})
}

#[cfg(feature = "chain")]
pub fn boot_chain_with_options(
    store: &dyn engine::storage::BootStore,
    window: u64,
    stopping: impl Fn() -> bool + Sync,
    options: chain::ChainOptions,
    notify: impl Fn(chain::RecoveryProgress),
) -> sys::Ret<Chain> {
    Chain::boot_with_options(
        store,
        STATE_DB_VERSION,
        || Mainnet,
        MainnetRules::new(),
        MainnetHooks::live(params::mint_params()),
        base::consensus::LongestHeightForkChoice,
        window,
        stopping,
        options,
        notify,
    )
}

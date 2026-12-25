use std::collections::VecDeque;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Arc;

use app::shutdown::{ShutdownHandle, StopReason};
use app::App;
use chain::indexer::{BoxIndexer, IndexService, PreparedIndex};
use mainnet::{MainnetNode, MainnetNodeConfig, MainnetTxPool, PoolPolicyConfig};
use miner::{BlockMiner, DiamondBidder, DiamondMiner};
use sys::Ret;

mod cli;
mod config;
mod display;
mod services;
pub use app::config::RuntimeConfig;
pub use cli::launch;
pub use config::{
    BidSettings, ChainSettings, DisplayConfig, FullnodeSettings, MiningConfig, PoolCapacities,
};
pub use db::{Backend, StoragePlan};
use display::status_line;
pub use server::http::Config as ServerConfig;
pub use services::RunningFullnode;

type IndexFactory = Box<dyn FnOnce() -> Ret<BoxIndexer<mainnet::MainnetChain>>>;

pub use server::http::{Output, Routes};
type ApiExtension = Box<dyn FnOnce(&mut Routes) + Send>;

type Service = Box<
    dyn FnOnce(ShutdownHandle) -> Ret<Pin<Box<dyn Future<Output = sys::Rerr> + Send + 'static>>>
        + Send,
>;

pub struct FullnodeConfig {
    server: ServerConfig,
    log_delete_auth_hash: Option<String>,
    runtime: RuntimeConfig,
    storage: StoragePlan,
    chain: ChainSettings,
    pool_groups: Vec<txpool::GroupConfig>,
    minimum_fee_purity: u64,
    p2p: hacash_net::ValidatedConfig,
    mining: MiningConfig,
    display: DisplayConfig,
    indexer: Option<IndexFactory>,
}

impl FullnodeConfig {
    /// Validate explicit settings before opening any storage or network resources.
    pub fn new(settings: FullnodeSettings) -> Ret<Self> {
        Self::validate(settings, true)
    }

    fn validate(settings: FullnodeSettings, require_path: bool) -> Ret<Self> {
        let FullnodeSettings {
            runtime,
            storage,
            chain,
            pool,
            minimum_fee_purity,
            p2p,
            mining,
            server,
            display,
            log_delete_auth_hash,
        } = settings;
        storage.validate(require_path)?;
        if server.max_size == 0 {
            return Err(sys::errf!("[server].max_size must be positive"));
        }
        if p2p.fast_sync && chain.unstable_block == 0 {
            return Err(sys::errf!("[chain].fast_sync requires unstable_block >= 1"));
        }
        if (p2p.sync_max_bytes as usize) < mainnet::params::MAX_BLOCK_SIZE + 100 {
            return Err(sys::errf!(
                "[p2p].sync_max_bytes must be at least {} for a legal mainnet block",
                mainnet::params::MAX_BLOCK_SIZE + 100
            ));
        }
        let p2p = p2p.validate(storage.data_dir())?;
        if let Some(bid) = &mining.bid {
            if !bid.diamond && !bid.auto_bid {
                return Err(sys::errf!(
                    "diamond bid configuration requires mining or auto bidding"
                ));
            }
        }
        let pool_groups = pool.resolve(mining.block.is_some()).groups()?;
        let log_delete_auth_hash = log_delete_auth_hash.filter(|auth| {
            if !server.listen_ip.is_loopback() {
                sys::notice!("warning: [vm].log_delete_auth_hash is ignored because [server].listen_ip is not a loopback address");
                return false;
            }
            !auth.is_empty()
        });
        Ok(Self {
            runtime,
            storage,
            chain,
            pool_groups,
            minimum_fee_purity,
            p2p,
            mining,
            server,
            log_delete_auth_hash,
            display,
            indexer: None,
        })
    }

    pub fn with_indexer<I: chain::Indexer<mainnet::MainnetChain> + Send + 'static>(
        mut self,
        factory: impl FnOnce() -> Ret<I> + 'static,
    ) -> Self {
        self.indexer = Some(Box::new(move || Ok(Box::new(factory()?))));
        self
    }

    /// Rebuild stable receipts offline from the canonical block archive.
    pub fn rebuild_receipts(&self, stopping: impl Fn() -> bool + Sync) -> sys::Rerr {
        let store = self.storage.open()?;
        mainnet::Chain::rebuild_receipts(
            store.as_ref(),
            mainnet::STATE_DB_VERSION,
            || mainnet::Mainnet,
            stopping,
            display::recovery(self.display.enable),
        )
    }

    pub fn open(self) -> Ret<Fullnode> {
        let app = App::new(&self.runtime)?;
        self.open_with_app(app)
    }

    /// Transfer ownership of the application and its runtime to the host.
    /// The caller may obtain the shutdown handle before opening. Drive this
    /// synchronous entry point and Fullnode::run outside async runtime tasks.
    pub fn open_with_app(self, app: App) -> Ret<Fullnode> {
        let handle = app.handle();
        let display_enabled = self.display.enable;
        let result = catch_unwind(AssertUnwindSafe(|| self.prepare(app, &handle)));
        match report_start(result, &handle) {
            Some(host) => Ok(host),
            None => {
                if display_enabled {
                    status_line("ready=false phase=stopped");
                }
                if let Some(reason) = handle.reason() {
                    reason.result()?;
                }
                Err(sys::errc("host_start_cancelled", "startup cancelled"))
            }
        }
    }
}

type PreparedNetwork = hacash_net::Prepared<mainnet::MainnetChain, mainnet::MainnetNetworkConfig>;

/// The opened node and its components. Background services are started by start or run.
pub struct Fullnode {
    server: ServerConfig,
    log_delete_auth_hash: Option<String>,
    storage: &'static str,
    #[cfg(all(unix, any(feature = "leveldb", feature = "redb")))]
    snapshot_dir: Option<std::path::PathBuf>,
    node: Arc<MainnetNode>,
    index: Option<PreparedIndex<mainnet::MainnetChain>>,
    network: Option<PreparedNetwork>,
    block_miner: Option<Arc<BlockMiner>>,
    diamond_miner: Option<Arc<DiamondMiner>>,
    auto_bidder: Option<Arc<DiamondBidder>>,
    services: VecDeque<Service>,
    api_extensions: Vec<ApiExtension>,
    submit_gates: Vec<fullnode_api::SubmitGate>,
    display: config::DisplayConfig,
    app: App,
}

impl Fullnode {
    /// Share the opened node and extend the lifetime of its database.
    /// Stop external writes and release the handle before host shutdown.
    pub fn node(&self) -> Arc<MainnetNode> {
        Arc::clone(&self.node)
    }

    /// Obtain the configured block miner, if enabled.
    pub fn block_miner(&self) -> Option<Arc<BlockMiner>> {
        self.block_miner.clone()
    }

    /// Obtain the configured diamond miner, if enabled.
    pub fn diamond_miner(&self) -> Option<Arc<DiamondMiner>> {
        self.diamond_miner.clone()
    }

    /// Obtain a handle for cooperative shutdown.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.app.handle()
    }

    /// Register an external service to be prepared synchronously, in registration order.
    pub fn with_service<F>(
        mut self,
        service: impl FnOnce(ShutdownHandle) -> Ret<F> + Send + 'static,
    ) -> Self
    where
        F: Future<Output = sys::Rerr> + Send + 'static,
    {
        self.services
            .push_back(Box::new(move |shutdown| Ok(Box::pin(service(shutdown)?))));
        self
    }

    pub fn with_routes(mut self, extend: impl FnOnce(&mut Routes) + Send + 'static) -> Self {
        self.api_extensions.push(Box::new(extend));
        self
    }

    /// Add a host policy for HTTP block and miner submissions, checked in registration order.
    pub fn with_block_submit_gate(
        mut self,
        gate: impl Fn() -> sys::Rerr + Send + Sync + 'static,
    ) -> Self {
        self.submit_gates.push(Arc::new(gate));
        self
    }

    fn stop_miners(&mut self) {
        if let Some(miner) = self.block_miner.take() {
            miner.stop();
        }
        if let Some(miner) = self.diamond_miner.take() {
            miner.stop();
        }
    }
}

impl Drop for Fullnode {
    fn drop(&mut self) {
        self.app.handle().request_stop();
        self.stop_miners();
    }
}

impl FullnodeConfig {
    fn prepare(self, app: App, handle: &ShutdownHandle) -> Ret<Fullnode> {
        let Self {
            storage,
            chain,
            pool_groups,
            minimum_fee_purity,
            p2p,
            mining,
            server,
            log_delete_auth_hash,
            display,
            indexer,
            ..
        } = self;
        check_running(handle)?;
        let pool_policy = PoolPolicyConfig {
            minimum_fee_purity,
            miner_reward: mining.block.as_ref().map(|block| block.reward()),
        };
        let network_plan = p2p.resolve()?;
        check_running(handle)?;
        let store = storage.open()?;
        check_running(handle)?;
        let chain = mainnet::boot_chain_with_options(
            store.as_ref(),
            chain.unstable_block,
            || handle.is_stopping(),
            chain.options,
            display::recovery(display.enable),
        )?;
        check_running(handle)?;
        let index = if let Some(factory) = indexer {
            let indexer = factory()?;
            Some(
                IndexService::prepare(chain.reader(), indexer, &|| handle.is_stopping())?
                    .ok_or_else(|| sys::errc("host_start_cancelled", "startup cancelled"))?,
            )
        } else {
            None
        };
        check_running(handle)?;
        let pool = Arc::new(MainnetTxPool::new(pool_groups)?);
        check_running(handle)?;
        let admission = handle.clone();
        let failure = handle.clone();
        let node = Arc::new(MainnetNode::open(
            chain,
            pool,
            MainnetNodeConfig {
                pool: pool_policy,
                requires_network_for_production: network_plan.is_some(),
                try_hold: Some(Box::new(move || admission.try_hold())),
                on_failure: Some(Box::new(move |error| failure.report_failure("node", error))),
            },
        )?);
        check_running(handle)?;
        let failure = handle.clone();
        let network = network_plan
            .map(|plan| {
                plan.prepare(
                    Arc::clone(&node.node),
                    node.transactions.clone(),
                    mainnet::DIAMOND_RELAY_SERVICE_BIT,
                    move |error| failure.report_failure("p2p", error),
                )
            })
            .transpose()?;
        check_running(handle)?;
        let block_miner = mining
            .block
            .map(|config| {
                BlockMiner::new(
                    Arc::clone(&node),
                    config,
                    network
                        .as_ref()
                        .map(|network| network.block_announcements()),
                )
            })
            .transpose()?
            .map(Arc::new);
        let (auto_bidder, diamond_miner) = if let Some(bid) = mining.bid {
            let bidder = Arc::new(DiamondBidder::new(
                Arc::clone(&node),
                bid.account,
                bid.config,
                network.as_ref().map(|network| network.tx_relay()),
            )?);
            let diamond = bid
                .diamond
                .then(|| DiamondMiner::new(Arc::clone(&bidder)))
                .transpose()?
                .map(Arc::new);
            (bid.auto_bid.then_some(bidder), diamond)
        } else {
            (None, None)
        };
        check_running(handle)?;
        Ok(Fullnode {
            server,
            log_delete_auth_hash,
            storage: storage.name(),
            #[cfg(all(unix, any(feature = "leveldb", feature = "redb")))]
            snapshot_dir: storage
                .data_dir()
                .map(|root| db::state_dir(root, mainnet::STATE_DB_VERSION)),
            node,
            index,
            network,
            block_miner,
            diamond_miner,
            auto_bidder,
            services: VecDeque::new(),
            api_extensions: Vec::new(),
            submit_gates: Vec::new(),
            display,
            app,
        })
    }
}

fn check_running(handle: &ShutdownHandle) -> sys::Rerr {
    if handle.is_stopping() {
        return Err(sys::errc("host_start_cancelled", "startup cancelled"));
    }
    Ok(())
}

fn report_start<T>(result: std::thread::Result<Ret<T>>, handle: &ShutdownHandle) -> Option<T> {
    match result {
        Ok(Ok(value)) => return Some(value),
        Ok(Err(error))
            if handle.is_stopping()
                && (error.is("host_start_cancelled") || error.is("chain_boot_cancelled")) => {}
        Ok(Err(_)) if matches!(handle.reason(), Some(StopReason::BackgroundFailure { .. })) => {}
        Ok(Err(error)) => handle.report_failure("startup", error),
        Err(_) => handle.report_failure("startup", sys::errf!("startup panicked")),
    }
    None
}

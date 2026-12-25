use std::sync::Arc;

use base::corestate::CoreStateRead;
use base::types::TxProtocol;
use chain::{ChainReader, HeadPosition, ParentBind};
use field::{Address, Hash};
use node::transactions::{NodeTransactions, PoolPolicy};
use node::{LocalChain, NodeConfig};
use sys::shutdown::HoldGuard;
use sys::{codes, errc, Rerr, Ret};
use txpool::{TxGroupId, TxPool};

use crate::bidding::{diamond_number, DiamondBidding};
use crate::{
    Chain, Mainnet, MainnetChain, Node, TxRef, HACD_MINT, MAX_TX_SIZE, MINIMUM_FEE_PURITY, NORMAL,
};

#[derive(Clone, Copy, Debug)]
pub struct PoolPolicyConfig {
    pub minimum_fee_purity: u64,
    pub miner_reward: Option<Address>,
}

impl Default for PoolPolicyConfig {
    fn default() -> Self {
        Self {
            minimum_fee_purity: MINIMUM_FEE_PURITY,
            miner_reward: None,
        }
    }
}

#[derive(Default)]
pub struct MainnetNodeConfig {
    pub pool: PoolPolicyConfig,
    pub requires_network_for_production: bool,
    pub try_hold: Option<Box<dyn Fn() -> Option<HoldGuard> + Send + Sync>>,
    pub on_failure: Option<Box<dyn Fn(sys::Error) + Send + Sync>>,
}

pub const DIAMOND_RELAY_SERVICE_BIT: u64 = 1 << 3;

pub struct MainnetNetworkConfig {
    requires_network_for_production: bool,
}

impl NodeConfig for MainnetNetworkConfig {
    type Chain = LocalChain<MainnetChain>;

    fn identity(&self) -> (u32, Hash) {
        (
            crate::params::MAINNET_CHAIN_ID,
            Hash::from(crate::genesis::GENESIS_HASH),
        )
    }

    fn requires_network_for_production(&self) -> bool {
        self.requires_network_for_production
    }

    fn max_tx_bytes(&self) -> usize {
        MAX_TX_SIZE
    }
}

pub struct MainnetNode {
    bidding: Arc<DiamondBidding>,
    pub node: Arc<Node>,
    pub transactions: Arc<NodeTransactions<MainnetChain>>,
}

impl MainnetNode {
    pub fn open(
        chain: Chain,
        pool: Arc<dyn TxPool<Mainnet>>,
        config: MainnetNodeConfig,
    ) -> Ret<Self> {
        let network = MainnetNetworkConfig {
            requires_network_for_production: config.requires_network_for_production,
        };
        let reader = chain.reader();
        let bidding = Arc::clone(chain.admission().bidding());
        let policy = Arc::new(MainnetPoolPolicy {
            reader,
            bidding: Arc::clone(&bidding),
            config: config.pool,
        });
        let mut local = LocalChain::new(chain)?;
        if let Some(try_hold) = config.try_hold {
            local = local.with_admission(try_hold);
        }
        let (mut node, transactions) =
            Node::open_with_pool(network, Arc::new(local), pool, policy)?;
        if let Some(on_failure) = config.on_failure {
            node.set_failure_handler(on_failure);
        }
        Ok(Self {
            bidding,
            node: Arc::new(node),
            transactions,
        })
    }

    pub fn pending_replay_count(&self) -> usize {
        self.bidding.pending_count()
    }

    pub fn average_fee_purity(&self) -> Ret<u64> {
        let minimum = self.transactions.minimum_fee_purity();
        let samples = self.node.reader().fee_samples()?;
        if samples.is_empty() {
            return Ok(minimum);
        }
        let total: u128 = samples
            .iter()
            .map(|sample| {
                if sample.tx_count >= 30 {
                    sample.middle_third_fee_purity.unwrap_or(minimum) as u128
                } else {
                    minimum as u128
                }
            })
            .sum();
        Ok((total / samples.len() as u128) as u64)
    }
}

struct MainnetPoolPolicy {
    reader: ChainReader<MainnetChain>,
    bidding: Arc<DiamondBidding>,
    config: PoolPolicyConfig,
}

fn pending_height(parent: ParentBind) -> Ret<u64> {
    parent.height.checked_add(1).ok_or_else(|| {
        errc(
            "chain_height_overflow",
            "selected head has no next block height",
        )
    })
}

fn eligible_bid(tx: &TxRef, height: u64) -> Ret<bool> {
    let Some(number) = diamond_number(tx) else {
        return Ok(false);
    };
    match crate::bidding::check_minimum_bid(height, tx.tx().fee(), number) {
        Ok(()) => Ok(true),
        Err(error) if error.is(codes::LEDGER_RULE) => Ok(false),
        Err(error) => Err(error),
    }
}

impl PoolPolicy<MainnetChain> for MainnetPoolPolicy {
    fn group(&self, tx: &TxRef) -> Ret<TxGroupId> {
        Ok(if diamond_number(tx).is_some() {
            HACD_MINT
        } else {
            NORMAL
        })
    }

    fn minimum_fee_purity(&self) -> u64 {
        self.config.minimum_fee_purity
    }

    fn trial_author(&self) -> Option<Address> {
        Some(self.config.miner_reward.unwrap_or_default())
    }

    fn checked(&self, tx: &TxRef, head: HeadPosition, now: u64) -> Rerr {
        let Some(number) = diamond_number(tx) else {
            return Ok(());
        };
        let height = pending_height(head.parent)?;
        if height.is_multiple_of(5) {
            return Err(errc(
                codes::LEDGER_RULE,
                "diamond bidding closes before heights divisible by five",
            ));
        }
        crate::bidding::check_minimum_bid(height, tx.tx().fee(), number)?;
        self.bidding.record(
            head.parent.height,
            tx.hash(),
            tx.tx().main(),
            tx.tx().fee().clone(),
            number,
            now,
        );
        Ok(())
    }

    fn recheck_interval(&self, group: TxGroupId) -> Option<u64> {
        (group == NORMAL).then_some(11)
    }

    fn can_remove_after_recheck(&self, tx: &TxRef) -> bool {
        tx.tx().ty() < 3
    }

    fn filter_candidates(&self, group: TxGroupId, parent: ParentBind, tx: &TxRef) -> Ret<bool> {
        if group != HACD_MINT {
            return Ok(true);
        }
        let height = pending_height(parent)?;
        if !height.is_multiple_of(5) {
            return Ok(false);
        }
        eligible_bid(tx, height)
    }

    fn ready_group(&self) -> Option<TxGroupId> {
        Some(HACD_MINT)
    }

    fn filter_peer_ready(&self, group: TxGroupId, parent: ParentBind, tx: &TxRef) -> Ret<bool> {
        if group != HACD_MINT {
            return Ok(false);
        }
        eligible_bid(tx, pending_height(parent)?)
    }

    fn should_prune(
        &self,
        group: TxGroupId,
        previous: Option<HeadPosition>,
        current: HeadPosition,
    ) -> bool {
        let height = current.parent.height;
        group == HACD_MINT
            && (height.is_multiple_of(5)
                || previous.is_some_and(|before| before.parent.height / 5 != height / 5))
    }

    fn prune(
        &self,
        group: TxGroupId,
        current: HeadPosition,
        txs: &[TxRef],
    ) -> Ret<Vec<(Hash, Hash)>> {
        if group != HACD_MINT {
            return Ok(Vec::new());
        }
        let round = self.reader.with_head_state(|_, state| {
            let latest = CoreStateRead::wrap(state).latest_diamond()?;
            Ok(latest.unwrap_or_default().number.uint() + 1)
        })?;
        if round.position() != current {
            return Err(errc(
                chain::codes::READ_HEAD_CHANGED,
                "head changed during diamond pool cleanup",
            ));
        }
        Ok(txs
            .iter()
            .filter(|tx| diamond_number(tx) != Some(round.result))
            .map(|tx| (tx.hash(), tx.hash_with_fee()))
            .collect())
    }
}

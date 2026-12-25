use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base::types::{
    calculate_mrkl_prelude_modify, calculate_mrkl_prelude_update, BlockHeader, TxSign,
};
use chain::{ChainCodec, HeadPosition, NetworkBlock};
use field::{Address, Encode, Fixed16, Hash};
use mainnet::{production, CoinbaseTx, MainnetChain, MainnetNode, Transaction, TxRef};
use node::transactions::PackOptions;
use sys::{errc, Ret};

mod bidder;
mod block;
mod diamond;

pub use bidder::{BidConfig, BidReceipt, DiamondAutoBidder, DiamondBidder};
pub use block::{BlockMiner, BlockMinerConfig, BlockSolution, BlockWork};
pub use diamond::{DiamondMiner, DiamondWork};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkChange {
    Changed,
    Timeout,
    Stopped,
}

fn unix_now() -> Ret<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|error| errc("miner_clock", error.to_string()))
}

pub struct BlockTemplate {
    parent: HeadPosition,
    header: BlockHeader,
    target: Hash,
    coinbase: CoinbaseTx,
    transactions: Arc<[TxRef]>,
    merkle_branch: Arc<[Hash]>,
    codec: ChainCodec<MainnetChain>,
}

impl BlockTemplate {
    /// Returns no template while the writer is busy or applying a P2P batch,
    /// the production limit has been reached, or the canonical head changes during preparation.
    pub fn build(
        node: &MainnetNode,
        reward: Address,
        message: Fixed16,
        now: u64,
    ) -> Ret<Option<Self>> {
        match Self::try_build(node, reward, message, now) {
            Err(error) if chain::codes::is_read_race(&error) => Ok(None),
            result => result,
        }
    }

    fn try_build(
        node: &MainnetNode,
        reward: Address,
        message: Fixed16,
        now: u64,
    ) -> Ret<Option<Self>> {
        let Some(expected) = node.node.production_parent()? else {
            return Ok(None);
        };
        if node.transactions.maintained_heads().latest() != Some(expected) {
            return Ok(None);
        }
        let height = expected.parent.height.checked_add(1).ok_or_else(|| {
            errc(
                "chain_height_overflow",
                "selected head has no next block height",
            )
        })?;
        let mint = mainnet::params::mint_params();
        let coinbase = production::coinbase(height, reward, message)?;
        let options = PackOptions {
            groups: production::packing_groups(height),
            max_transactions: mint.max_block_txs,
            max_bytes: mint.max_block_size,
            reserved_transactions: 1,
            reserved_bytes: coinbase.size(),
            author: Some(reward),
            now,
        };
        let ((mut header, target), packed) =
            node.transactions
                .pack_with(options, |head, previous, history| {
                    if head != expected {
                        return Err(errc(
                            chain::codes::READ_HEAD_CHANGED,
                            "canonical head changed before packing",
                        ));
                    }
                    production::next_header(head.parent, previous, history, now)
                })?;
        let mut leaves = Vec::with_capacity(packed.transactions.len() + 1);
        leaves.push(coinbase.hash_with_fee());
        leaves.extend(packed.transactions.iter().map(TxRef::hash_with_fee));
        let merkle_branch = calculate_mrkl_prelude_modify(&leaves).into();
        header.tx_count = u32::try_from(leaves.len())
            .map_err(|_| errc("miner_block_size", "block transaction count overflow"))?;
        let template = Self {
            parent: packed.head,
            header,
            target,
            coinbase,
            transactions: packed.transactions.into(),
            merkle_branch,
            codec: node.node.codec(),
        };
        if node.node.production_parent()? != Some(expected) {
            return Ok(None);
        }
        Ok(Some(template))
    }

    pub fn parent(&self) -> HeadPosition {
        self.parent
    }

    pub fn target(&self) -> Hash {
        self.target
    }

    pub fn transactions(&self) -> &[TxRef] {
        &self.transactions
    }

    pub fn merkle_branch(&self) -> &[Hash] {
        &self.merkle_branch
    }

    pub fn candidate(&self, coinbase_nonce: Hash, block_nonce: u32) -> (BlockHeader, CoinbaseTx) {
        let (mut header, coinbase) = self.with_nonces(coinbase_nonce, block_nonce);
        header.mrkl_root =
            calculate_mrkl_prelude_update(coinbase.hash_with_fee(), &self.merkle_branch);
        (header, coinbase)
    }

    /// Seal the candidate with the originating codec. Submit it through
    /// Node::submit_produced_block for strict validation.
    pub fn seal(&self, coinbase_nonce: Hash, block_nonce: u32) -> Ret<NetworkBlock<MainnetChain>> {
        let (header, coinbase) = self.with_nonces(coinbase_nonce, block_nonce);
        let mut txs = Vec::with_capacity(self.transactions.len() + 1);
        txs.push(TxRef::from_transaction(Transaction::Prelude(coinbase)));
        txs.extend(self.transactions.iter().cloned());
        self.codec.seal_block(mainnet::Block { header, txs })
    }

    fn with_nonces(&self, coinbase_nonce: Hash, block_nonce: u32) -> (BlockHeader, CoinbaseTx) {
        let mut header = self.header;
        header.nonce = block_nonce;
        let mut coinbase = self.coinbase.clone();
        coinbase.miner_nonce = coinbase_nonce;
        (header, coinbase)
    }
}

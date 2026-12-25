use sys::{codes, errc, Rerr};

use base::consensus::{BlockHistory, MintParams};
use base::state::StateRead;
use base::types::{BlockPkgView, TxProtocol as _};
use chain::BlockValidator;
use field::Hash;

use crate::coinbase;
use crate::difficulty::{claimed_target, hash_bigger_than, DifficultyGnr};
use crate::params;
use crate::{Action, BlockRef, Prelude, Transaction};

/// The deterministic mainnet rules.
#[derive(Clone, Debug)]
pub struct MainnetRules {
    difficulty: DifficultyGnr,
}

impl MainnetRules {
    /// Rules over the mainnet mint parameters.
    pub fn new() -> Self {
        Self::from_mint_params(&params::mint_params())
    }

    pub(crate) fn from_mint_params(mint: &MintParams) -> Self {
        Self {
            difficulty: DifficultyGnr::from_mint_params(mint),
        }
    }
}

impl Default for MainnetRules {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockValidator<Action, Prelude> for MainnetRules {
    /// Check the PoW bound against the header’s claimed difficulty.
    fn validate_stateless(&self, block: &BlockRef, _mint: &MintParams) -> Rerr {
        let header = &block.block().header;
        let pow = block.hash();
        let target = claimed_target(header.height, header.difficulty);
        if hash_bigger_than(pow.as_ref(), &target) {
            return Err(errc(
                codes::LEDGER_RULE,
                format!(
                    "block data PoW check failed at height {}: hash exceeds claimed difficulty target",
                    header.height
                ),
            ));
        }
        Ok(())
    }

    fn validate_block_time(
        &self,
        header: &base::types::BlockHeader,
        parent: &base::types::BlockHeader,
        validation_time: u64,
    ) -> Rerr {
        if header.timestamp.value() > validation_time {
            return Err(sys::errf!(
                "block timestamp {} is in the future (now {})",
                header.timestamp.value(),
                validation_time
            ));
        }
        if header.timestamp.value() <= parent.timestamp.value() {
            return Err(sys::errf!(
                "block timestamp {} must be later than parent timestamp {}",
                header.timestamp.value(),
                parent.timestamp.value()
            ));
        }
        Ok(())
    }

    /// Old `check_block_before_execute` (coinbase
    /// reward, PRIVAKEY author, ASERT target + PoW bound).
    fn validate_against_parent(
        &self,
        block: &BlockRef,
        parent: &dyn BlockPkgView,
        history: &dyn BlockHistory,
        _validation_time: u64,
        _flags: base::upgrade::UpgradeFlags,
    ) -> Rerr {
        let gnr = &self.difficulty;
        let header = &block.block().header;
        let curhei = header.height;

        let Some(first) = block.block().txs.first() else {
            return Err(errc(
                codes::LEDGER_RULE,
                "block has no transactions; a prelude transaction is required",
            ));
        };
        let Transaction::Prelude(ptx) = first.tx() else {
            return Err(errc(
                codes::LEDGER_RULE,
                "mainnet prelude tx must be coinbase",
            ));
        };

        // Old `verify_coinbase`: reward == scheduled reward at `curhei`.
        coinbase::verify_coinbase(curhei, &ptx.reward)?;

        // Old pre-ASERT branch: the PRIVAKEY author check only applies from
        // `adjust_blocks * 200` on; below that the whole difficulty domain
        // is unchecked on mainnet.
        let author = ptx.author();
        if gnr.is_pre_asert_mainnet(curhei) {
            if curhei >= gnr.adjust_blocks().saturating_mul(200) {
                coinbase::verify_coinbase_privakey(author)?;
            }
            return Ok(());
        }

        // ASERT heights: PRIVAKEY author always, then the ASERT target and
        // the PoW bound (old `difficulty.target` dispatches to
        // `target_asert` here).
        coinbase::verify_coinbase_privakey(author)?;
        let target = gnr.target(
            parent.header().difficulty,
            parent.header().timestamp.value(),
            curhei,
            header.timestamp.value(),
            history,
        )?;
        if target.num != header.difficulty {
            return Err(errc(
                codes::LEDGER_RULE,
                format!(
                    "height {} PoW difficulty check failed: expected {} but got {}",
                    curhei, target.num, header.difficulty
                ),
            ));
        }
        let pow: Hash = block.hash();
        if hash_bigger_than(pow.as_ref(), &target.hash) {
            return Err(errc(
                codes::LEDGER_RULE,
                format!(
                    "height {} PoW hashrates check failed: must not exceed {:?} but got {:?}",
                    curhei, target.hash, pow
                ),
            ));
        }
        Ok(())
    }

    /// Bidding-book checks are handled by the chain admission hooks.
    fn verify_after_state(
        &self,
        _block: &BlockRef,
        _new_state: &dyn StateRead,
        _parent_state: &dyn StateRead,
    ) -> Rerr {
        Ok(())
    }
}

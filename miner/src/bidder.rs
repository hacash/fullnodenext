use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base::types::{TxBuilder, TxProtocol, TX_TYPE_2};
use chain::HeadPosition;
use field::{Address, Amount, AmtCpr};
use mainnet::production::{self, DiamondRound, HacdMint};
use mainnet::{CoinbaseTx, MainnetAction, MainnetChain, MainnetNode, TxRef, HACD_MINT};
use node::network::{RelayOutcome, TxRelay};
use node::transactions::{SubmissionMode, TxSubmission};
use node::{HeadSubscription, HeadWait, LocalChain};
use sys::{errc, Account, Rerr, Ret};
use txpool::StoreOutcome;

use crate::unix_now;

const BID_INTERVAL: Duration = Duration::from_millis(77);
const BID_WARMUP: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct BidConfig {
    reward: Address,
    minimum: Amount,
    maximum: Amount,
    step: Amount,
}

impl BidConfig {
    pub fn new(
        reward: Address,
        minimum: Option<Amount>,
        maximum: Option<Amount>,
        step: Option<Amount>,
    ) -> Ret<Self> {
        production::verify_diamond_reward(reward)?;
        let minimum = minimum.unwrap_or_else(|| Amount::mei(1));
        let maximum = maximum.unwrap_or_else(|| Amount::mei(31));
        let step = step.unwrap_or_else(|| Amount::coin(5, 247));
        if !minimum.is_positive() || !step.is_positive() || maximum < minimum {
            return Err(errc(
                "miner_bid_config",
                "invalid diamond bid fee limits or step",
            ));
        }
        let minimum = minimum.compress(2, AmtCpr::Grow)?;
        let maximum = maximum.compress(2, AmtCpr::Discard)?;
        let step = step.compress(2, AmtCpr::Grow)?;
        if maximum < minimum {
            return Err(errc(
                "miner_bid_config",
                "no compact diamond bid fee fits the configured limits",
            ));
        }
        Ok(Self {
            reward,
            minimum,
            maximum,
            step,
        })
    }

    pub fn reward(&self) -> Address {
        self.reward
    }

    pub fn minimum(&self) -> &Amount {
        &self.minimum
    }

    pub fn maximum(&self) -> &Amount {
        &self.maximum
    }

    pub fn step(&self) -> &Amount {
        &self.step
    }
}

pub struct BidReceipt {
    pub tx: TxRef,
    pub submission: TxSubmission,
    pub relay: Option<RelayOutcome>,
}

pub struct DiamondBidder {
    node: Arc<MainnetNode>,
    account: Account,
    address: Address,
    config: BidConfig,
    relay: Option<TxRelay<LocalChain<MainnetChain>>>,
    serial: Mutex<()>,
    auto_running: AtomicBool,
}

impl DiamondBidder {
    pub fn new(
        node: Arc<MainnetNode>,
        account: Account,
        config: BidConfig,
        relay: Option<TxRelay<LocalChain<MainnetChain>>>,
    ) -> Ret<Self> {
        if relay
            .as_ref()
            .is_some_and(|relay| !relay.belongs_to(&node.node))
        {
            return Err(errc(
                "miner_bid_relay",
                "transaction relay belongs to another Node",
            ));
        }
        let address = Address::from(*account.address());
        Ok(Self {
            node,
            account,
            address,
            config,
            relay,
            serial: Mutex::new(()),
            auto_running: AtomicBool::new(false),
        })
    }

    pub(crate) fn address(&self) -> Address {
        self.address
    }

    pub(crate) fn node(&self) -> &MainnetNode {
        &self.node
    }

    pub fn reward(&self) -> Address {
        self.config.reward
    }

    pub(crate) fn current_round(&self) -> Ret<Option<(HeadPosition, DiamondRound)>> {
        let round = (|| {
            let Some(expected) = self.node.node.production_parent()? else {
                return Ok(None);
            };
            let read = self
                .node
                .node
                .reader()
                .with_head_state(|_, state| production::diamond_round(state))?;
            if read.position() != expected || self.node.node.production_parent()? != Some(expected)
            {
                return Ok(None);
            }
            Ok(Some((expected, read.result)))
        })();
        match round {
            Err(error) if chain::codes::is_read_race(&error) => Ok(None),
            result => result,
        }
    }

    pub(crate) fn place(&self, round: DiamondRound, mint: HacdMint) -> Ret<BidReceipt> {
        let _guard = self.serial.lock().map_err(|_| lock_error())?;
        let (head, current) = self
            .current_round()?
            .ok_or_else(|| errc("miner_bid_busy", "diamond round is temporarily unavailable"))?;
        if current != round
            || mint.d.number != round.number
            || mint.d.prev_hash != round.prev_hash
            || mint.d.address != self.config.reward
        {
            return Err(errc(
                "miner_bid_stale",
                "diamond proof does not match the current round and reward",
            ));
        }
        if self.node.transactions.maintained_heads().latest() != Some(head) {
            return Err(errc(
                "miner_bid_busy",
                "diamond bid pool maintenance is pending",
            ));
        }
        let height = pending_height(head)?;
        if height.is_multiple_of(5) {
            return Err(errc(
                "miner_bid_window",
                "diamond bidding is closed for the next block",
            ));
        }

        let candidates = self.round_candidates(round)?;
        if let Some(tx) = candidates
            .iter()
            .find(|tx| tx.tx().main() == self.address && mint_action(tx) == Some(&mint))
        {
            if self.node.node.production_parent()? != Some(head) {
                return Err(errc(
                    chain::codes::READ_HEAD_CHANGED,
                    "head changed during diamond bid lookup",
                ));
            }
            return Ok(BidReceipt {
                tx: tx.clone(),
                submission: TxSubmission {
                    stored: StoreOutcome::Duplicate,
                    relay: false,
                },
                relay: None,
            });
        }

        let mut fee = self.minimum(height, round)?;
        if fee > self.config.maximum {
            return Err(errc(
                "miner_bid_limit",
                "minimum diamond bid exceeds the configured maximum",
            ));
        }
        if let Some(leader) = candidates.first() {
            let leader_fee = leader.tx().fee().compress(2, AmtCpr::Grow)?;
            if leader_fee > self.config.maximum {
                fee = self.config.maximum.clone();
            } else if leader_fee > fee {
                fee = if leader.tx().main() == self.address {
                    leader_fee
                } else {
                    leader_fee
                        .add_mode_u64(&self.config.step)?
                        .compress(2, AmtCpr::Grow)?
                }
                .min(self.config.maximum.clone());
            }
        }
        let now = unix_now()?;
        let mut builder =
            TxBuilder::<MainnetAction, CoinbaseTx>::standard_by(TX_TYPE_2, self.address, fee, now)?;
        builder.push_action(MainnetAction::HacdMint(mint))?;
        self.check_parent(head)?;
        builder.fill_sign_account(&self.account)?;
        self.submit(head, builder.finalize(), now)
    }

    pub fn step(&self) -> Ret<Option<BidReceipt>> {
        let _guard = self.serial.lock().map_err(|_| lock_error())?;
        let Some((head, round)) = self.current_round()? else {
            return Ok(None);
        };
        if self.node.transactions.maintained_heads().latest() != Some(head)
            || self.node.transactions.pool().count(HACD_MINT)? == 0
        {
            return Ok(None);
        }
        let height = pending_height(head)?;
        if height.is_multiple_of(5) {
            return Ok(None);
        }
        let candidates = self.round_candidates(round)?;
        let (Some(leader), Some(mine)) = self.bid_pair(&candidates) else {
            return Ok(None);
        };
        if leader.tx().main() == self.address
            || leader.tx().fee() >= &self.config.maximum
            || mine.tx().fee() >= &self.config.maximum
        {
            return Ok(None);
        }
        let minimum = self.minimum(height, round)?;
        if minimum > self.config.maximum {
            return Ok(None);
        }
        let leader_fee = leader.tx().fee().compress(2, AmtCpr::Grow)?;
        if leader_fee >= self.config.maximum {
            return Ok(None);
        }
        let step = self.config.step.clone().max(Amount::coin(1, 244));
        let fee = leader_fee
            .add_mode_u64(&step)?
            .compress(2, AmtCpr::Grow)?
            .max(minimum)
            .min(self.config.maximum.clone());
        if fee <= leader_fee || fee <= *mine.tx().fee() {
            return Ok(None);
        }

        let mut builder = TxBuilder::<MainnetAction, CoinbaseTx>::from_tx_ref(mine);
        builder.set_fee(fee)?;
        self.check_parent(head)?;
        builder.fill_sign_account(&self.account)?;
        let tx = builder.finalize();
        let latest = self.round_candidates(round)?;
        let (Some(current_leader), Some(current_mine)) = self.bid_pair(&latest) else {
            return Ok(None);
        };
        if current_leader.hash_with_fee() != leader.hash_with_fee()
            || current_mine.hash_with_fee() != mine.hash_with_fee()
        {
            return Ok(None);
        }
        let now = unix_now()?;
        match self.submit(head, tx, now) {
            Ok(receipt) => Ok(Some(receipt)),
            Err(error) if chain::codes::is_read_race(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn minimum(&self, height: u64, round: DiamondRound) -> Ret<Amount> {
        Ok(
            production::minimum_diamond_bid(height, round.number.uint())?
                .max(self.config.minimum.clone()),
        )
    }

    fn round_candidates(&self, round: DiamondRound) -> Ret<Vec<TxRef>> {
        let pool = self.node.transactions.pool();
        let mut candidates = pool.candidates(HACD_MINT, usize::MAX)?;
        candidates.retain(|tx| {
            mint_action(tx).is_some_and(|mint| {
                mint.d.number == round.number && mint.d.prev_hash == round.prev_hash
            })
        });
        Ok(candidates)
    }

    fn bid_pair<'a>(&self, candidates: &'a [TxRef]) -> (Option<&'a TxRef>, Option<&'a TxRef>) {
        let mine = candidates.iter().find(|tx| {
            tx.tx().main() == self.address
                && mint_action(tx).is_some_and(|mint| mint.d.address == self.config.reward)
        });
        (candidates.first(), mine)
    }

    fn check_parent(&self, head: HeadPosition) -> Rerr {
        if self.node.node.production_parent()? != Some(head) {
            return Err(errc(
                chain::codes::READ_HEAD_CHANGED,
                "diamond bid production parent changed",
            ));
        }
        Ok(())
    }

    fn submit(&self, head: HeadPosition, tx: TxRef, now: u64) -> Ret<BidReceipt> {
        self.check_parent(head)?;
        let submission =
            self.node
                .transactions
                .submit_transaction_at(head, &tx, SubmissionMode::Relay, now)?;
        let relay = if submission.relay {
            self.relay
                .as_ref()
                .map(|relay| relay.enqueue(self.node.node.codec().bind_tx(tx.clone())))
        } else {
            None
        };
        Ok(BidReceipt {
            tx,
            submission,
            relay,
        })
    }

    pub fn start(
        self: &Arc<Self>,
        on_failure: impl FnOnce(sys::Error) + Send + 'static,
    ) -> Ret<DiamondAutoBidder> {
        let changes = self.node.transactions.maintained_heads();
        let epoch = changes.latest().map_or(0, |head| head.head_epoch);
        let heads = Arc::new(changes.subscribe());
        if self.auto_running.swap(true, Ordering::AcqRel) {
            return Err(errc(
                "miner_bid_running",
                "automatic diamond bidding is already running",
            ));
        }
        let bidder = Arc::clone(self);
        let listener = Arc::clone(&heads);
        let join = thread::Builder::new()
            .name("diamond-bidder".into())
            .spawn(move || {
                let _running = std::mem::DropGuard::new(&bidder.auto_running, |running| {
                    running.store(false, Ordering::Release);
                });
                let result = catch_unwind(AssertUnwindSafe(|| bidder.run_auto(&listener, epoch)))
                    .unwrap_or_else(|_| {
                        Err(errc(
                            "miner_bid_worker",
                            "automatic diamond bidding panicked",
                        ))
                    });
                if let Err(error) = &result {
                    on_failure(error.clone());
                }
                result
            })
            .map_err(|error| {
                self.auto_running.store(false, Ordering::Release);
                errc("miner_bid_worker", error.to_string())
            })?;
        Ok(DiamondAutoBidder {
            heads,
            join: Some(join),
        })
    }

    fn run_auto(&self, heads: &HeadSubscription, mut epoch: u64) -> Rerr {
        let started = Instant::now();
        loop {
            let remaining = BID_WARMUP.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            match heads.wait_after(epoch, remaining) {
                HeadWait::Closed => return Ok(()),
                HeadWait::Changed(head) => epoch = head.head_epoch,
                HeadWait::Timeout => {}
            }
        }
        loop {
            match heads.wait_after(epoch, Duration::ZERO) {
                HeadWait::Closed => return Ok(()),
                HeadWait::Changed(head) => epoch = head.head_epoch,
                HeadWait::Timeout => {}
            }
            let delay = match self.step() {
                Ok(Some(receipt))
                    if matches!(receipt.submission.stored, StoreOutcome::NotStored(_)) =>
                {
                    Duration::from_secs(1)
                }
                Ok(_) => BID_INTERVAL,
                Err(error) if runtime_error(&error) => return Err(error),
                Err(_) => Duration::from_secs(1),
            };
            match heads.wait_after(epoch, delay) {
                HeadWait::Closed => return Ok(()),
                HeadWait::Changed(head) => epoch = head.head_epoch,
                HeadWait::Timeout => {}
            }
        }
    }
}

fn mint_action(tx: &TxRef) -> Option<&HacdMint> {
    if tx.tx().ty() != TX_TYPE_2 {
        return None;
    }
    match tx.tx().actions() {
        [MainnetAction::HacdMint(mint)] => Some(mint),
        _ => None,
    }
}

fn pending_height(head: HeadPosition) -> Ret<u64> {
    head.parent.height.checked_add(1).ok_or_else(|| {
        errc(
            "chain_height_overflow",
            "selected head has no next block height",
        )
    })
}

fn lock_error() -> sys::Error {
    errc("miner_bid_lock", "diamond bidding lock poisoned")
}

fn runtime_error(error: &sys::Error) -> bool {
    node::is_runtime_error(error)
        || [
            "node_failed",
            "txpool_group",
            "miner_bid_lock",
            "miner_clock",
            "chain_height_overflow",
            "mainnet_diamond_number",
            "engine_trial_unavailable",
            sys::codes::MISSING_PARAM_SECTION,
            sys::codes::MISSING_REGISTRY_ENTRY,
        ]
        .iter()
        .any(|code| error.is(code))
}

pub struct DiamondAutoBidder {
    heads: Arc<HeadSubscription>,
    join: Option<JoinHandle<Rerr>>,
}

impl DiamondAutoBidder {
    pub fn stop(&self) {
        self.heads.close();
    }

    pub fn join(mut self) -> Rerr {
        self.stop();
        self.reap()
    }

    fn reap(&mut self) -> Rerr {
        if let Some(join) = self.join.take() {
            join.join()
                .map_err(|_| errc("miner_bid_worker", "automatic diamond bidding panicked"))?
        } else {
            Ok(())
        }
    }
}

impl Drop for DiamondAutoBidder {
    fn drop(&mut self) {
        self.stop();
        if let Err(error) = self.reap() {
            sys::notice!("[DiamondBid] {error}");
        }
    }
}

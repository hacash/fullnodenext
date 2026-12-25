use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base::corestate::CoreStateRead;
use base::state::StateRead;
use base::types::{BlockView, TxProtocol as _};
use chain::{AdmissionBlock, AdmissionDecision, AdmissionDeferral};
use field::{Address, Amount, Hash};
use sys::{codes, errc, Rerr, Ret};

use crate::actions::MainnetAction;
use crate::difficulty::{hash_bigger_than, scaled_compact_hash};
use crate::params;
use crate::BlockRef;

/// Low-bid tip held pending replay (old
/// `LOW_BID_PENDING_ERR`).
pub const LOW_BID_PENDING_ERR: &str = "mint.low_bid.pending";
/// Low-bid shadow cache branch/root capacity exhausted (old
/// `LOW_BID_CACHE_FULL_ERR`).
pub const LOW_BID_CACHE_FULL_ERR: &str = "mint.low_bid.cache_full";

/// Old `base::DeferredId`: the deferred low-bid group identifier (the group
/// height, which is what the old ids carried).
pub type DeferredId = u64;

#[derive(Clone, Debug)]
struct BiddingRecord {
    usable: bool,
    tarhei: u64,
    time: u64,
    txhx: Hash,
    addr: Address,
    fee: Amount,
}

#[derive(Default)]
struct BiddingBook {
    uniq_top: Vec<BiddingRecord>,
}

#[derive(Clone)]
struct LowBidBranch {
    root_fee: Amount,
    blocks: Vec<AdmissionBlock<BlockRef>>,
}

impl LowBidBranch {
    fn create(root: AdmissionBlock<BlockRef>, root_fee: Amount) -> Self {
        Self {
            root_fee,
            blocks: vec![root],
        }
    }

    fn len(&self) -> usize {
        self.blocks.len()
    }

    fn root_hash(&self) -> Hash {
        self.blocks[0].block().hash()
    }

    fn root_difficulty(&self) -> u32 {
        self.blocks[0].block().header().difficulty
    }

    fn tip_hash(&self) -> Hash {
        self.blocks
            .last()
            .expect("branch is never empty")
            .block()
            .hash()
    }

    fn contains(&self, hash: &Hash) -> bool {
        self.blocks.iter().any(|blk| blk.block().hash() == *hash)
    }

    fn parent_index(&self, prev: &Hash) -> Option<usize> {
        self.blocks
            .iter()
            .position(|blk| blk.block().hash() == *prev)
    }

    fn push_child(&mut self, blk: AdmissionBlock<BlockRef>) {
        self.blocks.push(blk);
    }

    fn fork_from_parent(&self, parent_idx: usize, blk: AdmissionBlock<BlockRef>) -> Self {
        let mut blocks = self.blocks[..=parent_idx].to_vec();
        blocks.push(blk);
        Self {
            root_fee: self.root_fee.clone(),
            blocks,
        }
    }
}

struct LowBidGroup {
    height: u64,
    deadline: Instant,
    branches: Vec<LowBidBranch>,
}

impl LowBidGroup {
    fn create(root: AdmissionBlock<BlockRef>, root_fee: Amount) -> Self {
        Self {
            height: root.block().header().height,
            deadline: Instant::now() + DiamondBiddingInner::LOW_BID_KEEP,
            branches: vec![LowBidBranch::create(root, root_fee)],
        }
    }

    fn has_hash(&self, hash: &Hash) -> bool {
        self.branches.iter().any(|branch| branch.contains(hash))
    }

    fn deferral(&self, now: u64) -> AdmissionDeferral {
        let left = self.deadline.saturating_duration_since(Instant::now());
        AdmissionDeferral {
            id: self.height,
            retry_at: now.saturating_add(left.as_secs() + u64::from(left.subsec_nanos() != 0)),
            reason: LOW_BID_PENDING_ERR.to_owned(),
        }
    }

    fn add_root(
        &mut self,
        root: AdmissionBlock<BlockRef>,
        root_fee: Amount,
        max_branches: usize,
    ) -> bool {
        let hash = root.block().hash();
        if self.has_hash(&hash) {
            return true;
        }
        if self.branches.len() >= max_branches {
            return false;
        }
        self.branches.push(LowBidBranch::create(root, root_fee));
        true
    }

    fn matches_tip(&self, prev: &Hash) -> bool {
        self.branches
            .iter()
            .any(|branch| branch.tip_hash() == *prev)
    }

    fn try_cache_child(
        &mut self,
        blk: AdmissionBlock<BlockRef>,
        max_len: usize,
        max_branches: usize,
    ) -> bool {
        let hash = blk.block().hash();
        if self.has_hash(&hash) {
            return true;
        }
        let prev = blk.block().header().prev_hash;
        for idx in 0..self.branches.len() {
            let Some(parent_idx) = self.branches[idx].parent_index(&prev) else {
                continue;
            };
            let next_len = parent_idx + 2;
            if next_len > max_len {
                return false;
            }
            if parent_idx + 1 == self.branches[idx].len() {
                self.branches[idx].push_child(blk);
            } else {
                if self.branches.len() >= max_branches {
                    return false;
                }
                let fork = self.branches[idx].fork_from_parent(parent_idx, blk);
                self.branches.push(fork);
            }
            return true;
        }
        false
    }

    /// Sorted branches, best first (old `replay_branches`): longest first,
    /// then highest root fee, then lowest root hash.
    fn replay_branches(&self) -> Vec<LowBidBranch> {
        let mut branches = self.branches.clone();
        branches.sort_by(|a, b| {
            b.len()
                .cmp(&a.len())
                .then_with(|| b.root_fee.cmp(&a.root_fee))
                .then_with(|| a.root_hash().as_ref().cmp(b.root_hash().as_ref()))
        });
        branches
    }
}

struct DiamondBiddingInner {
    latest: u32,
    books: BTreeMap<u32, BiddingBook>,
    low_bid_groups: BTreeMap<u64, LowBidGroup>,
    /// Extracted batches stay out of the ready queue until the caller reports
    /// completion or returns them for another attempt.
    in_flight: BTreeMap<DeferredId, LowBidGroup>,
    replay_allow: BTreeMap<DeferredId, BTreeSet<Hash>>,
    block_arrive_time: BTreeMap<Hash, u64>,
    block_arrive_order: VecDeque<Hash>,
    max_shadow_len: usize,
    max_group_branches: usize,
}

impl DiamondBiddingInner {
    const DELAY_SECS: u64 = 10;
    const HACD_KEEP: usize = 10;
    const UNIQ_TOP_MAX: usize = 50;
    const LOW_BID_KEEP: Duration = Duration::from_secs(2400); // 40 min
    const BLOCK_ARRIVE_KEEP: usize = 50;

    fn new(max_shadow_len: usize) -> Self {
        let max_shadow_len = max_shadow_len.max(1);
        Self {
            latest: 0,
            books: BTreeMap::new(),
            low_bid_groups: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            replay_allow: BTreeMap::new(),
            block_arrive_time: BTreeMap::new(),
            block_arrive_order: VecDeque::new(),
            max_shadow_len,
            max_group_branches: max_shadow_len,
        }
    }

    fn record(
        &mut self,
        curr_hei: u64,
        txhx: Hash,
        addr: Address,
        fee: Amount,
        dianum: u32,
        now: u64,
    ) {
        if dianum > self.latest {
            self.latest = dianum;
        }
        let record = BiddingRecord {
            usable: true,
            tarhei: curr_hei / 5 * 5 + 5,
            time: now,
            txhx,
            addr,
            fee,
        };
        let book = self.books.entry(dianum).or_default();
        let mut updated = false;
        for item in book.uniq_top.iter_mut() {
            if item.addr != record.addr {
                continue;
            }
            if record.fee >= item.fee {
                *item = record.clone();
            }
            updated = true;
            break;
        }
        if !updated {
            book.uniq_top.push(record);
        }
        book.uniq_top
            .sort_by(|a, b| b.fee.cmp(&a.fee).then_with(|| b.time.cmp(&a.time)));
        book.uniq_top.truncate(Self::UNIQ_TOP_MAX);
        self.trim_books();
    }

    fn highest(&self, curhei: u64, dianum: u32, sta: &dyn StateRead, fblkt: u64) -> Ret<Amount> {
        if fblkt == 0 {
            return Ok(Amount::zero());
        }
        let Some(book) = self.books.get(&dianum) else {
            return Ok(Amount::zero());
        };
        let ttx = fblkt.saturating_sub(Self::DELAY_SECS);
        for r in book.uniq_top.iter() {
            let isusa = curhei <= r.tarhei || r.usable;
            if r.time < ttx && isusa {
                let hacbls = CoreStateRead::wrap(sta).balance_hac(&r.addr)?;
                if hacbls >= r.fee {
                    return Ok(r.fee.clone());
                }
            }
        }
        Ok(Amount::zero())
    }

    fn mark_block_arrival(&mut self, hei: u64, hash: Hash, now: u64) {
        if hei % 5 != 4 {
            return;
        }
        if self.block_arrive_time.contains_key(&hash) {
            return;
        }
        self.block_arrive_time.insert(hash, now);
        self.block_arrive_order.push_back(hash);
        while self.block_arrive_order.len() > Self::BLOCK_ARRIVE_KEEP {
            let Some(hx) = self.block_arrive_order.pop_front() else {
                break;
            };
            self.block_arrive_time.remove(&hx);
        }
    }

    fn prev_block_arrive_time(&self, prevhx: &Hash) -> u64 {
        self.block_arrive_time.get(prevhx).copied().unwrap_or(0)
    }

    fn add_low_bid_root(
        &mut self,
        blk: AdmissionBlock<BlockRef>,
        root_fee: Amount,
        now: u64,
    ) -> Ret<AdmissionDeferral> {
        let height = blk.block().header().height;
        match self.low_bid_groups.entry(height) {
            std::collections::btree_map::Entry::Occupied(mut ent) => {
                let group = ent.get_mut();
                if !group.add_root(blk, root_fee, self.max_group_branches) {
                    return Err(errc(codes::LEDGER_RULE, LOW_BID_CACHE_FULL_ERR));
                }
                Ok(group.deferral(now))
            }
            std::collections::btree_map::Entry::Vacant(ent) => Ok(ent
                .insert(LowBidGroup::create(blk, root_fee))
                .deferral(now)),
        }
    }

    /// Take at most one ready deferred group, the one at the lowest height.
    fn take_next_deferred_group(
        &mut self,
        root_min: u64,
        head_max: u64,
    ) -> Option<LowBidGroup> {
        self.low_bid_groups
            .retain(|_, group| group.height >= root_min && group.height <= head_max);
        let height = self.low_bid_groups.values().find_map(|group| {
            (group.deadline <= Instant::now() && !self.in_flight.contains_key(&group.height))
                .then_some(group.height)
        })?;
        self.low_bid_groups.remove(&height)
    }

    fn allow_replay_batch(&mut self, id: DeferredId, candidates: &[Vec<AdmissionBlock<BlockRef>>]) {
        let hashes = candidates
            .iter()
            .flatten()
            .map(|blk| blk.block().hash())
            .collect::<BTreeSet<_>>();
        self.replay_allow.insert(id, hashes);
    }

    fn clear_replay_batch(&mut self, id: DeferredId) {
        self.replay_allow.remove(&id);
    }

    fn is_replay_allowed(&self, hash: &Hash) -> bool {
        self.replay_allow
            .values()
            .any(|hashes| hashes.contains(hash))
    }

    fn remove_tx(&mut self, dianum: u32, hx: Hash) {
        let Some(book) = self.books.get_mut(&dianum) else {
            return;
        };
        for item in book.uniq_top.iter_mut() {
            if item.txhx == hx {
                item.usable = false;
            }
        }
    }

    fn roll(&mut self, dianum: u32) {
        if dianum > self.latest {
            self.latest = dianum;
        }
        self.trim_books();
    }

    fn trim_books(&mut self) {
        let keep_from = self.latest.saturating_sub(Self::HACD_KEEP as u32 - 1);
        self.books.retain(|num, _| *num >= keep_from);
    }
}

/// The public book (old `DiamondBidding`): one shared handle behind a mutex.
pub struct DiamondBidding {
    inner: Mutex<DiamondBiddingInner>,
}

impl DiamondBidding {
    pub fn new(max_shadow_len: usize) -> Self {
        Self {
            inner: Mutex::new(DiamondBiddingInner::new(max_shadow_len)),
        }
    }

    #[cfg(feature = "node")]
    pub(crate) fn pending_count(&self) -> usize {
        let inner = self.inner.lock().expect("bidding book lock");
        inner
            .low_bid_groups
            .values()
            .chain(inner.in_flight.values())
            .flat_map(|group| &group.branches)
            .map(|branch| branch.blocks.len())
            .sum()
    }

    pub(crate) fn next_deferred_at(&self) -> Option<Instant> {
        let inner = self.inner.lock().expect("bidding book lock");
        inner
            .low_bid_groups
            .values()
            .filter(|group| !inner.in_flight.contains_key(&group.height))
            .map(|group| group.deadline)
            .min()
    }

    /// Old `record` (tx arrival path): the caller extracts the diamond-mint
    /// inputs from the arriving tx and hands them over.
    pub fn record(
        &self,
        curr_hei: u64,
        txhx: Hash,
        addr: Address,
        fee: Amount,
        dianum: u32,
        now: u64,
    ) {
        self.inner
            .lock()
            .expect("bidding book lock")
            .record(curr_hei, txhx, addr, fee, dianum, now);
    }

    pub(crate) fn mark_block_arrival_at(&self, hei: u64, hash: Hash, now: u64) {
        self.inner
            .lock()
            .expect("bidding book lock")
            .mark_block_arrival(hei, hash, now);
    }

    pub(crate) fn check_admission_at(
        &self,
        block: &AdmissionBlock<BlockRef>,
        now: u64,
    ) -> Ret<AdmissionDecision> {
        Ok(match self.hold_shadow_block(block, now)? {
            Some(hold) => AdmissionDecision::Defer(hold),
            None => AdmissionDecision::Accept,
        })
    }

    pub(crate) fn hold_shadow_block(
        &self,
        candidate: &AdmissionBlock<BlockRef>,
        now: u64,
    ) -> Ret<Option<AdmissionDeferral>> {
        let mut inner = self.inner.lock().expect("bidding book lock");
        let block = candidate.block();
        let hash = block.hash();
        if inner.is_replay_allowed(&hash) {
            return Ok(None);
        }
        if let Some(group) = inner
            .low_bid_groups
            .values()
            .find(|group| group.has_hash(&hash))
        {
            return Ok(Some(group.deferral(now)));
        }

        let prev = block.header().prev_hash;
        let max_len = inner.max_shadow_len;
        let max_branches = inner.max_group_branches;
        let Some(group) = inner
            .low_bid_groups
            .values_mut()
            .find(|group| group.matches_tip(&prev))
        else {
            return Ok(None);
        };
        let branch = group
            .branches
            .iter()
            .find(|branch| branch.tip_hash() == prev)
            .expect("matched shadow tip");
        let parent = branch.blocks.last().expect("shadow branch has a root");
        let height = block.header().height;
        if parent.block().header().height.checked_add(1) != Some(height) {
            return Err(errc(
                codes::LEDGER_RULE,
                "low-bid tip child height does not follow its parent",
            ));
        }
        let min_pow = scaled_compact_hash(branch.root_difficulty(), 4);
        if hash_bigger_than(hash.as_ref(), &min_pow) {
            return Err(errc(
                codes::LEDGER_RULE,
                "low-bid tip child PoW hash exceeds 4x root difficulty fence",
            ));
        }
        if !group.try_cache_child(candidate.clone(), max_len, max_branches) {
            return Err(errc(codes::LEDGER_RULE, LOW_BID_CACHE_FULL_ERR));
        }
        let hold = group.deferral(now);
        inner.mark_block_arrival(height, hash, now);
        Ok(Some(hold))
    }

    /// Check placement and minimum fee before consulting the local book.
    pub(crate) fn check_highest_bid_at(
        &self,
        candidate: &AdmissionBlock<BlockRef>,
        prev_state: &dyn StateRead,
        now: u64,
    ) -> Ret<AdmissionDecision> {
        let block = candidate.block();
        let curhei = block.header().height;
        if !curhei.is_multiple_of(5) {
            return Ok(AdmissionDecision::Accept);
        }
        let Some(mint_hit) = pickout_diamond_mint(block.block()) else {
            return Ok(AdmissionDecision::Accept);
        };
        check_diamond_bid(curhei, &mint_hit)?;
        let ckn = params::MINIMUM_BID_AFTER;
        let dianum = mint_hit.dianum;
        let bidfee = mint_hit.fee;
        let mut book = self.inner.lock().expect("bidding book lock");
        let t4blkt = book.prev_block_arrive_time(&block.header().prev_hash);
        let rhbf = book.highest(curhei, dianum, prev_state, t4blkt)?;
        if bidfee < rhbf && dianum > ckn && !book.is_replay_allowed(&block.hash()) {
            let hold = book.add_low_bid_root(candidate.clone(), bidfee, now)?;
            return Ok(AdmissionDecision::Defer(hold));
        }
        book.remove_tx(dianum, mint_hit.tx_hash);
        book.roll(dianum);
        Ok(AdmissionDecision::Accept)
    }

    pub(crate) fn drain_deferred(
        &self,
        root_min: u64,
        head_max: u64,
    ) -> Option<(DeferredId, Vec<Vec<AdmissionBlock<BlockRef>>>)> {
        let mut inner = self.inner.lock().expect("bidding book lock");
        let group = inner.take_next_deferred_group(root_min, head_max)?;
        let id = group.height;
        let branches = group.replay_branches();
        let mut group_out = Vec::new();
        for branch in branches {
            group_out.push(branch.blocks);
        }
        inner.in_flight.insert(id, group);
        inner.allow_replay_batch(id, &group_out);
        Some((id, group_out))
    }

    pub(crate) fn complete_deferred_batch(&self, id: DeferredId, retry: bool) {
        let mut inner = self.inner.lock().expect("bidding book lock");
        let group = inner.in_flight.remove(&id);
        if let Some(group) = group.filter(|_| retry) {
            inner.low_bid_groups.insert(id, group);
        }
        inner.clear_replay_batch(id);
    }
}

/// The diamond-mint extraction result (old
/// `pickout_diamond_mint_action_from_block`): the first tx carrying a
/// `HacdMint` action, with its block tx index, tx identity hash, fee and
/// mint number.
struct BlockMintHit {
    tx_index: usize,
    tx_hash: Hash,
    fee: Amount,
    dianum: u32,
}

fn check_diamond_bid(height: u64, hit: &BlockMintHit) -> Rerr {
    if hit.tx_index != 1 && height > 600_000 {
        return Err(errc(
            codes::LEDGER_RULE,
            "diamond mint transaction must be the first tx in block",
        ));
    }
    check_minimum_bid(height, &hit.fee, hit.dianum)
}

pub fn minimum_diamond_bid(height: u64, number: u32) -> Ret<Amount> {
    let minimum = Amount::mei(params::block_reward_number(height)?);
    Ok(if number > params::MINIMUM_BID_AFTER {
        minimum
    } else {
        Amount::zero()
    })
}

pub(crate) fn check_minimum_bid(height: u64, fee: &Amount, number: u32) -> Rerr {
    let minimum = minimum_diamond_bid(height, number)?;
    let threshold = params::MINIMUM_BID_AFTER;
    if fee < &minimum && number > threshold {
        return Err(errc(
            codes::LEDGER_RULE,
            format!(
                "diamond bidding fee {} cannot be less than {} after number {}",
                fee.to_fin_string(),
                minimum.to_fin_string(),
                threshold
            ),
        ));
    }
    Ok(())
}

pub(crate) fn diamond_number(tx: &crate::TxRef) -> Option<u32> {
    diamond_mint(tx).map(|mint| mint.d.number.uint())
}

pub fn diamond_mint(tx: &crate::TxRef) -> Option<&protocol::mainnet::hacd::HacdMint> {
    tx.tx().actions().iter().find_map(|action| match action {
        MainnetAction::HacdMint(mint) => Some(mint),
        _ => None,
    })
}

fn pickout_diamond_mint(block: &crate::Block) -> Option<BlockMintHit> {
    block.txs.iter().enumerate().find_map(|(idx, tx)| {
        diamond_number(tx).map(|dianum| BlockMintHit {
            tx_index: idx,
            tx_hash: tx.hash(),
            fee: tx.tx().fee().clone(),
            dianum,
        })
    })
}

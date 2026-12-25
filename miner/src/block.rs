use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base::types::BlockHeader;
use chain::HeadPosition;
use field::{Address, Fixed16, Hash};
use mainnet::{CoinbaseTx, MainnetChain, MainnetNode};
use node::network::BlockAnnouncements;
use node::production::ProductionOutcome;
use node::{HeadSubscription, HeadWait, LocalChain};
use sys::{errc, Ret};

use crate::{unix_now, BlockTemplate, WorkChange};

const TEMPLATE_LIMIT: usize = 3;
const PREFIX_SIZE: usize = 24;

#[derive(Clone, Copy, Debug)]
pub struct BlockMinerConfig {
    reward: Address,
    pub message: Fixed16,
    /// Refresh the active template after this many seconds. None refreshes only on a head change.
    pub refresh_after: Option<NonZeroU64>,
}

impl BlockMinerConfig {
    pub fn new(reward: Address, message: Fixed16) -> Ret<Self> {
        mainnet::production::verify_coinbase_privakey(Some(reward))?;
        Ok(Self {
            reward,
            message,
            refresh_after: None,
        })
    }

    pub fn reward(&self) -> Address {
        self.reward
    }
}

pub struct BlockWork {
    pub header: BlockHeader,
    pub coinbase: CoinbaseTx,
    pub target: Hash,
    pub merkle_branch: Arc<[Hash]>,
    /// Non-coinbase transactions from the exact template that issued this nonce.
    pub transactions: Arc<[mainnet::TxRef]>,
}

#[derive(Clone, Copy, Debug)]
pub struct BlockSolution {
    pub height: u64,
    pub coinbase_nonce: Hash,
    pub block_nonce: u32,
}

pub struct BlockMiner {
    node: Arc<MainnetNode>,
    config: BlockMinerConfig,
    announcements: Option<BlockAnnouncements<LocalChain<MainnetChain>>>,
    heads: HeadSubscription,
    cache: Mutex<Cache>,
    available: Condvar,
}

#[derive(Default)]
struct Cache {
    head: Option<HeadPosition>,
    templates: VecDeque<Entry>,
    building: bool,
    stopped: bool,
}

struct Entry {
    template: Arc<BlockTemplate>,
    prefix: [u8; PREFIX_SIZE],
    issued: u64,
    created: Instant,
}

impl Entry {
    fn new(template: BlockTemplate) -> Ret<Self> {
        let mut prefix = [0; PREFIX_SIZE];
        getrandom::getrandom(&mut prefix)
            .map_err(|error| errc("miner_nonce_random", error.to_string()))?;
        Ok(Self {
            template: Arc::new(template),
            prefix,
            issued: 0,
            created: Instant::now(),
        })
    }

    fn issue(&mut self) -> Ret<(Arc<BlockTemplate>, Hash)> {
        self.issued = self.issued.checked_add(1).ok_or_else(|| {
            errc(
                "miner_nonce_exhausted",
                "coinbase nonce allocation space exhausted",
            )
        })?;
        let mut nonce = [0; Hash::SIZE];
        nonce[..PREFIX_SIZE].copy_from_slice(&self.prefix);
        nonce[PREFIX_SIZE..].copy_from_slice(&self.issued.to_be_bytes());
        Ok((Arc::clone(&self.template), Hash::from(nonce)))
    }

    fn contains(&self, nonce: &Hash) -> bool {
        let bytes = nonce.as_ref();
        if bytes[..PREFIX_SIZE] != self.prefix {
            return false;
        }
        let issued =
            u64::from_be_bytes(bytes[PREFIX_SIZE..].try_into().expect("eight-byte counter"));
        issued > 0 && issued <= self.issued
    }

    fn refresh_remaining(&self, after: Option<NonZeroU64>) -> Option<Duration> {
        after.map(|after| Duration::from_secs(after.get()).saturating_sub(self.created.elapsed()))
    }

    fn is_fresh(&self, after: Option<NonZeroU64>) -> bool {
        self.refresh_remaining(after)
            .is_none_or(|left| !left.is_zero())
    }
}

impl Cache {
    /// A delayed request cannot replace a newer observed head.
    fn select_head(&mut self, head: HeadPosition) -> bool {
        if self.head == Some(head) {
            return true;
        }
        if self
            .head
            .is_some_and(|old| old.head_epoch >= head.head_epoch)
        {
            return false;
        }
        self.head = Some(head);
        self.templates.clear();
        true
    }
}

struct BuildSlot<'a>(&'a BlockMiner);

impl Drop for BuildSlot<'_> {
    fn drop(&mut self) {
        let mut cache = self
            .0
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        cache.building = false;
        self.0.available.notify_all();
    }
}

impl BlockMiner {
    pub fn new(
        node: Arc<MainnetNode>,
        config: BlockMinerConfig,
        announcements: Option<BlockAnnouncements<LocalChain<MainnetChain>>>,
    ) -> Ret<Self> {
        let heads = node.node.head_changes()?.subscribe();
        Ok(Self {
            node,
            config,
            announcements,
            heads,
            cache: Mutex::new(Cache::default()),
            available: Condvar::new(),
        })
    }

    /// Allocate work, or return None when production is temporarily unavailable.
    /// A stopped miner returns an error.
    pub fn work(&self) -> Ret<Option<BlockWork>> {
        let Some((template, nonce)) = self.allocate()? else {
            return Ok(None);
        };
        let (header, coinbase) = template.candidate(nonce, 0);
        let work = BlockWork {
            header,
            coinbase,
            target: template.target(),
            merkle_branch: Arc::clone(&template.merkle_branch),
            transactions: Arc::clone(&template.transactions),
        };
        let current = self.production_parent();
        let now = unix_now();
        let cache = self.running_cache()?;
        if current? != Some(template.parent())
            || work.header.timestamp.value() > now?
            || !cache.templates.front().is_some_and(|entry| {
                Arc::ptr_eq(&entry.template, &template) && entry.is_fresh(self.config.refresh_after)
            })
        {
            return Ok(None);
        }
        Ok(Some(work))
    }

    fn allocate(&self) -> Ret<Option<(Arc<BlockTemplate>, Hash)>> {
        let mut waited = false;
        loop {
            let parent = self.production_parent();
            let now = unix_now();
            let mut cache = self.running_cache()?;
            let now = now?;
            let Some(expected) = parent? else {
                return Ok(None);
            };
            if !cache.select_head(expected) {
                return Ok(None);
            }
            if let Some(entry) = cache.templates.front_mut() {
                if entry.is_fresh(self.config.refresh_after) {
                    if entry.template.header.timestamp.value() > now {
                        return Ok(None);
                    }
                    return entry.issue().map(Some);
                }
            }
            if cache.building {
                let guard = self
                    .available
                    .wait_while(cache, |cache| cache.building && !cache.stopped)
                    .map_err(|_| cache_error())?;
                if guard.stopped {
                    return Err(stopped_error());
                }
                drop(guard);
                waited = true;
                continue;
            }
            if waited {
                return Ok(None);
            }
            cache.building = true;
            drop(cache);

            let _slot = BuildSlot(self);
            let entry = match BlockTemplate::build(
                &self.node,
                self.config.reward,
                self.config.message,
                now,
            ) {
                Ok(Some(template)) if template.parent() == expected => {
                    Entry::new(template).map(Some)
                }
                Ok(_) => Ok(None),
                Err(error) if error.is("mainnet_mining_time") => Ok(None),
                Err(error) => Err(error),
            };
            let current = if matches!(&entry, Ok(Some(_))) {
                self.production_parent()
            } else {
                Ok(None)
            };
            let mut cache = self.running_cache()?;
            let Some(mut entry) = entry? else {
                return Ok(None);
            };
            if current? != Some(expected) || cache.head != Some(expected) {
                return Ok(None);
            }
            if cache
                .templates
                .iter()
                .any(|known| known.prefix == entry.prefix)
            {
                return Err(errc(
                    "miner_nonce_random",
                    "duplicate template nonce prefix",
                ));
            }
            let allocation = entry.issue()?;
            cache.templates.push_front(entry);
            cache.templates.truncate(TEMPLATE_LIMIT);
            return Ok(Some(allocation));
        }
    }

    /// Submit an issued solution through strict Node validation.
    /// Only ProductionOutcome::Canonical reports a successful mined block.
    pub fn submit(&self, solution: BlockSolution) -> Ret<ProductionOutcome> {
        let template = {
            let cache = self.running_cache()?;
            let entry = cache
                .templates
                .iter()
                .find(|entry| entry.contains(&solution.coinbase_nonce))
                .ok_or_else(stale_work)?;
            if entry.template.parent().parent.height.checked_add(1) != Some(solution.height) {
                return Err(stale_work());
            }
            Arc::clone(&entry.template)
        };
        let Some(current) = self.production_parent()? else {
            return Ok(ProductionOutcome::Busy);
        };
        if template.parent() != current {
            return Ok(ProductionOutcome::Stale {
                expected: template.parent(),
                current,
            });
        }

        let (header, _) = template.candidate(solution.coinbase_nonce, solution.block_nonce);
        let hash = mainnet::block_hash(header.height, &header.encode_intro());
        if hash.as_ref() > template.target().as_ref() {
            return Err(errc(
                "miner_invalid_pow",
                "block hash exceeds the work target",
            ));
        }
        let block = template.seal(solution.coinbase_nonce, solution.block_nonce)?;

        let now = unix_now()?;
        if header.timestamp.value() > now {
            return Ok(ProductionOutcome::Busy);
        }
        {
            let cache = self.running_cache()?;
            if !cache.templates.iter().any(|entry| {
                Arc::ptr_eq(&entry.template, &template) && entry.contains(&solution.coinbase_nonce)
            }) {
                return Err(stale_work());
            }
        }
        let outcome = self.node.node.submit_produced_block(
            template.parent(),
            block,
            now,
            self.announcements.as_ref(),
        )?;
        if let ProductionOutcome::Canonical { head, .. } = outcome {
            let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
            if cache.head == Some(template.parent()) {
                cache.head = Some(head);
                cache.templates.clear();
            }
        }
        Ok(outcome)
    }

    /// Wait for the work identified by coinbase.miner_nonce to become stale,
    /// reach its refresh time, or stop.
    pub fn wait_change(&self, coinbase_nonce: Hash, timeout: Duration) -> Ret<WorkChange> {
        let (epoch, wait) = {
            let cache = self.lock_cache()?;
            if cache.stopped {
                return Ok(WorkChange::Stopped);
            }
            let Some(entry) = cache
                .templates
                .front()
                .filter(|entry| entry.contains(&coinbase_nonce))
            else {
                return Ok(WorkChange::Changed);
            };
            let remaining = entry.refresh_remaining(self.config.refresh_after);
            if remaining.is_some_and(|left| left.is_zero()) {
                return Ok(WorkChange::Changed);
            }
            (
                entry.template.parent().head_epoch,
                remaining.map_or(timeout, |left| timeout.min(left)),
            )
        };
        let result = self.heads.wait_after(epoch, wait);
        let cache = self.lock_cache()?;
        if cache.stopped || result == HeadWait::Closed {
            return Ok(WorkChange::Stopped);
        }
        if matches!(result, HeadWait::Changed(_))
            || !cache.templates.front().is_some_and(|entry| {
                entry.contains(&coinbase_nonce) && entry.is_fresh(self.config.refresh_after)
            })
        {
            Ok(WorkChange::Changed)
        } else {
            Ok(WorkChange::Timeout)
        }
    }

    /// Stop accepting work requests and submissions and wake waiting callers.
    /// Submissions past the final service check may finish.
    pub fn stop(&self) {
        {
            let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
            cache.stopped = true;
            cache.templates.clear();
            self.available.notify_all();
        }
        self.heads.close();
    }

    fn running_cache(&self) -> Ret<MutexGuard<'_, Cache>> {
        let cache = self.lock_cache()?;
        if cache.stopped {
            return Err(stopped_error());
        }
        Ok(cache)
    }

    fn lock_cache(&self) -> Ret<MutexGuard<'_, Cache>> {
        self.cache.lock().map_err(|_| cache_error())
    }

    fn production_parent(&self) -> Ret<Option<HeadPosition>> {
        match self.node.node.production_parent() {
            Err(error) if chain::codes::is_read_race(&error) => Ok(None),
            result => result,
        }
    }
}

fn cache_error() -> sys::Error {
    errc("miner_cache", "mining cache lock poisoned")
}

fn stale_work() -> sys::Error {
    errc(
        "miner_stale_work",
        "mining work is unknown, evicted, or no longer current",
    )
}

fn stopped_error() -> sys::Error {
    errc("miner_stopped", "mining service is stopping")
}

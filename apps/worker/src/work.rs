use crate::Miner;
use anyhow::{ensure, Context, Result};
use base::types::BlockHeader;
use field::{Address, DiamondNumber, Encode, Fixed8, Hash};
use mainnet::diamond::{self, verify_diamond_reward, DiamondRound};
use protocol::mainnet::hacd::custom_message_present;
use serde_json::Value;
use sys::ToHex;

pub(crate) enum Work {
    Block {
        header: BlockHeader,
        target: Hash,
        coin: Hash,
    },
    Diamond {
        round: DiamondRound,
        reward: Address,
        message: Hash,
        start: u64,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum Solution {
    Block {
        height: u64,
        coin: [u8; 32],
        nonce: u32,
        hash: [u8; 32],
    },
    Diamond(Vec<u8>),
}

fn bytes<const N: usize>(v: &Value) -> Result<[u8; N]> {
    let s = v.as_str().context("expected hex bytes")?;
    sys::bytes_from_hex(s.as_bytes(), N)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected {N} bytes"))
}

impl Work {
    pub fn parse(miner: Miner, v: &Value) -> Result<Self> {
        Ok(match miner {
            Miner::Block => {
                let header = BlockHeader::decode_intro(&bytes::<{ BlockHeader::INTRO_SIZE }>(
                    &v["block_intro"],
                )?)?;
                ensure!(
                    Some(header.height) == v["height"].as_u64(),
                    "inconsistent block height"
                );
                Self::Block {
                    header,
                    target: Hash::from(bytes::<32>(&v["target_hash"])?),
                    coin: Hash::from(bytes::<32>(&v["coinbase_nonce"])?),
                }
            }
            Miner::Diamond => {
                let number = DiamondNumber::from_checked(
                    v["number"].as_u64().context("missing number")?.try_into()?,
                )
                .filter(|n| n.uint() > 0)
                .context("invalid diamond number")?;
                let prev_hash = Hash::from(bytes::<32>(&v["prev_hash"])?);
                let reward = Address::from_readable(
                    v["reward_address"]
                        .as_str()
                        .context("missing reward address")?,
                )?;
                verify_diamond_reward(reward)?;
                let custom = custom_message_present(number);
                ensure!(
                    Some(custom) == v["custom_message_required"].as_bool(),
                    "diamond rules mismatch"
                );
                let mut random = [0; 40];
                getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("{e}"))?;
                let start = u64::from_be_bytes(random[..8].try_into().unwrap());
                let message = if custom {
                    Hash::from(<[u8; 32]>::try_from(&random[8..]).unwrap())
                } else {
                    Hash::default()
                };
                Self::Diamond {
                    round: DiamondRound { number, prev_hash },
                    reward,
                    message,
                    start,
                }
            }
        })
    }

    pub fn notice(&self, wait: u64) -> String {
        match self {
            Self::Block { header, coin, .. } => format!(
                "/miner/notice?height={}&coinbase_nonce={}&wait={wait}",
                header.height,
                coin.as_ref().to_hex()
            ),
            Self::Diamond { round, reward, .. } => format!(
                "/diamondminer/notice?number={}&prev_hash={}&reward_address={}&wait={wait}",
                round.number.uint(),
                round.prev_hash.as_ref().to_hex(),
                reward.to_readable()
            ),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Block { header, .. } => format!("block {}", header.height),
            Self::Diamond { round, reward, .. } => format!(
                "diamond {} reward {}",
                round.number.uint(),
                reward.to_readable()
            ),
        }
    }

    pub fn check(&self, offset: u64) -> Option<Solution> {
        match self {
            Self::Block {
                header,
                coin,
                target,
            } => {
                let nonce = offset as u32;
                let mut h = *header;
                h.nonce = nonce;
                let hash = mainnet::block_hash(h.height, &h.encode_intro());
                if hash.as_ref() > target.as_ref() {
                    return None;
                }
                Some(Solution::Block {
                    height: h.height,
                    coin: *coin.as_array(),
                    nonce,
                    hash: *hash.as_array(),
                })
            }
            Self::Diamond {
                round,
                reward,
                message,
                start,
            } => {
                let nonce = Fixed8::from(start.wrapping_add(offset).to_be_bytes());
                let action = round.search(*reward, nonce, *message)?;
                Some(Solution::Diamond(action.encode()))
            }
        }
    }
}

#[derive(Default, Clone)]
pub struct Progress {
    pub count: u128,
    best: Option<[u8; 32]>,
    digits: Option<([u8; 16], usize)>,
}

impl Progress {
    fn block(&mut self, hash: [u8; 32]) {
        self.best = Some(self.best.unwrap_or(hash).min(hash));
    }
    fn diamond(&mut self, digits: [u8; 16]) {
        let score = digits.iter().take_while(|&&c| c == b'0').count();
        if self.digits.is_none_or(|(_, old)| score > old) {
            self.digits = Some((digits, score))
        }
    }
    #[cfg(feature = "opencl")]
    pub fn record_batch(&mut self, work: &Work, best: [u8; 32], count: usize) {
        self.count += count as u128;
        match work {
            Work::Block { .. } => self.block(best),
            Work::Diamond { .. } => self.diamond(diamond::diamond_hash(&best)),
        }
    }
    pub fn add(&mut self, other: &Self) {
        self.count += other.count;
        if let Some(h) = other.best {
            self.best = Some(h.min(self.best.unwrap_or(h)))
        }
        if let Some((d, n)) = other.digits {
            if self.digits.is_none_or(|(_, old)| old < n) {
                self.digits = Some((d, n))
            }
        }
    }
    pub fn report(&self, line: &mut sys::display::Message, work: &Work, elapsed: f64, limit: u128) {
        use sys::display::write;
        let rate = self.count as f64 / elapsed;
        write!(
            line,
            "{} {}/{} {rate:.1} H/s",
            work.label(),
            self.count,
            limit
        );
        if let (Some(h), Work::Block { header, target, .. }) = (self.best, work) {
            let p = target
                .as_ref()
                .iter()
                .rev()
                .fold(1., |p, &b| (p + b as f64) / 256.);
            if let Ok(reward) = mainnet::params::block_reward_number(header.height) {
                write!(line, " ~{:.8} HAC/day", rate * 86400. * p * reward as f64);
            }
            write!(line, " best {}", h.to_hex());
        }
        if let Some((digits, n)) = self.digits {
            write!(
                line,
                " best {} ({n} zeros)",
                String::from_utf8_lossy(&digits)
            );
        }
    }
}

impl Work {
    #[cfg(feature = "opencl")]
    pub fn input(&self, first: u64) -> (Vec<u8>, u64, u32, worker_opencl::Filter) {
        match self {
            Self::Block { header, target, .. } => (
                header.encode_intro().to_vec(),
                first,
                mainnet::block_hash_repeat(header.height) as u32,
                worker_opencl::Filter::Block(*target.as_array()),
            ),
            Self::Diamond {
                round,
                reward,
                message,
                start,
            } => {
                let (data, len) = round.input(*reward, Fixed8::default(), *message);
                (
                    data[..len].to_vec(),
                    start.wrapping_add(first),
                    diamond::mine_diamond_hash_repeat(round.number.uint()) as u32,
                    worker_opencl::Filter::Diamond(round.number.uint()),
                )
            }
        }
    }
    pub fn hash(&self, offset: u64) -> [u8; 32] {
        match self {
            Self::Block { header, .. } => {
                let mut h = *header;
                h.nonce = offset as u32;
                *mainnet::block_hash(h.height, &h.encode_intro()).as_array()
            }
            Self::Diamond {
                round,
                reward,
                message,
                start,
            } => {
                let nonce = Fixed8::from(start.wrapping_add(offset).to_be_bytes());
                round.hashes(*reward, nonce, *message).1
            }
        }
    }
    pub fn candidate(&self, digest: [u8; 32], stats: &mut Progress) -> bool {
        stats.count += 1;
        match self {
            Self::Block { target, .. } => {
                stats.block(digest);
                digest.as_slice() <= target.as_ref()
            }
            Self::Diamond { .. } => {
                let digits = diamond::diamond_hash(&digest);
                stats.diamond(digits);
                diamond::check_diamond_hash_result(&digits).is_some()
            }
        }
    }
}

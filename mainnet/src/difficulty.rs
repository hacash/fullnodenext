//! Mainnet PoW difficulty (deterministic port of
//! `old/mint/src/consensus/difficulty.rs`, mainnet branch only).
//!
//! Mainnet retarget law:
//! - heights below [`ASERT_UPGRADE_HEIGHT`] (pre-ASERT): the difficulty is
//!   NEVER recomputed — `target` echoes the parent's compact value (old
//!   `DifficultyGnr::target` mainnet branch; the old arrival/before-execute
//!   callers skip the whole difficulty check pre-ASERT anyway);
//! - heights at/after [`ASERT_UPGRADE_HEIGHT`]: ASERT (absent
//!   elapsed-time-with-anchor target from the activation block), exactly the
//!   old `target_asert`.
//!
//! The non-mainnet bootstrap / weighted-sliding branches of the old file are
//! side/test-chain behavior and are deliberately NOT ported here: this module
//! is the mainnet leaf kit's rules engine (the dev chain owns its own
//! consensus). No wall clock: timestamps enter as parameters and through the
//! supplied [`BlockHistory`].

use num_bigint::BigUint;

use base::consensus::{BlockHistory, MintParams};
use sys::{codes, errc, Ret};

/// Compact difficulty ceiling (old `LOWEST_DIFFICULTY`).
pub const LOWEST_DIFFICULTY: u32 = 0xffff_ffff;

/// Mainnet ASERT activation height (inclusive).
pub const ASERT_UPGRADE_HEIGHT: u64 = 738_654;
/// Compact target seeded at the activation height.
pub const ASERT_START_TARGET_NUM: u32 = 0xe9cf_ffff;

const ASERT_HALF_LIFE: i64 = 10_800;
const ASERT_RADIX_BITS: u32 = 16;
const ASERT_RADIX: i64 = 1i64 << ASERT_RADIX_BITS;
const ASERT_POLY_1: u128 = 195_766_423_245_049;
const ASERT_POLY_2: u128 = 971_821_376;
const ASERT_POLY_3: u128 = 5127;
const ASERT_POLY_TERM_SHIFT: usize = 48;
const ASERT_EASING_MAX_SCALE: u8 = 2;

/// Difficulty-relevant parameter slice (old `DifficultyConfig`, mainnet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DifficultyConfig {
    pub difficulty_adjust_blocks: u64,
    pub difficulty_group_blocks: u64,
    pub each_block_target_time: u64,
}

impl DifficultyConfig {
    /// Slice the consensus mint parameters (old `from_mint_params` with the
    /// mainnet chain id fixed).
    pub const fn from_mint_params(params: &MintParams) -> Self {
        Self {
            difficulty_adjust_blocks: params.difficulty_adjust_blocks,
            difficulty_group_blocks: params.difficulty_group_blocks,
            each_block_target_time: params.each_block_target_time,
        }
    }
}

/// Mainnet difficulty generator (old `DifficultyGnr`, mainnet branch).
#[derive(Clone, Copy, Debug)]
pub struct DifficultyGnr {
    cnf: DifficultyConfig,
}

impl DifficultyGnr {
    /// Build from the mainnet mint parameters; keeps the old constructor
    /// invariants (positive, group divides window).
    pub fn new(cnf: DifficultyConfig) -> Self {
        assert!(cnf.difficulty_adjust_blocks > 0);
        assert!(cnf.difficulty_group_blocks > 0);
        assert_eq!(
            cnf.difficulty_adjust_blocks % cnf.difficulty_group_blocks,
            0
        );
        Self { cnf }
    }

    /// The kit's difficulty configuration (kit mint params).
    pub fn from_mint_params(params: &MintParams) -> Self {
        Self::new(DifficultyConfig::from_mint_params(params))
    }

    /// Retarget for `hei` (old `DifficultyGnr::target`, mainnet branch):
    /// pre-ASERT heights echo the parent's compact difficulty; ASERT heights
    /// compute `target_asert` against the supplied (candidate parent's
    /// branch) history.
    pub fn target(
        &self,
        prevdiff: u32,
        _prevblkt: u64,
        hei: u64,
        blkt: u64,
        history: &dyn BlockHistory,
    ) -> Ret<DifficultyTarget> {
        if self.is_asert_height(hei) {
            return self.target_asert(prevdiff, hei, blkt, history);
        }
        Ok(DifficultyTarget::from_num(prevdiff))
    }

    pub fn is_asert_height(&self, hei: u64) -> bool {
        hei >= ASERT_UPGRADE_HEIGHT
    }

    /// Mainnet heights before the ASERT activation: the old arrival and
    /// before-execute checks skip difficulty entirely there.
    pub fn is_pre_asert_mainnet(&self, hei: u64) -> bool {
        !self.is_asert_height(hei)
    }

    pub(crate) fn adjust_blocks(&self) -> u64 {
        self.cnf.difficulty_adjust_blocks
    }

    /// `(timestamp, pow_difficulty)` of the stored block at `hei`
    /// (old `block_intro`).
    fn block_intro(&self, hei: u64, history: &dyn BlockHistory) -> Ret<(u64, u32)> {
        let block = match history.block_at_height(hei)? {
            Some(block) => block,
            None => {
                return Err(errc(
                    codes::LEDGER_RULE,
                    format!("difficulty block missing: block_height={}", hei),
                ))
            }
        };
        let header = block.header();
        Ok((header.timestamp.value(), header.difficulty))
    }

    /// ASERT target (old `target_asert`): anchored at
    /// `(ASERT_UPGRADE_HEIGHT, ASERT_START_TARGET_NUM)`; the anchor
    /// timestamp is read from the history. `hei == ASERT_UPGRADE_HEIGHT`
    /// returns the seed target itself.
    pub fn target_asert(
        &self,
        prevdiff: u32,
        hei: u64,
        blkt: u64,
        history: &dyn BlockHistory,
    ) -> Ret<DifficultyTarget> {
        let upgrade_hei = ASERT_UPGRADE_HEIGHT;
        if hei == upgrade_hei {
            return Ok(DifficultyTarget::from_num(ASERT_START_TARGET_NUM));
        }
        let (anchor_time, _) = self.block_intro(upgrade_hei, history)?;
        let anchor_target = u32_to_biguint(ASERT_START_TARGET_NUM);
        let time_delta = blkt as i128 - anchor_time as i128;
        let height_delta = hei as i128 - upgrade_hei as i128;
        let exponent = ((time_delta - self.cnf.each_block_target_time as i128 * height_delta)
            * ASERT_RADIX as i128)
            / ASERT_HALF_LIFE as i128;
        let num_shifts = exponent >> ASERT_RADIX_BITS;
        let frac = (exponent - (num_shifts << ASERT_RADIX_BITS)) as u128;
        let frac2 = frac * frac;
        let frac3 = frac2 * frac;
        let factor = (((ASERT_POLY_1 * frac
            + ASERT_POLY_2 * frac2
            + ASERT_POLY_3 * frac3
            + (1u128 << (ASERT_POLY_TERM_SHIFT - 1)))
            >> ASERT_POLY_TERM_SHIFT)
            + ASERT_RADIX as u128) as u64;
        let prev_target = u32_to_biguint(prevdiff);
        let ease_target = prev_target * BigUint::from(ASERT_EASING_MAX_SCALE);
        let max_target = u32_to_biguint(LOWEST_DIFFICULTY);
        let mut next_target = anchor_target * BigUint::from(factor);
        if num_shifts < 0 {
            next_target >>= (-num_shifts) as usize;
        } else if num_shifts > 0 {
            next_target <<= num_shifts as usize;
        }
        next_target >>= ASERT_RADIX_BITS as usize;
        if next_target == BigUint::default() {
            return Ok(DifficultyTarget::from_big(BigUint::from(1u8)));
        }
        if next_target > ease_target {
            next_target = ease_target;
        }
        if next_target > max_target {
            return Ok(DifficultyTarget::from_num(LOWEST_DIFFICULTY));
        }
        Ok(DifficultyTarget::from_big(next_target))
    }
}

/// Compact difficulty expanded to its 32-byte PoW bound (old
/// `DifficultyTarget` minus the unused raw `big` handle; the compact `num`
/// and the bound `hash` are what every check consumes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DifficultyTarget {
    pub num: u32,
    pub hash: [u8; 32],
}

impl DifficultyTarget {
    pub fn from_num(num: u32) -> Self {
        Self::from_big(u32_to_biguint(num))
    }

    pub fn from_big(big: BigUint) -> Self {
        let num = biguint_to_u32(&big);
        Self {
            num,
            hash: u32_to_hash(num),
        }
    }
}

/// Compact PoW bound for `scale ×` a header difficulty (old
/// `scaled_compact_hash`; used by the low-bid fence in the admission book).
pub fn scaled_compact_hash(diff: u32, scale: u32) -> [u8; 32] {
    DifficultyTarget::from_big(u32_to_biguint(diff) * BigUint::from(scale)).hash
}

pub fn u32_to_biguint(diff: u32) -> BigUint {
    BigUint::from_bytes_be(&u32_to_hash(diff))
}

pub fn biguint_to_hash(bn: &BigUint) -> [u8; 32] {
    let res = bn.to_bytes_be();
    if res.len() > 32 {
        // Targets above the 256-bit hash space are equivalent to the maximum
        // representable target.
        return [255u8; 32];
    }
    let mut hash = [0u8; 32];
    hash[32 - res.len()..].copy_from_slice(&res);
    hash
}

/// Big-endian byte compare: `a > b` (old `hash_bigger_than`).
pub fn hash_bigger_than(a: &[u8], b: &[u8]) -> bool {
    let sz = a.len().min(b.len());
    for i in 0..sz {
        if a[i] > b[i] {
            return true;
        } else if a[i] < b[i] {
            return false;
        }
    }
    false
}

pub fn biguint_to_u32(big: &BigUint) -> u32 {
    hash_to_u32(&biguint_to_hash(big))
}

/// Compact difficulty `u32` -> 32-byte target hash (mainnet-compatible bit
/// packing; verbatim port of the old `u32_to_hash`).
pub fn u32_to_hash(num: u32) -> [u8; 32] {
    if num == 0 {
        return [0u8; 32];
    }
    let numbts = num.to_be_bytes();
    let lzero = 255usize.saturating_sub(numbts[0] as usize);
    let bits2 = [
        byte_to_bits(numbts[1]),
        byte_to_bits(numbts[2]),
        byte_to_bits(numbts[3]),
    ]
    .concat();
    let keep = BITS.saturating_sub(lzero).min(bits2.len());
    let mut bits = Vec::with_capacity(BITS);
    bits.extend(std::iter::repeat_n(0u8, lzero));
    bits.extend_from_slice(&bits2[..keep]);
    bits.resize(BITS, 0);
    bits_to_bytes(bits.as_slice().try_into().expect("256 bits"))
}

pub(crate) fn claimed_target(height: u64, compact: u32) -> [u8; 32] {
    // Go mint/difficulty/algo_v2.go switches from algo.go's V1 at 288 * 160.
    if height >= 46_080 {
        return u32_to_hash(compact);
    }

    let numbts = compact.to_be_bytes();
    let lzero = 255 - numbts[0] as usize;
    // V1 discards the final partial byte before padding the target with zeros.
    let end = ((lzero + 25) / 8 * 8).min(BITS);
    let mut bits = [0u8; BITS];
    bits[lzero] = 1;
    let mantissa = numbts[1..].iter().flat_map(|&byte| byte_to_bits(byte));
    for (slot, bit) in bits[lzero + 1..end].iter_mut().zip(mantissa) {
        *slot = bit;
    }
    bits_to_bytes(&bits)
}

/// 32-byte target hash -> nearest compact difficulty (verbatim port of the
/// old `hash_to_u32`).
pub fn hash_to_u32(hx: &[u8; 32]) -> u32 {
    let bits = bytes_to_bits(hx).to_vec();
    let lzero = left_zero(&bits);
    if lzero >= BITS {
        return 0;
    }
    let mut body = bits[lzero..].to_vec();
    body.truncate(24);
    body.resize(24, 1);
    let mut padded = body;
    padded.resize(BITS, 0);
    let reshx = bits_to_bytes(padded.as_slice().try_into().expect("256 bits"));
    let mut u32bts = [0u8; 4];
    u32bts[0] = 255 - lzero as u8;
    u32bts[1] = reshx[0];
    u32bts[2] = reshx[1];
    u32bts[3] = reshx[2];
    u32::from_be_bytes(u32bts)
}

const HXS: usize = 32;
const BITS: usize = HXS * 8;

fn left_zero(buf: &[u8]) -> usize {
    for (i, a) in buf.iter().enumerate() {
        if *a > 0 {
            return i;
        }
    }
    buf.len()
}

fn bits_to_bytes(bits: &[u8; BITS]) -> [u8; HXS] {
    let mut res = [0u8; HXS];
    for (i, slot) in res.iter_mut().enumerate() {
        let x = i * 8;
        *slot = bits_to_byte(bits[x..x + 8].try_into().expect("8 bits"));
    }
    res
}

fn bytes_to_bits(bytes: &[u8; HXS]) -> [u8; BITS] {
    let mut res = [0u8; BITS];
    for (i, b) in bytes.iter().enumerate() {
        let bits = byte_to_bits(*b);
        res[i * 8..(i + 1) * 8].copy_from_slice(&bits);
    }
    res
}

fn bits_to_byte(bits: [u8; 8]) -> u8 {
    bits[7]
        + 2 * bits[6]
        + 4 * bits[5]
        + 8 * bits[4]
        + 16 * bits[3]
        + 32 * bits[2]
        + 64 * bits[1]
        + 128 * bits[0]
}

fn byte_to_bits(b: u8) -> [u8; 8] {
    [
        (b >> 7) & 0x1,
        (b >> 6) & 0x1,
        (b >> 5) & 0x1,
        (b >> 4) & 0x1,
        (b >> 3) & 0x1,
        (b >> 2) & 0x1,
        (b >> 1) & 0x1,
        b & 0x1,
    ]
}

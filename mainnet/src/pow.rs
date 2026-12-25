use field::Hash;

pub struct X16rs;

#[cfg(feature = "execute")]
impl engine::BlockHasher for X16rs {
    const HASH: fn(u64, &[u8]) -> Hash = block_hash;
}

pub fn block_hash_repeat(height: u64) -> i32 {
    (height / 50_000 + 1).min(16) as i32
}

pub fn block_hash(height: u64, intro: &[u8]) -> Hash {
    let repeat = block_hash_repeat(height);
    let reshash = sys::calculate_hash(intro);
    Hash::from(x16rs::x16rs_hash(repeat, &reshash))
}

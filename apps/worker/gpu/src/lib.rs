#![cfg(feature = "runtime")]

use anyhow::{ensure, Context, Result};
use ocl::enums::{
    DeviceInfo as D, DeviceInfoResult as V, KernelWorkGroupInfo as K,
    KernelWorkGroupInfoResult as R,
};
use ocl::{Buffer, Kernel, Platform, ProQue};

const SLOTS: usize = 32;
const HEADER: usize = 10;
const CHECK_BATCH: usize = 521;

#[derive(Clone, Copy)]
pub enum Filter {
    Block([u8; 32]),
    Diamond(u32),
}

pub struct Batch {
    pub best: [u8; 32],
    pub hits: Vec<u32>,
}

pub struct Device {
    pub name: String,
    kernel: Kernel,
    seed: Buffer<u8>,
    finish: Kernel,
    lanes: Buffer<u32>,
    result: Buffer<u32>,
    capacity: usize,
    global: usize,
    local: usize,
}

pub fn devices(platform: usize) -> Result<Vec<ocl::Device>> {
    let platforms = Platform::list_from_core(ocl::core::get_platform_ids()?);
    let platform = *platforms.get(platform).context("invalid OpenCL platform")?;
    Ok(ocl::Device::list_all(platform)?)
}

impl Device {
    pub fn open(dev: ocl::Device, groups: usize, local: usize, units: u32) -> Result<Self> {
        let global = groups.checked_mul(local).context("work size overflow")?;
        let size = global
            .checked_mul(units as usize)
            .context("batch overflow")?;
        ensure!(
            size > 0 && size <= u32::MAX as usize,
            "invalid OpenCL batch"
        );
        let words = global
            .checked_mul(10)
            .context("lane size overflow")?
            .max(CHECK_BATCH * 8);
        let bytes = words.checked_mul(4).context("buffer size overflow")?;
        ensure!(
            matches!(dev.info(D::EndianLittle)?, V::EndianLittle(true)),
            "little-endian GPU required"
        );
        ensure!(
            matches!(dev.info(D::MaxWorkItemSizes)?,V::MaxWorkItemSizes(v) if local<=v[0]),
            "local_size exceeds device limit"
        );
        ensure!(
            matches!(dev.info(D::MaxMemAllocSize)?,V::MaxMemAllocSize(max) if bytes as u64<=max),
            "reduce GPU batch size"
        );
        let platform = match dev.info(D::Platform)? {
            V::Platform(id) => Platform::new(id),
            _ => anyhow::bail!("device platform unavailable"),
        };
        let queue = ProQue::builder()
            .platform(platform)
            .device(dev)
            .src({
                let source = include_str!(concat!(env!("OUT_DIR"), "/worker.cl"));
                #[cfg(test)]
                let source = format!("#define FILTER_TEST 1\n{source}");
                source
            })
            .dims(global)
            .build()?;
        let seed = Buffer::<u8>::builder()
            .queue(queue.queue().clone())
            .len(128usize)
            .build()?;
        let lanes = Buffer::<u32>::builder()
            .queue(queue.queue().clone())
            .len(words)
            .build()?;
        let result = Buffer::<u32>::builder()
            .queue(queue.queue().clone())
            .len(HEADER + SLOTS)
            .build()?;
        let kernel = queue
            .kernel_builder("search")
            .local_work_size(local)
            .arg(&seed)
            .arg(0u64)
            .arg(0u32)
            .arg(0u32)
            .arg(0u32)
            .arg(0u32)
            .arg(&lanes)
            .arg(&result)
            .arg(SLOTS as u32)
            .build()?;
        ensure!(
            matches!(kernel.wg_info(dev,K::WorkGroupSize)?,R::WorkGroupSize(max) if local<=max),
            "local_size exceeds kernel limit"
        );
        ensure!(
            matches!((kernel.wg_info(dev,K::LocalMemSize)?,dev.info(D::LocalMemSize)?),(R::LocalMemSize(need),V::LocalMemSize(have)) if need<=have),
            "insufficient local memory"
        );
        let finish = queue
            .kernel_builder("finish_batch")
            .global_work_size(64usize)
            .local_work_size(64usize)
            .arg(&seed)
            .arg(&lanes)
            .arg(&result)
            .arg(0u32)
            .arg(0u32)
            .build()?;
        ensure!(
            matches!(finish.wg_info(dev,K::WorkGroupSize)?,R::WorkGroupSize(max) if max>=64),
            "reduction needs 64 lanes"
        );
        let mut d = Self {
            name: dev.name()?,
            kernel,
            seed,
            lanes,
            result,
            finish,
            capacity: size,
            global,
            local,
        };
        d.verify(false)?;
        Ok(d)
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    fn prepare(&mut self, input: &[u8], rounds: u32, filter: Filter, mode: u32) -> Result<()> {
        let mut padded = [0u8; 128];
        let number = match filter {
            Filter::Block(target) => {
                ensure!(input.len() == 89, "invalid block intro");
                padded[96..].copy_from_slice(&target);
                0
            }
            Filter::Diamond(n) => {
                ensure!(
                    matches!(input.len(), 61 | 93) && n > 0,
                    "invalid diamond input"
                );
                n
            }
        };
        padded[..input.len()].copy_from_slice(input);
        padded[input.len()] = 6;
        self.seed.write(&padded[..]).enq()?;
        self.kernel.set_arg(2, rounds)?;
        self.kernel.set_arg(4, number)?;
        self.kernel.set_arg(5, mode)?;
        self.finish.set_arg(4, number)?;
        Ok(())
    }

    fn launch(&mut self, first: u64, count: usize) -> Result<()> {
        ensure!(count > 0 && count <= self.capacity, "invalid OpenCL batch");
        self.kernel.set_arg(1, first)?;
        self.kernel.set_arg(3, count as u32)?;
        let active = self.global.min(count.div_ceil(self.local) * self.local);
        // SAFETY: one writer per lane, fixed argument types, retained buffers.
        // Diagnostic runs are separately bounded by CHECK_BATCH.
        unsafe {
            self.kernel.cmd().global_work_size(active).enq()?;
        }
        Ok(())
    }

    pub fn search(
        &mut self,
        input: &[u8],
        first: u64,
        rounds: u32,
        count: usize,
        filter: Filter,
    ) -> Result<Batch> {
        self.prepare(input, rounds, filter, 0)?;
        self.collect(first, count)
    }

    fn collect(&mut self, first: u64, count: usize) -> Result<Batch> {
        let mut hits = Vec::new();
        let best = self.range(first, 0, count, &mut hits)?;
        hits.sort_unstable();
        ensure!(hits.windows(2).all(|w| w[0] != w[1]), "duplicate GPU hit");
        Ok(Batch { best, hits })
    }

    fn range(
        &mut self,
        first: u64,
        base: usize,
        count: usize,
        hits: &mut Vec<u32>,
    ) -> Result<[u8; 32]> {
        self.result.write(&[0u32][..]).enq()?;
        self.launch(first.wrapping_add(base as u64), count)?;
        self.finish.set_arg(3, self.global.min(count) as u32)?;
        // SAFETY: same in-order queue, exactly one 64-lane reduction group.
        unsafe {
            self.finish.enq()?;
        }
        let mut header = [0u32; HEADER];
        self.result.read(&mut header[..]).enq()?;
        let n = header[0] as usize;
        ensure!(
            n <= count && (header[1] as usize) < count,
            "invalid GPU result header"
        );
        if n > SLOTS {
            // Ignore the truncated prefix. Commit no hits until every subrange succeeds.
            let before = hits.len();
            let mid = count / 2;
            self.range(first, base, mid, hits)?;
            self.range(first, base + mid, count - mid, hits)?;
            ensure!(hits.len() - before == n, "inconsistent GPU overflow replay");
        } else if n > 0 {
            let mut offsets = [0u32; SLOTS];
            self.result.read(&mut offsets[..n]).offset(HEADER).enq()?;
            for &index in &offsets[..n] {
                ensure!((index as usize) < count, "invalid GPU hit index");
                hits.push((base + index as usize) as u32);
            }
        }
        Ok(digest(&header[2..]))
    }

    fn verify(&mut self, full: bool) -> Result<()> {
        let mut seen = 0u16;
        let mut checked = 0;
        for len in [89, 61, 93] {
            let mut input: Vec<_> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
            let first = if len == 89 {
                u32::MAX as u64 - 128
            } else {
                u64::MAX - 128
            };
            let rounds: &[u32] = if full {
                &[
                    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 33, 2048,
                ]
            } else {
                &[1, 16]
            };
            for &r in rounds {
                let total = if r == 2048 {
                    3
                } else if full {
                    521
                } else {
                    97
                };
                if full {
                    // Vary non-nonce bytes between launches, including the last message byte.
                    input[0] = r as u8;
                    input[len - 1] = self.global as u8;
                }
                let mut pos = 0;
                while pos < total {
                    let n = self.capacity().min(total - pos).min(CHECK_BATCH);
                    let start = first.wrapping_add(pos as u64);
                    let filter = if len == 89 {
                        Filter::Block([255; 32])
                    } else {
                        Filter::Diamond(1)
                    };
                    self.prepare(&input, r, filter, 1)?;
                    self.launch(start, n)?;
                    let mut words = vec![0u32; n * 8];
                    self.lanes.read(&mut words[..]).enq()?;
                    let hashes = words.chunks_exact(8).map(digest).collect::<Vec<_>>();
                    for (i, actual) in hashes.iter().enumerate() {
                        let nonce = start.wrapping_add(i as u64).to_be_bytes();
                        if len == 89 {
                            input[79..83].copy_from_slice(&nonce[4..])
                        } else {
                            input[32..40].copy_from_slice(&nonce)
                        }
                        let seed = sys::calculate_hash(&input);
                        let branch = seed[28] & 15;
                        if r == 1 {
                            seen |= 1 << branch;
                        }
                        let expected = hacash_x16rs::x16rs_hash(r as i32, &seed);
                        ensure!(*actual==expected,"OpenCL mismatch len={len} rounds={r} branch={branch} index={} GPU={actual:02x?} CPU={expected:02x?}",pos+i);
                        checked += 1;
                    }
                    // Exercise the actual reduction and output ABI as well as the diagnostic path.
                    if len == 89 {
                        let (idx, &best) =
                            hashes.iter().enumerate().min_by_key(|(_, h)| *h).unwrap();
                        let sample = self.search(&input, start, r, n, Filter::Block(best))?;
                        ensure!(
                            sample.best == best && sample.hits == [idx as u32],
                            "PoW minimum or inclusive target mismatch"
                        );
                        let mut below = best;
                        if let Some(i) = below.iter().rposition(|b| *b != 0) {
                            below[i] -= 1;
                            below[i + 1..].fill(255);
                            let miss = self.search(&input, start, r, n, Filter::Block(below))?;
                            ensure!(
                                miss.best == best && miss.hits.is_empty(),
                                "PoW target mismatch"
                            );
                        }
                    } else {
                        let mut hits = vec![];
                        let mut best = hashes[0];
                        let mut score = 0;
                        for (idx, &hash) in hashes.iter().enumerate() {
                            let mut base = 13;
                            let mut digits = [0; 16];
                            for (digit, pair) in digits.iter_mut().zip(hash.chunks_exact(2)) {
                                *digit = base * u32::from(pair[0]) * u32::from(pair[1]) % 17;
                                base = if *digit == 0 { 13 } else { *digit };
                            }
                            let zeros = digits.iter().take_while(|&&d| d == 0).count();
                            if zeros > score {
                                best = hash;
                                score = zeros;
                            }
                            if zeros == 10 && !digits[10..].contains(&0) {
                                hits.push(idx as u32)
                            }
                        }
                        let sample = self.search(&input, start, r, n, filter)?;
                        ensure!(
                            sample.best == best && sample.hits == hits,
                            "HACD reduction or filter mismatch"
                        );
                    }
                    pos += n;
                }
            }
        }
        ensure!(seen == u16::MAX, "incomplete X16RS coverage");
        eprintln!("{} verified {checked} hashes, 16 branches", self.name);
        Ok(())
    }
}

fn digest(words: &[u32]) -> [u8; 32] {
    let mut bytes = [0; 32];
    for (dst, word) in bytes.chunks_exact_mut(4).zip(words) {
        dst.copy_from_slice(&word.to_le_bytes())
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    // Inject SHA3/X16RS output pairs only in the test build. Each interval
    // still uses the real predicate, atomic append, reduction and split replay.
    fn diamonds(d: &mut Device) {
        let mut data = [0u8; 128];
        data[32 + 20..].fill(1);
        let first = u64::MAX - 17;
        let mut run = |data: &[u8; 128], number: u32, count: usize| {
            d.prepare(&[0; 93], 1, Filter::Diamond(number), 2).unwrap();
            d.seed.write(&data[..]).enq().unwrap();
            d.collect(first, count).unwrap().hits
        };
        for count in [1, 31, 32, 33, 129, 173] {
            assert_eq!(run(&data, 1, count), (0..count as u32).collect::<Vec<_>>());
        }
        for i in (64..96).step_by(3) {
            data[i] = 17;
        }
        let expected = (0..173u32)
            .filter(|i| !(first.wrapping_add(u64::from(*i)) % 32).is_multiple_of(3))
            .collect::<Vec<_>>();
        assert_eq!(run(&data, 1, 173), expected);
        data[64..96].fill(1);
        for (number, index, pass, fail) in [
            (42000, 0, 127, 128),
            (84000, 1, 131, 132),
            (65536, 31, 254, 255),
            (3277, 32, 238, 255),
            (3277 * 255, 32, 0, 17),
            (3277 * 256, 33, 238, 255),
            (1, 32, 0, 1),
            (1, 63, 1, 17),
        ] {
            let mut sample = data;
            if index == 32 {
                sample[33] = 1;
            }
            if index == 33 {
                sample[32] = 0;
            }

            sample[index] = pass;
            assert_eq!(run(&sample, number, 7).len(), 7, "pass {number} {index}");
            sample[index] = fail;
            assert!(run(&sample, number, 7).is_empty(), "fail {number} {index}");
        }
    }

    #[test]
    #[ignore = "requires OpenCL hardware"]
    fn all_hashes() {
        let devices = super::devices(0).unwrap();
        assert!(!devices.is_empty());
        for dev in devices {
            for (groups, local, units) in [(2, 32, 4), (3, 64, 3), (5, 7, 5)] {
                let mut d = super::Device::open(dev, groups, local, units).unwrap();
                d.verify(true).unwrap();
                diamonds(&mut d);
            }
        }
    }
}

use api::{submission_response, Query};
use base::types::TxProtocol;
use base64::{engine::general_purpose::STANDARD, Engine};
use field::{Address, Decode, DiamondNumber, Encode, Hash};
use mainnet::{
    production::{DiamondRound, HacdMint},
    MainnetNode, HACD_MINT,
};
use miner::{BlockMiner, BlockSolution, BlockWork, DiamondMiner, DiamondWork, WorkChange};
use node::{
    network::RelayOutcome,
    production::{Announcement, ProductionOutcome},
};
use protocol::mainnet::hacd::custom_message_present;
use serde_json::{json, Value};
use server::http::{Output, Routes};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use sys::{errf, Ret, ToHex};

fn enabled<T>(service: &Option<Arc<T>>) -> Ret<&Arc<T>> {
    service.as_ref().ok_or_else(|| errf!("miner not enabled"))
}

use server::http::retry as busy;

fn result<T>(value: Ret<T>, render: impl FnOnce(T) -> Ret<Output>) -> Ret<Output> {
    match value {
        Ok(v) => render(v),
        Err(e) if e.is("miner_bid_window") => Ok(Output::Json(
            json!({"ret":2,"status":"bid_window","retry":true,"err":e.to_string()}),
        )),
        Err(e)
            if e.is("miner_busy")
                || e.is("miner_stopped")
                || e.is("miner_bid_busy")
                || e.is("miner_bid_limit")
                || chain::codes::is_read_race(&e) =>
        {
            Ok(busy(e))
        }
        Err(e) if e.is("miner_stale_work") || e.is("miner_bid_stale") => Ok(Output::Json(
            json!({"ret":1,"status":"stale","refresh":true,"err":e.to_string()}),
        )),
        Err(e) => Err(e),
    }
}

fn wait(q: &Query) -> Ret<Duration> {
    Ok(Duration::from_secs(
        q.parse::<u64>("wait")?.unwrap_or(45).clamp(1, 300),
    ))
}

fn base64_encoding(q: &Query) -> Ret<bool> {
    match q.get("encoding").unwrap_or("hex") {
        "hex" => Ok(false),
        "base64" => Ok(true),
        _ => Err(errf!("expected hex or base64 encoding")),
    }
}

fn hash(raw: &str, base64: bool) -> Ret<Hash> {
    let data = if base64 {
        STANDARD
            .decode(raw)
            .map_err(|_| errf!("invalid base64 hash"))?
    } else {
        sys::bytes_from_hex(raw.as_bytes(), Hash::SIZE)?
    };
    let bytes: [u8; Hash::SIZE] = data
        .try_into()
        .map_err(|_| errf!("expected 32-byte hash"))?;
    Ok(Hash::from(bytes))
}

fn pending(q: &Query, work: BlockWork) -> Ret<Output> {
    let base64 = base64_encoding(q)?;
    let encode = |bytes: &[u8]| {
        if base64 {
            STANDARD.encode(bytes)
        } else {
            bytes.to_hex()
        }
    };
    let h = work.header;
    let coin = &work.coinbase;
    let mut v = json!({
        "height":h.height,
        "coinbase_nonce":encode(coin.miner_nonce.as_ref()),
        "block_intro":encode(&h.encode_intro()),
        "target_hash":encode(work.target.as_ref())
    });
    if q.include("detail") {
        v["version"] = json!(h.version);
        v["prev_hash"] = json!(encode(h.prev_hash.as_ref()));
        v["timestamp"] = json!(h.timestamp.value());
        v["tx_count"] = json!(work.transactions.len());
        v["reward_address"] = json!(coin.address.to_readable());
        v["reward"] = json!(coin.reward.to_unit_string(q.unit()?));
        v["difficulty"] = json!(h.difficulty);
    }
    let stuff = q.include("stuff");
    let transactions = q.include("transactions");
    if stuff || transactions {
        let body = encode(&coin.encode());
        if stuff {
            v["coinbase_body"] = json!(body);
            v["merkle_branch"] = json!(work
                .merkle_branch
                .iter()
                .map(|h| encode(h.as_ref()))
                .collect::<Vec<_>>());
        }
        if transactions {
            // The worker's body list includes the issued coinbase at index zero.
            let mut bodies = Vec::with_capacity(work.transactions.len() + 1);
            bodies.push(body);
            bodies.extend(work.transactions.iter().map(|t| encode(t.bytes().as_ref())));
            v["transaction_body_list"] = json!(bodies);
        }
    }
    Ok(Output::Json(v))
}

fn submit_block(miner: &BlockMiner, q: &Query) -> Ret<Output> {
    let solution = BlockSolution {
        height: q.parse("height")?.ok_or_else(|| errf!("missing height"))?,
        block_nonce: q
            .parse("block_nonce")?
            .ok_or_else(|| errf!("missing block_nonce"))?,
        coinbase_nonce: hash(q.required("coinbase_nonce")?, base64_encoding(q)?)?,
    };
    result(miner.submit(solution), |outcome| {
        use ProductionOutcome::*;
        let v = match outcome {
            Canonical {
                block,
                announcement,
                ..
            } => json!({
                "height":block.height,"hash":block.block_hash.as_ref().to_hex(),
                "status":"canonical","relay_queued":announcement==Announcement::Queued
            }),
            Busy => return Ok(busy("production temporarily unavailable")),
            Stale { current, .. } => {
                json!({"ret":1,"status":"stale","refresh":true,"height":current.parent.height,"err":"head changed"})
            }
            Deferred(d) => return Ok(api::deferred(d)),
            AlreadyKnown(block) => {
                json!({"ret":1,"status":"already_known","hash":block.block_hash.as_ref().to_hex(),"err":"block already known"})
            }
            SideBranch { block, .. } => {
                json!({"ret":1,"status":"side_branch","hash":block.block_hash.as_ref().to_hex(),"err":"block on side branch"})
            }
        };
        Ok(Output::Json(v))
    })
}

fn blocks(
    routes: &mut Routes,
    node: Arc<MainnetNode>,
    miner: Option<Arc<BlockMiner>>,
    gate: Option<api::SubmitGate>,
) -> impl Fn() -> usize + Send + Sync + 'static {
    let reader = node.node.reader().clone();
    let service = miner.clone();
    let launched = Instant::now();
    routes.register("/miner/pending", false, move |params, _| {
        let service = enabled(&service)?;
        if !cfg!(debug_assertions)
            && launched.elapsed() < Duration::from_secs(30)
            && node.transactions.pool().first(HACD_MINT)?.is_none()
        {
            return Ok(busy("miner warming up during the first 30 seconds"));
        }
        result(service.work(), |work| match work {
            Some(w) => pending(&Query(params), w),
            None => Ok(busy("block work temporarily unavailable")),
        })
    });
    let service = miner.clone();
    routes.submit("/submit/miner/success", true, move |params, _| {
        if let Some(check) = &gate {
            check()?
        }
        submit_block(enabled(&service)?, &Query(params))
    });
    routes.long_poll("/miner/notice", move |params| {
        let service = enabled(&miner)?.clone();
        let q = Query(params);
        let height = q.parse::<u64>("height")?.unwrap_or(0);
        let nonce = q
            .get("coinbase_nonce")
            .map(|n| hash(n, base64_encoding(&q)?))
            .transpose()?;
        let reader = reader.clone();
        Ok((wait(&q)?, move |expired: bool| {
            let refresh = match nonce {
                Some(n) => match service.wait_change(n, Duration::ZERO)? {
                    WorkChange::Changed => true,
                    WorkChange::Timeout => false,
                    WorkChange::Stopped => return Err(errf!("miner stopped")),
                },
                None => false,
            };
            let tip = reader.head()?;
            let changed = refresh || (height > 0 && tip.height >= height);
            if !changed && !expired {
                return Ok(None);
            }
            Ok(Some(Output::Json(json!({
                "height":tip.height, "hash":tip.block_hash.as_ref().to_hex(), "changed":changed
            }))))
        }))
    })
}

fn diamond_task(service: &DiamondMiner, work: DiamondWork) -> Value {
    json!({
        "bid_address":service.bid_address().to_readable(),
        "reward_address":work.reward.to_readable(),
        "number":work.round.number.uint(),
        "prev_hash":work.round.prev_hash.as_ref().to_hex(),
        "custom_message_required":custom_message_present(work.round.number)
    })
}

fn submit_diamond(service: &DiamondMiner, q: &Query, body: &[u8]) -> Ret<Output> {
    let data = api::wire(q, body)?;
    let (mint, used) = HacdMint::decode(&data)?;
    if used != data.len() {
        return Err(errf!("diamond mint action trailing bytes"));
    }
    let name = mint.d.diamond.to_readable();
    let number = mint.d.number.uint();
    let unit = q.unit()?;
    result(service.submit_mint(mint), |bid| {
        let v = json!({"tx_hash":bid.tx.hash().as_ref().to_hex(),"fee":bid.tx.tx().fee().to_unit_string(unit),
                     "name":name,"number":number});
        submission_response(
            v,
            bid.submission.stored,
            bid.relay == Some(RelayOutcome::Queued),
        )
    })
}

fn diamonds(
    routes: &mut Routes,
    node: &MainnetNode,
    miner: Option<Arc<DiamondMiner>>,
) -> impl Fn() -> usize + Send + Sync + 'static {
    let service = miner.clone();
    routes.register("/diamondminer/init", false, move |_, _| {
        let service = enabled(&service)?;
        result(service.work(), |work| {
            Ok(match work {
                Some(w) => Output::Json(diamond_task(service, w)),
                None => busy("diamond work temporarily unavailable"),
            })
        })
    });
    let service = miner.clone();
    routes.submit("/submit/diamondminer/success", true, move |params, body| {
        submit_diamond(enabled(&service)?, &Query(params), &body)
    });
    let reader = node.node.reader().clone();
    routes.long_poll("/diamondminer/notice", move |params| {
        let service = enabled(&miner)?.clone();
        let q = Query(params);
        let number = q
            .parse("number")?
            .and_then(DiamondNumber::from_checked)
            .filter(|n| n.uint() > 0)
            .ok_or_else(|| errf!("invalid diamond number"))?;
        let prev_hash = hash(q.required("prev_hash")?, false)?;
        let reward = q
            .get("reward_address")
            .map(Address::from_readable)
            .transpose()?
            .unwrap_or_else(|| service.reward());
        let work = DiamondWork {
            round: DiamondRound { number, prev_hash },
            reward,
        };
        let reader = reader.clone();
        let mut checked = None;
        Ok((wait(&q)?, move |expired: bool| {
            // A round can change only with the selected head, including a reorg.
            let tip = reader.head()?;
            if !expired && checked == Some(tip) {
                return Ok(None);
            }
            let Some(current) = service.work()? else {
                return Ok(expired.then(|| busy("diamond work temporarily unavailable")));
            };
            if !expired && current == work {
                checked = Some(tip);
                return Ok(None);
            }
            let mut v = diamond_task(&service, current);
            v["changed"] = json!(work != current);
            Ok(Some(Output::Json(v)))
        }))
    })
}

pub(super) fn register(
    routes: &mut Routes,
    node: Arc<MainnetNode>,
    block: Option<Arc<BlockMiner>>,
    diamond: Option<Arc<DiamondMiner>>,
    gate: Option<api::SubmitGate>,
) {
    let block_waiters = blocks(routes, node.clone(), block, gate);
    let diamond_waiters = diamonds(routes, &node, diamond);
    routes.register("/miner/pending_replay", false, move |_, _| {
        Ok(Output::Json(json!({
            "pending_replay":node.pending_replay_count(),
            "block_waiters":block_waiters(),
            "diamond_waiters":diamond_waiters(),
        })))
    });
}

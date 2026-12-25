use super::Head;
use api::Query;
use base::types::{BlockHeader, TxProtocol};
use chain::ChainReader;
use field::Decode;
use field::{Amount, UNIT_238};
use mainnet::{params, MainnetChain};
use protocol::{mainnet::state::MintStateRead, params::RewardTable};
use serde_json::{json, Value};
use server::http::{Output, Routes};
use std::collections::BTreeMap;
use sys::{errf, Ret, ToHex};

fn supply(head: &Head<'_>, state: MintStateRead<'_>, unit: &str) -> Ret<Output> {
    let table = head.params().get_shared::<RewardTable>()?;
    let mainnet::supply::Supply { base: b, mint: m, reward, burned, interest, circulation } =
        mainnet::supply::calculate(head.tip().height, &table, state)?;
    let hac = |n| Amount::coin_u128(n, UNIT_238).to_unit_string(unit);
    let created = m.dia_insc_push.uint();
    let destroyed = m.dia_insc_drop.uint();
    Ok(Output::Json(json!({
        "latest_height": head.tip().height,
        "current_circulation": hac(circulation),
        "block_reward": hac(reward),
        "burned_fee": hac(burned),
        "minted_diamond": m.minted_diamond.uint(),
        "burned_diamond_bid": hac(m.hacd_bid_burn_238.uint()),
        "channel_opening": m.opening_channel.uint(),
        "channel_deposit": hac(m.channel_deposit_238.uint()),
        "channel_deposit_sat": m.channel_deposit_sat.uint().to_string(),
        "channel_interest": hac(interest),
        "channel_open_total": m.channel_open_total.uint(),
        "channel_close_total": m.channel_close_total.uint(),
        "channel_closed_hac_volume": hac(m.channel_closed_hac_volume_238.uint()),
        "created_asset": m.created_asset.uint(),
        "burned_asset_issue": hac(m.asset_issue_burn_238.uint()),
        "burned_legacy_tx_extra9_fee": hac(b.tx_fee_burn90_238.uint()),
        "burned_ast_vm_gas": hac(b.ast_vm_gas_burn_238.uint()),
        "tx_fee_pay_total": hac(b.tx_fee_pay_total_238.uint()),
        "tx_fee_got_total": hac(b.tx_fee_got_total_238.uint()),
        "diamond_engraved": m.diamond_engraved.uint(),
        "burned_diamond_insc": hac(m.diamond_insc_burn_238.uint()),
        "diamond_inscription_created": created,
        "diamond_inscription_destroyed": destroyed,
        "diamond_inscription_live": created.saturating_sub(destroyed),
        "diamond_inscription_clean": m.dia_insc_clean.uint(),
        "diamond_inscription_edit": m.dia_insc_edit.uint(),
        "diamond_inscription_move": m.dia_insc_move.uint(),
        "diamond_inscription_live_diamond": m.dia_insc_live_diamond.uint(),
        "burned_contract_protocol_cost": hac(b.contract_protocol_cost_burn_238.uint()),
        "contract_deploy_count": b.contract_deploy_count.uint(),
        "contract_update_count": b.contract_update_count.uint(),
        "contract_charge_bytes_total": b.contract_charge_bytes_total.uint().to_string(),
        "burned_blackhole_hac": hac(b.blackhole_hac_burn_238.uint()),
        "blackhole_sat_burn": b.blackhole_sat_burn.uint().to_string(),
        "blackhole_asset_burn_count": b.blackhole_asset_burn_count.uint(),
        "blackhole_hacd_burn_count": b.blackhole_hacd_burn_count.uint(),
        "transferred_bitcoin": 0, "trsbtc_subsidy": 0
    })))
}

fn rate(hash: &[u8; 32]) -> f64 {
    let target = hash.iter().fold(0.0, |n, b| n * 256.0 + f64::from(*b));
    if target == 0.0 {
        return 0.0;
    }
    2f64.powi(256) / (target + 1.0) / params::EACH_BLOCK_TARGET_TIME as f64
}

fn display(rate: f64) -> Value {
    let mut n = rate;
    let mut prefix = "";
    for unit in ["K", "M", "G", "T", "P", "E", "Z", "Y", "B"] {
        if n < 1000.0 {
            break;
        }
        n /= 1000.0;
        prefix = unit;
    }
    json!({"rate":rate,"unit":"H/s","show":format!("{n:.2}{prefix}H/s")})
}

fn intro(head: &Head<'_>, height: u64) -> Ret<(BlockHeader, sys::Bytes)> {
    head.block_intro_at_height(height)?
        .ok_or_else(|| errf!("block {height} unavailable"))
}

fn series(head: &Head<'_>, heights: impl Iterator<Item = u64>, scale: f64) -> Ret<Vec<u128>> {
    let mut rates = Vec::new();
    for h in heights {
        let difficulty = intro(head, h)?.0.difficulty;
        rates.push(rate(&mainnet::difficulty_target(difficulty)) as u128);
    }
    let peak = rates.iter().copied().max().unwrap_or(0);
    if scale > 0.0 && peak > 0 {
        let divisor = peak as f64 / scale;
        for n in &mut rates {
            *n = (*n as f64 / divisor) as u128;
        }
    }
    Ok(rates)
}

fn hashrate(head: &Head<'_>, q: &Query) -> Ret<Output> {
    let height = head.tip().height;
    let (header, _) = intro(head, height)?;
    let mut target = mainnet::difficulty_target(header.difficulty);
    let expected = rate(&target);
    let mut realtime = expected;
    if height > 100 {
        let before = intro(head, height - 100)?.0.timestamp.value();
        let seconds = header.timestamp.value().saturating_sub(before) / 100;
        if seconds > 0 {
            realtime = expected * params::EACH_BLOCK_TARGET_TIME as f64 / seconds as f64;
        }
    }
    // Legacy display uses the inclusive upper bound for a zero-padded target.
    if target[31] == 0 && expected > 0.0 {
        for byte in target.iter_mut().rev() {
            let (n, borrow) = byte.overflowing_sub(1);
            *byte = n;
            if !borrow {
                break;
            }
        }
    }
    let mut v = json!({"height":height,"target":display(expected),"realtime":display(realtime)});
    v["target"]["hash"] = json!(target.to_hex());
    v["target"]["difficulty"] = json!(header.difficulty);
    if q.include("intervals") {
        let mut intervals = json!({});
        for (key, days) in [
            ("day", 1),
            ("week", 7),
            ("month", 30),
            ("quarter", 90),
            ("year", 365),
            ("all", 0),
        ] {
            let blocks = if days == 0 {
                height.saturating_sub(1)
            } else {
                days * params::DIFFICULTY_ADJUST_BLOCKS
            };
            if blocks == 0 || blocks >= height {
                continue;
            }
            let before = intro(head, height - blocks)?.0.timestamp.value();
            intervals[key] = json!(header.timestamp.value().saturating_sub(before) / blocks);
        }
        v["interval_seconds"] = intervals;
    }
    if let Some(days) = q.parse::<u64>("days")? {
        let days = days.max(1);
        if days > 500 || days > height {
            return Err(errf!("days exceeds 500 or chain height"));
        }
        let scale = q.parse::<f64>("scale")?.unwrap_or(0.0);
        if !scale.is_finite() || scale < 0.0 || scale > u64::MAX as f64 {
            return Err(errf!("invalid scale"));
        }
        let recent = (0..days)
            .rev()
            .map(|i| height.saturating_sub(i * params::DIFFICULTY_ADJUST_BLOCKS));
        let all = (1..=days).map(|i| i * (height / days));
        v["recent"] =
            serde_json::to_value(series(head, recent, scale)?).map_err(|e| errf!("{e}"))?;
        v["all"] = serde_json::to_value(series(head, all, scale)?).map_err(|e| errf!("{e}"))?;
    }
    Ok(Output::Json(v))
}

fn pools(head: &Head<'_>) -> Ret<Output> {
    let height = head.tip().height;
    let periods = [1, 7, 30].map(|d| d * (86_400 / params::EACH_BLOCK_TARGET_TIME));
    let mut counts = BTreeMap::new();
    for h in height.saturating_sub(periods[2] - 1).max(1)..=height {
        let (_, bytes) = intro(head, h)?;
        let (coin, _) = mainnet::CoinbaseTx::decode(bytes.as_ref())?;
        let address = coin.author().unwrap_or_else(|| coin.main()).to_readable();
        let name = coin
            .block_message()
            .map(|m| sys::left_readable_string(m.as_ref()))
            .unwrap_or_default();
        let count = counts.entry((name, address)).or_insert([0u64; 3]);
        for (i, window) in periods.iter().enumerate() {
            if height - h < *window {
                count[i] += 1;
            }
        }
    }
    let mut result = Vec::new();
    for (i, key) in ["1d", "7d", "30d"].iter().enumerate() {
        let mut ranks = counts.iter().filter(|(_, n)| n[i] > 0).collect::<Vec<_>>();
        ranks.sort_by(|a, b| b.1[i].cmp(&a.1[i]).then_with(|| a.0.cmp(b.0)));
        let list = ranks
            .into_iter()
            .take(7)
            .map(|((name, miner), n)| json!({"name":name,"miner":miner,"count":n[i]}))
            .collect::<Vec<_>>();
        result.push(
            json!({"key":key,"blocks":periods[i],"total":height.min(periods[i]),"list":list}),
        );
    }
    Ok(Output::Json(
        json!({"latest_height":height,"periods":result}),
    ))
}

pub(super) fn register(routes: &mut Routes, reader: ChainReader<MainnetChain>) {
    let r = reader.clone();
    routes.register("/supply", false, move |params, _| {
        let q = Query(params);
        r.read_canonical(|head, state| supply(head, MintStateRead::wrap(state), q.unit()?))
    });
    let r = reader.clone();
    routes.register("/hashrate", false, move |params, _| {
        r.read_canonical(|head, _| hashrate(head, &Query(params)))
    });
    routes.register("/block/pools", false, move |_, _| {
        reader.read_canonical(|head, _| pools(head))
    });
}

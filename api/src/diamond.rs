use super::block;
use api::Query;
use base::types::TxProtocol;
use chain::ChainReader;
use field::{diamond_visual_gene, DiamondName, DiamondNameListMax200, DiamondNumber, DiamondSmelt};
use mainnet::{production, MainnetChain, HACD_MINT};
use node::transactions::NodeTransactions;
use protocol::mainnet::state::MintStateRead;
use serde_json::{json, Value};
use server::http::{Output, Routes};
use std::sync::Arc;
use sys::{errf, Ret, ToHex};

fn number(n: u32) -> Ret<DiamondNumber> {
    DiamondNumber::from_checked(n)
        .filter(|_| n > 0)
        .ok_or_else(|| errf!("invalid diamond number"))
}

fn summary(name: &DiamondName, s: &DiamondSmelt, unit: &str) -> Value {
    json!({
        "name":name.to_readable(),"number":s.number.uint(),
        "bid_fee":s.bid_fee.to_unit_string(unit),"life_gene":s.life_gene.as_ref().to_hex()
    })
}

fn detail(q: &Query, state: MintStateRead<'_>) -> Ret<Output> {
    let unit = q.unit()?;
    let name = match (q.get("name"), q.parse("number")?) {
        (Some(name), None) => DiamondName::from_readable(name)?,
        (None, Some(n)) => state
            .diamond_name(number(n)?)?
            .ok_or_else(|| errf!("diamond not found"))?,
        _ => return Err(errf!("provide name or number")),
    };
    let d = state
        .diamond(&name)?
        .ok_or_else(|| errf!("diamond not found"))?;
    let s = state
        .diamond_smelt(&name)?
        .ok_or_else(|| errf!("diamond smelt not found"))?;
    let mut v = summary(&name, &s, unit);
    v["owner"] = json!(d.address.to_readable());
    v["status"] = json!(d.status.uint());
    v["prev_engraved_height"] = json!(d.prev_engraved_height.uint());
    v["miner"] = json!(s.miner_address.to_readable());
    v["born"] = json!({"height":s.born_height.uint(),"hash":s.born_hash.as_ref().to_hex()});
    v["prev_hash"] = json!(s.prev_hash.as_ref().to_hex());
    v["nonce"] = json!(s.nonce.as_ref().to_hex());
    v["average_bid_burn"] = json!(s.average_bid_burn.uint());
    v["visual_gene"] = json!(diamond_visual_gene(&name, &s.life_gene).as_ref().to_hex());
    v["inscriptions"] = Value::Array(
        d.inscripts
            .as_list()
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let mut row = super::inscription::inscription(item);
                row["index"] = json!(i);
                row
            })
            .collect(),
    );
    Ok(Output::Json(v))
}

fn list(q: &Query, state: MintStateRead<'_>) -> Ret<Output> {
    let unit = q.unit()?;
    let latest = state.latest_diamond()?.map_or(0, |s| s.number.uint());
    let mut rows = Vec::new();
    let mut add = |name: &DiamondName| -> Ret<()> {
        if state.diamond(name)?.is_some() {
            if let Some(smelt) = state.diamond_smelt(name)? {
                rows.push(summary(name, &smelt, unit));
            }
        }
        Ok(())
    };
    let mut next = None;
    if let Some(raw) = q.get("name") {
        for name in DiamondNameListMax200::from_readable(raw)?.as_list() {
            add(name)?;
        }
    } else {
        let descending = q.order_desc()?;
        let limit = q.limit(20)?.min(200);
        let start = q
            .parse::<u32>("cursor")?
            .unwrap_or(if descending { latest } else { 1 });
        let step = |n: u32, by| {
            if descending {
                n.saturating_sub(by)
            } else {
                n.saturating_add(by)
            }
        };
        let mut n = start;
        for _ in 0..limit {
            if !(1..=latest).contains(&n) {
                break;
            }
            if let Some(name) = state.diamond_name(number(n)?)? {
                add(&name)?;
            }
            n = step(n, 1);
        }
        next = (1..=latest).contains(&n).then_some(n);
    }
    Ok(Output::Json(
        json!({"latest_number":latest,"list":rows,"next_cursor":next}),
    ))
}

pub(super) fn register(
    routes: &mut Routes,
    reader: ChainReader<MainnetChain>,
    txs: Arc<NodeTransactions<MainnetChain>>,
) {
    let r = reader.clone();
    routes.register("/diamond", false, move |params, _| {
        r.read_canonical(|_, state| detail(&Query(params), MintStateRead::wrap(state)))
    });
    let r = reader.clone();
    routes.register("/diamond/list", false, move |params, _| {
        r.read_canonical(|_, state| list(&Query(params), MintStateRead::wrap(state)))
    });
    routes.register("/diamond/bidding", false, move |params, _| {
        let q = Query(params);
        let unit = q.unit()?;
        let limit = q.limit(20)?;
        let filter = q
            .parse::<u32>("number")?
            .filter(|n| *n != 0)
            .map(number)
            .transpose()?;
        let since = q.include("since");
        reader.read_canonical(|head, state| {
            let round = production::diamond_round(state)?;
            let n = round.number.uint();
            let minimum = production::minimum_diamond_bid(head.tip().height + 1, n)?;
            let candidates = txs
                .pool()
                .candidates(HACD_MINT, if filter.is_some() { usize::MAX } else { limit })?;
            let mut list = Vec::new();
            for tx in candidates {
                if list.len() == limit {
                    break;
                }
                let Some(mint) = production::diamond_mint(&tx) else {
                    continue;
                };
                let d = &mint.d;
                if filter.is_some_and(|number| number != d.number) {
                    continue;
                }
                list.push(json!({
                    "hash": tx.hash().as_ref().to_hex(),
                    "fee": tx.tx().fee().to_unit_string(unit),
                    "bidder": tx.tx().main().to_readable(),
                    "name": d.diamond.to_readable(),
                    "reward_address": d.address.to_readable(),
                    "number": d.number.uint()
                }));
            }
            let mut v = json!({
                "number": n, "prev_hash": round.prev_hash.as_ref().to_hex(),
                "minimum_bid": minimum.to_unit_string(unit), "list": list
            });
            if since {
                let h = MintStateRead::wrap(state)
                    .latest_diamond()?
                    .map_or(0, |s| s.born_height.uint());
                v["since"] = json!(block(head, h)?.block().header.timestamp.value());
            }
            Ok(Output::Json(v))
        })
    });
}

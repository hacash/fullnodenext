#![forbid(unsafe_code)]

mod channel;
mod diamond;
mod events;
mod inscription;
mod mining;
mod stats;
mod wallet;

use base::{corestate::CoreStateRead, types::TxProtocol};
use field::Amount;
use mainnet::{params, MainnetAction, MainnetChain, MainnetNode};
use node::{network::BlockAnnouncements, LocalChain};
use protocol::{calc_burn_amount_238, ProtocolParams, FEE_PRICING_UNIT};
use serde_json::json;
use server::http::Routes;
use std::sync::Arc;
use sys::{errf, Ret};

type Head<'a> = chain::ForkRead<'a, mainnet::Mainnet>;

fn block(head: &Head<'_>, height: u64) -> Ret<mainnet::BlockRef> {
    head.typed_block_at_height(height)?
        .ok_or_else(|| errf!("block {height} not found"))
}

pub use api::SubmitGate;

#[derive(Default)]
pub struct Services {
    pub blocks: Option<BlockAnnouncements<LocalChain<MainnetChain>>>,
    pub relay: Option<node::network::TxRelay<LocalChain<MainnetChain>>>,
    pub block_miner: Option<Arc<miner::BlockMiner>>,
    pub diamond_miner: Option<Arc<miner::DiamondMiner>>,
    pub submit_gate: Option<SubmitGate>,
    pub log_delete_auth_hash: Option<String>,
}

fn deploy(tx: &mainnet::TxRef) -> Option<field::Address> {
    tx.tx().actions().iter().find_map(|a| match a {
        MainnetAction::ContractDeploy(d) => {
            Some(vmwire::rt::ContractAddress::calculate(&tx.tx().main(), &d.nonce).to_addr())
        }
        _ => None,
    })
}

fn fee(routes: &mut Routes, node: Arc<MainnetNode>) {
    routes.register("/fee", false, move |params, _| {
        let q = api::Query(params);
        let avg = node.average_fee_purity()?;
        let unit = q.unit()?;
        let ty = q.parse::<u8>("tx_type")?.unwrap_or(2);
        if !matches!(ty, 2 | 3) {
            return Err(errf!("expected tx_type 2 or 3"));
        }
        let minimum = node.transactions.minimum_fee_purity();
        let quote_purity = avg.max(minimum);
        let mut v = json!({
            "purity":avg.to_string(),
            "minimum":minimum.to_string(),
            "quote_purity":quote_purity.to_string(),
            "purity_unit":FEE_PRICING_UNIT
        });
        let extra = q.flag("extra9")?;
        let quote = if let Some(bytes @ 1..) = q.parse::<u64>("consumption")? {
            let fee =
                (u128::from(quote_purity) * u128::from(bytes)).div_ceil(protocol::SETTLEMENT_SCALE);
            let mut amount = if fee == 0 {
                Amount::zhu(1)
            } else {
                Amount::coin_u128(fee, protocol::GAS_SETTLEMENT_UNIT)
            };
            // Only legacy transactions lose 90% of their envelope fee.
            if ty == 2 && extra {
                amount = amount.dist_mul(10)?;
            }
            v["feasible"] = json!(amount.to_unit_string(unit));
            Some((bytes, amount))
        } else {
            None
        };
        if let Some(gas) = q.parse::<i64>("gas_charged")? {
            if ty != 3 || gas < 0 {
                return Err(errf!("gas_charged requires type 3 and a nonnegative value"));
            }
            let (height, floor) = node.node.reader().read_canonical(|head, _| {
                let height = head.tip().height + 1;
                let params = head.params().get_shared::<ProtocolParams>()?;
                Ok((height, params.floor_fee_purity_at(height)))
            })?;
            // Gas already includes per-action multipliers.
            let burn = if gas == 0 || (quote.is_none() && quote_purity == 0 && floor == 0) {
                Amount::zero()
            } else {
                let (raw_fee, purity_size) = match quote {
                    Some((bytes, amount)) => (amount.to_unit_u128(FEE_PRICING_UNIT)?, bytes),
                    None => (u128::from(quote_purity), 1),
                };
                let floor_fee = u128::from(floor) * u128::from(purity_size);
                let purity_fee = i128::try_from(raw_fee.max(floor_fee))
                    .map_err(|_| errf!("tx gas price invalid"))?;
                calc_burn_amount_238(gas, purity_fee, i128::from(purity_size))?
            };
            v["gas_fee"] = json!(burn.to_unit_string(unit));
            v["gas_purity_floor"] = json!(floor.to_string());
            v["execution_height"] = json!(height);
        }
        Ok(server::http::Output::Json(v))
    });
}

pub fn routes(
    node: Arc<MainnetNode>,
    config: server::http::Config,
    services: Services,
    peers: impl Fn() -> usize + Send + Sync + 'static,
    peer_list: impl Fn() -> Vec<node::network::PeerInfo> + Send + Sync + 'static,
) -> Routes {
    let reader = node.node.reader().clone();
    let txs = node.transactions.clone();
    let mut routes = api::routes();
    let max = config.max_size;
    api::console::register(&mut routes, peer_list, "Hacash", include_str!("console.js"));
    api::status(
        &mut routes,
        node.node.clone(),
        params::EACH_BLOCK_TARGET_TIME,
        events::PROFILE,
        max,
        peers,
        api::contracts::status,
    );
    api::latest(&mut routes, reader.clone(), |state| {
        Ok(json!({
            "diamond_number":CoreStateRead::wrap(state).latest_diamond()?.map_or(0,|d|d.number.uint())
        }))
    });
    api::pool(&mut routes, txs.clone(), max);
    api::blocks::register(&mut routes, reader.clone(), max);
    api::accounts::register(&mut routes, reader.clone());
    api::transactions::register(
        &mut routes,
        reader.clone(),
        txs.clone(),
        deploy,
        max,
        events::PROFILE,
    );
    api::events::register(&mut routes, reader.clone(), events::PROFILE, max);
    let input = Arc::new(api::TxInput::new(
        node.node.codec(),
        node.node.max_tx_bytes(),
        wallet::validate,
    ));
    api::operations::register(
        &mut routes,
        node.node.clone(),
        txs.clone(),
        input.clone(),
        api::Wallet {
            relay: services.relay,
            local_keys: config.listen_ip.is_loopback(),
            build: wallet::build,
        },
        events::PROFILE,
        deploy,
    );
    api::contracts::register(
        &mut routes,
        reader.clone(),
        txs.trial_author(),
        api::contracts::CallConfig {
            debug_routes: config.debug_routes,
            call_fee: Amount::unit232(100_000_000_000),
            call_credit: Amount::unit232(10_000_000_000_000_000),
            main_call: |tx| {
                tx.tx().actions().iter().find_map(|a| match a {
                    MainnetAction::ContractMainCall(call) => {
                        Some(base::contract_vm::ContractMainCallLeg {
                            codeconf: call.codeconf.uint(),
                            codes: call.codes.as_ref().to_vec(),
                        })
                    }
                    _ => None,
                })
            },
        },
        input,
    );
    if config.listen_ip.is_loopback() {
        if let Some(auth) = services.log_delete_auth_hash {
            let node = node.node.clone();
            api::contracts::register_delete(&mut routes, auth, move |height| {
                node.delete_contract_logs(height)
            });
        }
    }
    api::submit_block(
        &mut routes,
        node.node.clone(),
        services.blocks,
        services.submit_gate.clone(),
    );
    fee(&mut routes, node.clone());
    mining::register(
        &mut routes,
        node,
        services.block_miner,
        services.diamond_miner,
        services.submit_gate,
    );
    stats::register(&mut routes, reader.clone());
    channel::register(&mut routes, reader.clone());
    diamond::register(&mut routes, reader.clone(), txs);
    inscription::register(&mut routes, reader, max);
    routes
}

use base::types::{TxBuilder, TxProtocol};
use field::{AddrOrList, AddrOrPtr, Address, Amount, DiamondNameListMax200, Encode, Uint5};
use mainnet::{MainnetAction, TxRef};
use protocol::transfer::*;
use sdk::{SdkAction, TxSpec};
use serde_json::{json, Value};
use sys::{errf, Account, Ret};

pub(super) fn validate(t: &TxRef) -> sys::Rerr {
    if t.tx().is_block_prelude() {
        return Err(errf!("coinbase is not a user transaction"));
    }
    sdk::check_sdk_tx_type(t.tx().ty())?;
    sdk::policy::check_action_tree(t.tx().actions(), |action| match action {
        MainnetAction::HacdInscPush(push) => Some(push),
        _ => None,
    })
}

fn string<'a>(v: &'a Value, k: &str) -> Ret<&'a str> {
    v[k].as_str().ok_or_else(|| errf!("missing or invalid {k}"))
}

fn number(v: &Value, k: &str, default: u64) -> Ret<u64> {
    match v.get(k) {
        None => Ok(default),
        Some(value) => value.as_u64().ok_or_else(|| errf!("invalid {k}")),
    }
}

fn integer(v: &Value, key: &str) -> Ret<u64> {
    v[key]
        .as_u64()
        .or_else(|| v[key].as_str()?.parse().ok())
        .ok_or_else(|| errf!("invalid {key}"))
}

fn transfer(v: &Value, spec: &mut TxSpec, from: Address) -> sys::Rerr {
    let to = AddrOrPtr::Addr(Address::from_readable(string(v, "to")?)?);
    let separate = from != spec.main;
    let from = AddrOrPtr::Addr(from);
    let sat = if v.get("satoshi").is_some() {
        integer(v, "satoshi")?
    } else {
        0
    };
    if let Some(item) = v.get("asset") {
        let amount = integer(item, "amount")?;
        if amount == 0 {
            return Err(errf!("asset amount must be positive"));
        }
        let asset = field::AssetAmt {
            serial: field::Fold64::from(integer(item, "serial")?)?,
            amount: field::Fold64::from(amount)?,
        }
        .checked()?;
        spec.actions.push(if separate {
            SdkAction::TransferAssetFromTo(TransferAssetFromTo { from, to, asset })
        } else {
            SdkAction::TransferAssetTo(TransferAssetTo { to, asset })
        });
    }
    if sat > 0 {
        let satoshi = sat.into();
        spec.actions.push(if separate {
            SdkAction::TransferSatFromTo(TransferSatFromTo { from, to, satoshi })
        } else {
            SdkAction::TransferSatTo(TransferSatTo { to, satoshi })
        });
    }
    if v.get("diamonds").is_some() {
        let diamonds = DiamondNameListMax200::from_readable(string(v, "diamonds")?)?;
        spec.actions.push(if separate {
            SdkAction::TransferHacdFromTo(TransferHacdFromTo { from, to, diamonds })
        } else if diamonds.length() == 1 {
            SdkAction::TransferHacdSingleTo(TransferHacdSingleTo {
                diamond: diamonds.as_list()[0],
                to,
            })
        } else {
            SdkAction::TransferHacdTo(TransferHacdTo { to, diamonds })
        });
    }
    if v.get("hacash").is_some() {
        let hacash = Amount::from(string(v, "hacash")?)?;
        if !hacash.is_positive() {
            return Err(errf!("hacash must be positive"));
        }
        spec.actions.push(if separate {
            SdkAction::TransferHacFromTo(TransferHacFromTo { from, to, hacash })
        } else {
            SdkAction::TransferHacTo(TransferHacTo { to, hacash })
        });
    }
    if spec.actions.is_empty() {
        return Err(errf!("missing transfer amount"));
    }
    Ok(())
}

fn signer(
    v: &Value,
    field: &str,
    key: &str,
    password: &str,
    signers: &mut Vec<Account>,
) -> Ret<Option<Address>> {
    let address = v
        .get(field)
        .map(|_| Address::from_readable(string(v, field)?))
        .transpose()?;
    let account = match (v.get(key), v.get(password)) {
        (None, None) => return Ok(address),
        (Some(Value::String(raw)), None) => {
            let bytes = sys::bytes_from_hex(raw.as_bytes(), 32)?;
            Account::create_by_secret_key_value(
                bytes.try_into().map_err(|_| errf!("invalid {key}"))?,
            )?
        }
        (None, Some(Value::String(raw))) if !raw.is_empty() => Account::create_by_password(raw)?,
        _ => return Err(errf!("provide {key} or {password}")),
    };
    let derived = Address::from(*account.address());
    if address.is_some_and(|addr| addr != derived) {
        return Err(errf!("{key} does not match {field}"));
    }
    signers.push(account);
    Ok(Some(derived))
}

pub(super) fn build(v: &Value, quick: bool, now: u64) -> Result<Vec<u8>, Value> {
    let invalid = |field: &str, e: sys::Error| {
        json!({
            "ret":1,
            "code":format!("create_transaction_invalid_{field}"),
            "stage":format!("parse_{field}"),
            "field":field,
            "err":e.to_string()
        })
    };
    if v.get("tx_type").is_some() {
        return Err(invalid(
            "type",
            errf!("use type for the transaction envelope"),
        ));
    }
    let mut signers = Vec::new();
    let main = signer(
        v,
        "main_address",
        "main_private_key",
        "main_password",
        &mut signers,
    )
    .and_then(|a| a.ok_or_else(|| errf!("missing main_address")))
    .map_err(|e| invalid("main_address", e))?;
    let fee = string(v, "fee")
        .and_then(Amount::from)
        .map_err(|e| invalid("fee", e))?;
    let ty = number(v, "type", 2).map_err(|e| invalid("type", e))?;
    if !matches!(ty, 2 | 3) {
        return Err(invalid("type", errf!("expected type 2 or 3")));
    }
    let timestamp = number(v, "timestamp", now).map_err(|e| invalid("timestamp", e))?;
    if timestamp > Uint5::MAX {
        return Err(invalid("timestamp", errf!("timestamp exceeds wire limit")));
    }
    let gas = number(v, "gas_max", 0).map_err(|e| invalid("gas_max", e))?;
    let max = if ty == 3 {
        hacash_params::TX_GAS_BUDGET_CAP_BYTE
    } else {
        0
    };
    if gas > max as u64 {
        let mut error = invalid("gas_max", errf!("gas_max exceeds {max}"));
        error["max"] = json!(max);
        return Err(error);
    }
    let mut spec = TxSpec::new(ty as u8, main, fee, timestamp, gas as u8, vec![]);
    if quick {
        let from = signer(v, "from", "from_private_key", "from_password", &mut signers)
            .map_err(|e| invalid("from", e))?
            .unwrap_or(main);
        transfer(v, &mut spec, from).map_err(|e| invalid("transfer", e))?;
    } else {
        let actions = v["actions"]
            .as_array()
            .ok_or_else(|| invalid("actions", errf!("expected actions array")))?;
        for (i, a) in actions.iter().enumerate() {
            let action = sdk::action_from_json(&a.to_string()).map_err(|e| {
                json!({
                    "ret":1,"code":"create_transaction_invalid_action","stage":"action_decode",
                    "action_index":i,"action_kind":a["kind"],"err":e.to_string()
                })
            })?;
            spec.actions.push(action);
        }
    }
    let mut tx = sdk::build_transaction(&spec).map_err(|e| invalid("actions", e))?;
    if let Some(value) = v.get("addresses") {
        let addresses = value
            .as_array()
            .ok_or_else(|| invalid("addresses", errf!("expected addresses array")))?
            .iter()
            .map(|s| Address::from_readable(s.as_str().unwrap_or_default()))
            .collect::<Ret<Vec<_>>>()
            .map_err(|e| invalid("addresses", e))?;
        if addresses.first() != Some(&main) {
            return Err(invalid(
                "addresses",
                errf!("first address must match main_address"),
            ));
        }
        if addresses.len() > 1 {
            let mut b = TxBuilder::from_transaction(tx);
            b.set_addrlist(AddrOrList::from_list(addresses).map_err(|e| invalid("addresses", e))?)
                .map_err(|e| invalid("addresses", e))?;
            tx = b.build();
        }
    }
    if !signers.is_empty() {
        tx = sdk::sign_transaction(&tx, &signers.iter().collect::<Vec<_>>())
            .map_err(|e| invalid("signature", e))?;
    }
    Ok(tx.encode())
}

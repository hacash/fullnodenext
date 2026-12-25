#[cfg(feature = "execute")]
use base::ledger::Ledger;
#[cfg(feature = "execute")]
use engine::bridge::{HostRowSet, RtHostRow};
#[cfg(feature = "execute")]
use base::hostbridge::ExtCallOut;
#[cfg(feature = "execute")]
use sys::{codes, errc, Ret};
use vmwire::{HostCatalog, HostRowDesc};

macro_rules! mainnet_host_rows {
    ($( $name:literal => ($family:expr, $id:expr, $ret:ident, $policy:ident) ),+ $(,)?) => {
        const ROW_SPECS: &[(&str, u16, vmwire::rt::ValueTy)] = &[
            $(( $name, (($family as u16) << 8) | ($id as u16), vmwire::rt::ValueTy::$ret )),+
        ];

        #[cfg(feature = "execute")]
        /// The `HostRowSet` rt table rows.
        const RT_ROWS: &[RtHostRow] = &[
            $(RtHostRow {
                name: $name,
                kind: (($family as u16) << 8) | ($id as u16),
                policy: hvm::hostbridge::ExtPolicy::$policy,
                ret: vmwire::rt::ValueTy::$ret,
            }),+
        ];
    };
}

mainnet_host_rows! {
    // Transfer ACTION hosts (old `register_action_def`, policy TopOnly, ret Nil).
    "TransferHacTo"        => (0x00, 1,  Nil, TopOnly),
    "TransferHacFrom"      => (0x00, 13, Nil, TopOnly),
    "TransferHacFromTo"    => (0x00, 14, Nil, TopOnly),
    "TransferSatTo"        => (0x00, 10, Nil, TopOnly),
    "TransferSatFrom"      => (0x00, 11, Nil, TopOnly),
    "TransferSatFromTo"    => (0x00, 12, Nil, TopOnly),
    "TransferAssetTo"      => (0x00, 17, Nil, TopOnly),
    "TransferAssetFrom"    => (0x00, 18, Nil, TopOnly),
    "TransferAssetFromTo"  => (0x00, 19, Nil, TopOnly),
    "TransferHacdSingleTo" => (0x00, 5,  Nil, TopOnly),
    "TransferHacdFromTo"   => (0x00, 6,  Nil, TopOnly),
    "TransferHacdTo"       => (0x00, 7,  Nil, TopOnly),
    "TransferHacdFrom"     => (0x00, 8,  Nil, TopOnly),
    "hacd_insc_edit"       => (0x00, 34, Nil, TopOnly),

    // ACTENV hosts (old `register_env_def`, policy Any).
    "EnvHeight"       => (0x07, 1, U64,     Any),
    "TxMainAddr"      => (0x07, 2, Address, Any),
    "BlockAuthorAddr" => (0x07, 3, Address, Any),
    "TxMessageNum"    => (0x07, 4, U8,      Any),
    "TxBlobNum"       => (0x07, 5, U8,      Any),

    // ACTVIEW hosts (old `register_view_def`, policy ViewOnly).
    "BalanceCoin"          => (0x06, 0x01, Bytes, ViewOnly),
    "BalanceAsset"         => (0x06, 0x02, U64,   ViewOnly),
    "BalanceFungible"      => (0x06, 0x03, U64,   ViewOnly),
    "AssetMeta"            => (0x06, 0x04, Bytes, ViewOnly),
    "BalanceTableCheck"    => (0x06, 0x05, Bool,  ViewOnly),
    "BalanceFungibleBatch" => (0x06, 0x06, Bytes, ViewOnly),
    "CheckSignature"       => (0x06, 0x09, Bool,  ViewOnly),
    "SigsetCount"          => (0x06, 0x0A, U8,    ViewOnly),
    "SigsetAtLeast"        => (0x06, 0x0B, Bool,  ViewOnly),
    "HacdInscNum"          => (0x06, 0x11, U8,    ViewOnly),
    "HacdInscGet"          => (0x06, 0x12, Bytes, ViewOnly),
    "HacdNameList"         => (0x06, 0x13, Bytes, ViewOnly),
    "HacdOwnerAddrs"       => (0x06, 0x14, Bytes, ViewOnly),
    "HacdSmelt"            => (0x06, 0x15, Bytes, ViewOnly),
    "HacdNumberBatch"      => (0x06, 0x16, Bytes, ViewOnly),
    "HacdVisualGeneBatch"  => (0x06, 0x17, Bytes, ViewOnly),
    "HacdLifeGeneBatch"    => (0x06, 0x18, Bytes, ViewOnly),
    "TxMessage"            => (0x06, 0x21, Bytes, ViewOnly),
    "TxMessageSingle"      => (0x06, 0x22, Bytes, ViewOnly),
    "TxBlob"               => (0x06, 0x23, Bytes, ViewOnly),
    "TxBlobSize"           => (0x06, 0x24, U16,   ViewOnly),
}

/// Assemble and seal the mainnet host catalog from the 40 mainnet rows.
pub(crate) fn host_catalog() -> HostCatalog {
    let mut builder = HostCatalog::builder();
    let mut expected = Vec::with_capacity(ROW_SPECS.len());
    for (name, kind, ret) in ROW_SPECS {
        builder
            .add(HostRowDesc::raw(*kind, name, *ret))
            .expect("mainnet host rows are unique");
        expected.push(*kind);
    }
    builder
        .seal_kinds(&expected)
        .expect("mainnet host catalog seals against its rows")
}

/// The leaf host-call table for mainnet (rt Ext-A rows only).
#[cfg(feature = "execute")]
#[derive(Clone, Copy, Debug, Default)]
pub struct MainnetHostRows;

#[cfg(feature = "execute")]
impl HostRowSet for MainnetHostRows {
    fn rt_rows(&self) -> &'static [RtHostRow] {
        RT_ROWS
    }

    fn rt_exec(
        &self,
        ctx: &mut dyn Ledger,
        _frame: &base::hostbridge::HostFrame,
        kind: u16,
        body: Vec<u8>,
    ) -> Ret<ExtCallOut> {
        if !RT_ROWS.iter().any(|r| r.kind == kind) {
            return Err(errc(
                codes::MISSING_REGISTRY_ENTRY,
                format!("host action row kind {kind:#06x} is not on the mainnet host table"),
            ));
        }
        let mut buf = Vec::with_capacity(2 + body.len());
        buf.extend_from_slice(&kind.to_be_bytes());
        buf.extend_from_slice(&body);
        let (action, used) = <crate::actions::MainnetAction as field::Decode>::decode(&buf)?;
        if used != buf.len() {
            return Err(errc(
                codes::INVALID_FORMAT,
                format!(
                    "action parse length mismatch: consumed {} but body length is {}",
                    used,
                    buf.len()
                ),
            ));
        }
        let out = action.execute_ledger(ctx)?;
        Ok(ExtCallOut {
            gas: out.gas,
            ret: out.ret,
            hooks: out.hooks,
        })
    }
}

#[cfg(all(test, feature = "execute"))]
mod tests {
    use super::*;

    #[test]
    fn mainnet_rt_rows_agree_with_the_sealed_catalog() {
        engine::bridge::EngineBridge::catalog_agrees_with(&host_catalog(), &MainnetHostRows)
            .unwrap();
    }
}

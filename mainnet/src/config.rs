use base::consensus::MintParams;
use base::params::ParamTable;
use base::tx_view::ProtocolRules;
use base::upgrade::UpgradeFlags;
use engine::EngineConfig;
use sys::Ret;
use vmwire::HostCatalog;

use crate::{genesis, host, params, BlockRef, Mainnet, X16rs};

impl EngineConfig for Mainnet {
    type Hasher = X16rs;

    fn host_catalog(&self) -> HostCatalog {
        host::host_catalog()
    }

    fn params(&self) -> ParamTable {
        params::param_table()
    }

    fn chain_id(&self) -> u32 {
        params::MAINNET_CHAIN_ID
    }

    fn mint_params(&self) -> MintParams {
        params::mint_params()
    }

    fn flags_at(&self, height: u64) -> UpgradeFlags {
        params::flags_at(height)
    }

    fn protocol_rules_at(&self, height: u64) -> ProtocolRules {
        params::protocol_rules_at(height)
    }

    fn genesis(&self) -> Ret<BlockRef> {
        genesis::genesis()
    }

    fn genesis_state_rows(&self) -> Ret<Vec<(Vec<u8>, Vec<u8>)>> {
        genesis::genesis_state_rows()
    }
}

#[cfg(feature = "execute")]
mod execution {
    use std::sync::Arc;

    use protocol::exec::{TxRuleContext, TxRules};

    use crate::{host::MainnetHostRows, vm::MainnetVm, Mainnet};

    impl engine::ExecutionConfig for Mainnet {
        type HostRows = MainnetHostRows;
        type Vm = MainnetVm;

        fn host_rows(&self) -> Arc<Self::HostRows> {
            Arc::new(MainnetHostRows)
        }

        fn tx_rules(&self) -> &dyn TxRules {
            &MainnetTxRules
        }
    }

    struct MainnetTxRules;

    impl TxRules for MainnetTxRules {
        fn allow_duplicate(&self, _: &TxRuleContext, hash: &field::Hash, seen_height: u64) -> bool {
            const HISTORICAL_DUPLICATE_TX: [u8; field::Hash::SIZE] = [
                0xf2, 0x2d, 0xeb, 0x27, 0xdd, 0x28, 0x93, 0x39, 0x7c, 0x2b, 0xc2, 0x03, 0xdd, 0xc9,
                0xbc, 0x90, 0x34, 0xe4, 0x55, 0xfe, 0x63, 0x0d, 0x8e, 0xe3, 0x10, 0xe8, 0xb5, 0xec,
                0xc6, 0xdc, 0x56, 0x28,
            ];
            seen_height == 63_448 && *hash == field::Hash::from(HISTORICAL_DUPLICATE_TX)
        }
    }
}

#[cfg(all(test, feature = "execute"))]
mod tests {
    use base::upgrade::UPGRADE_FITSH_OPCODES;
    use engine::ExecutionConfig;
    use field::Hash;
    use protocol::exec::TxRuleContext;

    use super::{EngineConfig, Mainnet};

    #[test]
    fn historical_duplicate_requires_the_recorded_hash_and_height() {
        let mainnet = Mainnet;
        let rules = mainnet.tx_rules();
        let context = TxRuleContext {
            chain_id: mainnet.chain_id(),
            block_hash: Hash::default(),
            height: 63_450,
            tx_index: Some(1),
        };
        let historical = [
            0xf2, 0x2d, 0xeb, 0x27, 0xdd, 0x28, 0x93, 0x39, 0x7c, 0x2b, 0xc2, 0x03, 0xdd, 0xc9,
            0xbc, 0x90, 0x34, 0xe4, 0x55, 0xfe, 0x63, 0x0d, 0x8e, 0xe3, 0x10, 0xe8, 0xb5, 0xec,
            0xc6, 0xdc, 0x56, 0x28,
        ];
        let hash = Hash::from(historical);
        let mut different = historical;
        different[31] ^= 1;

        assert!(rules.allow_duplicate(&context, &hash, 63_448));
        assert!(!rules.allow_duplicate(&context, &Hash::from(different), 63_448));
        assert!(!rules.allow_duplicate(&context, &hash, 63_447));
        assert!(!rules.allow_duplicate(&context, &hash, 63_449));
    }

    #[test]
    fn compatibility_switches_follow_mainnet_height_boundaries() {
        let mainnet = Mainnet;
        for (height, skip_balance_check) in [(199_999, true), (200_000, false)] {
            assert_eq!(
                mainnet.protocol_rules_at(height).skip_hac_self_transfer_balance_check,
                skip_balance_check,
                "HAC self-transfer balance check at height {height}"
            );
        }

        for (height, fitsh_enabled) in [
            (799_999, true),
            (800_000, false),
            (802_499, false),
            (802_500, true),
        ] {
            assert_eq!(
                mainnet.flags_at(height).has(UPGRADE_FITSH_OPCODES),
                fitsh_enabled,
                "Fitsh opcodes at height {height}"
            );
        }
    }
}

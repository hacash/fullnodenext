use base::consensus::MintParams;
use base::contract_vm::{ContractStorageFeeParams, VmFeePurityParams};
use base::params::ParamTable;
use base::tx_view::ProtocolRules;
use base::upgrade::{UpgradeFlags, UPGRADE_FITSH_OPCODES};
use protocol::mainnet::params::{
    MAINNET_ASSET_RULES, MAINNET_DIAMOND_MINT_RULES, MAINNET_INSCRIPTION_RULES,
    UPGRADE_DIAMOND_FORM,
};

pub const MAINNET_CHAIN_ID: u32 = 0;
pub const MAX_BLOCK_TXS: usize = 1000;
pub const MAX_BLOCK_SIZE: usize = 1024 * 1024;
pub const MAX_TX_SIZE: usize = hacash_params::MAX_TX_SIZE as usize;
pub const MINIMUM_FEE_PURITY: u64 = 6_024_000_000;
pub const EACH_BLOCK_TARGET_TIME: u64 = 300;
pub const DIFFICULTY_ADJUST_BLOCKS: u64 = 288;
pub const DIFFICULTY_GROUP_BLOCKS: u64 = 4;

pub const COMPUTE_LIMIT_BYTE: u8 = 72;
pub const RESOURCE_LIMIT_BYTE: u8 = 56;
pub const STORAGE_LIMIT_BYTE: u8 = 99;

pub const fn mint_params() -> MintParams {
    MintParams {
        max_block_txs: MAX_BLOCK_TXS,
        max_block_size: MAX_BLOCK_SIZE,
        max_tx_size: MAX_TX_SIZE,
        each_block_target_time: EACH_BLOCK_TARGET_TIME,
        difficulty_adjust_blocks: DIFFICULTY_ADJUST_BLOCKS,
        difficulty_group_blocks: DIFFICULTY_GROUP_BLOCKS,
    }
}

pub fn param_table() -> ParamTable {
    let mut table = ParamTable::new();
    table
        .put(hacash_params::protocol_params())
        .expect("unique protocol parameters");
    table
        .put(hacash_params::reward_table())
        .expect("unique reward table");
    table
        .put(MAINNET_INSCRIPTION_RULES)
        .expect("unique inscription rules");
    table
        .put(MAINNET_DIAMOND_MINT_RULES)
        .expect("unique diamond mint rules");
    table.put(MAINNET_ASSET_RULES).expect("unique asset rules");
    table
        .put(ContractStorageFeeParams {
            rule_version: 1,
            target_capacity_blocks: 1_000,
            curve_steps: 1_000,
            period_floor: 10,
            max_block_discount_bytes: MAX_TX_SIZE as u64,
            store_perm_periods_max: 10_000,
            supplement_schedule: vec![(0, 1_000)],
        })
        .expect("unique contract storage fee parameters");
    table
        .put(VmFeePurityParams {
            initial_floor: hacash_params::INITIAL_FEE_PURITY_FLOOR,
            reductions: Vec::new(),
        })
        .expect("unique VM fee purity parameters");
    table
}

pub fn flags_at(height: u64) -> UpgradeFlags {
    let mut flags = UpgradeFlags(hacash_params::DIAMOND_FORM_FLAG).with(UPGRADE_DIAMOND_FORM);
    let [from, until] = hacash_params::FITSH_OPCODES_DISABLED_WINDOW;
    if height < from || height >= until {
        flags = flags.with(UPGRADE_FITSH_OPCODES);
    }
    flags
}

pub fn protocol_rules_at(height: u64) -> ProtocolRules {
    ProtocolRules {
        skip_hac_self_transfer_balance_check: height
            < hacash_params::HAC_SELF_TRANSFER_BALANCE_CHECK_FROM,
        ..ProtocolRules::default()
    }
}

pub const MINIMUM_BID_AFTER: u32 = 107_000;

pub fn block_reward_number(height: u64) -> sys::Ret<u64> {
    hacash_params::reward_table().reward_at(height)
}

pub const GENESIS_HASH: [u8; 32] = [
    0x00, 0x00, 0x00, 0x07, 0x77, 0x90, 0xba, 0x2f, 0xcd, 0xea, 0xef, 0x4a, 0x42, 0x99, 0xd9, 0xb6,
    0x67, 0x13, 0x5b, 0xac, 0x57, 0x7c, 0xe2, 0x04, 0xde, 0xe8, 0x38, 0x8f, 0x1b, 0x97, 0xf7, 0xe6,
];

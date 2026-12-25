protocol::mainnet_actions! {
    enum: MainnetAction,
    exec_params: protocol::exec::exec_params,
    exec: { HacdMint = crate::hacd::execute_hacd_mint },
}

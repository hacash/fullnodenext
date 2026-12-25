use std::sync::Arc;

use base::params::ParamTable;
use hvm::gasextra::GasExtra;
use sys::Ret;
use vmwire::HostCatalog;

use crate::params::{COMPUTE_LIMIT_BYTE, RESOURCE_LIMIT_BYTE, STORAGE_LIMIT_BYTE};

pub struct MainnetVm;

impl engine::VmFactory for MainnetVm {
    fn build(
        table: &ParamTable,
        _catalog: Arc<HostCatalog>,
        bridge: Arc<dyn hvm::HostBridge>,
    ) -> Ret<Arc<dyn base::port::VmFactory>> {
        let proto = table.get_shared::<protocol::params::ProtocolParams>()?;
        let gas = GasExtra::new(
            0,
            proto.decode_gas_budget(COMPUTE_LIMIT_BYTE),
            proto.decode_gas_budget(RESOURCE_LIMIT_BYTE),
            proto.decode_gas_budget(STORAGE_LIMIT_BYTE),
        );
        let cap = hvm::rt::SpaceCap::new(0);
        let gas_table = hvm::rt::GasTable::new(0);
        Ok(Arc::new(hvm::legs::HvmFactory::new(cap, gas, gas_table, bridge)))
    }
}

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use app::shutdown::{ShutdownHandle, StopReason};
use app::{App, ServiceTask};
use chain::indexer::IndexService;
use miner::DiamondAutoBidder;
use sys::Ret;

use crate::display::{status_line, DisplayService};
use crate::{check_running, report_start, Fullnode};
use sys::display::{flush, write, Message};

impl Fullnode {
    /// Start all configured services and wait for readiness, outside the runtime.
    pub fn start(mut self) -> Ret<RunningFullnode> {
        let handle = self.app.handle();
        let mut services = RunningServices::default();
        let result = catch_unwind(AssertUnwindSafe(|| services.start(&mut self, &handle)));
        let ready = report_start(result, &handle).is_some();
        let running = RunningFullnode {
            handle,
            state: Some((self, services)),
        };
        if ready {
            return Ok(running);
        }
        running.shutdown()?;
        Err(sys::errc("host_start_cancelled", "startup cancelled"))
    }

    /// Start and wait for shutdown, outside the runtime.
    pub fn run(self) -> sys::Rerr {
        let handle = self.app.handle();
        match self.start() {
            Ok(running) => running.wait(),
            Err(error)
                if error.is("host_start_cancelled")
                    && matches!(handle.reason(), Some(StopReason::Requested)) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

/// Owns the running host and its services. Wait, shut down, and drop this
/// handle from outside the runtime where blocking is permitted.
pub struct RunningFullnode {
    handle: ShutdownHandle,
    state: Option<(Fullnode, RunningServices)>,
}

impl RunningFullnode {
    /// Obtain a handle for cooperative shutdown.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.handle.clone()
    }

    /// Block until shutdown is requested or a service fails, then join all services.
    pub fn wait(mut self) -> sys::Rerr {
        self.handle.wait();
        self.finish()
    }

    /// Request shutdown and join all services.
    pub fn shutdown(mut self) -> sys::Rerr {
        self.finish()
    }

    fn finish(&mut self) -> sys::Rerr {
        let Some((mut host, services)) = self.state.take() else {
            return Ok(());
        };
        let handle = &self.handle;
        handle.request_stop();
        host.stop_miners();
        services.stop(handle);
        while let Some(service) = host.services.pop_back() {
            drop(service);
        }
        services.join(&host.app, handle);
        let result = host.app.finish();
        let display_enabled = host.display.enable;
        drop(host);
        if display_enabled {
            status_line("ready=false phase=stopped");
        }
        result
    }
}

impl Drop for RunningFullnode {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[derive(Default)]
struct RunningServices {
    #[cfg(all(unix, any(feature = "leveldb", feature = "redb")))]
    snapshot: Option<db::online::SnapshotService>,
    index: Option<IndexService>,
    display: Option<DisplayService>,
    maintenance: Option<node::MaintenanceService>,
    network: Option<hacash_net::Service<mainnet::MainnetChain>>,
    auto_bid: Option<DiamondAutoBidder>,
    external: Vec<ServiceTask>,
    api: Option<ServiceTask>,
}

impl RunningServices {
    fn start(&mut self, host: &mut Fullnode, handle: &ShutdownHandle) -> sys::Rerr {
        check_running(handle)?;
        if host.display.enable {
            let mut message = Message::default();
            write!(message, "ready=false phase=node-ready storage={} txpool=true engine=true chain=true node=true indexer=false p2p=false", host.storage);
            flush!(
                message,
                " block_miner_available={} diamond_miner_available={} auto_bid_running=false",
                host.block_miner.is_some(),
                host.diamond_miner.is_some()
            );
        }

        let node = &host.node;
        let runtime = host.app.runtime();
        if let Some(prepared) = host.index.take() {
            let failure = handle.clone();
            let index = prepared.start(move |error| failure.report_failure("indexer", error))?;
            if !self
                .index
                .insert(index)
                .wait_ready(|| handle.is_stopping())?
            {
                check_running(handle)?;
                return Err(sys::errf!("indexer stopped before becoming ready"));
            }
        }
        check_running(handle)?;
        if host.display.enable {
            self.display = Some(DisplayService::start(node, &host.display)?);
        }
        check_running(handle)?;
        self.maintenance = node.node.start_maintenance()?;
        check_running(handle)?;
        #[cfg(all(unix, any(feature = "leveldb", feature = "redb")))]
        if let Some(dir) = &host.snapshot_dir {
            let reader = node.node.reader().clone();
            match db::online::SnapshotService::start(dir, move |socket, stop| {
                let stable = reader.stable_blocks()?;
                db::online::send(
                    socket,
                    stop,
                    stable.snapshot(),
                    &mainnet::supply::audit_keys().each_ref().map(Vec::as_slice),
                )
            }) {
                Ok(service) => self.snapshot = Some(service),
                Err(e) => sys::notice!("[Snapshot] online audit unavailable: {e}"),
            }
        }
        let peers = host.network.as_ref().map(|net| net.peer_count());
        let peer_list = host.network.as_ref().map(|net| net.peer_list());
        if let Some(network) = host.network.take() {
            self.network = Some(runtime.block_on(network.start())?);
        }
        loop {
            check_running(handle)?;
            let Some(service) = host.services.pop_front() else {
                break;
            };
            self.external
                .push(host.app.start_service("service", service)?);
        }
        if let Some(bidder) = &host.auto_bidder {
            let failure = handle.clone();
            self.auto_bid =
                Some(bidder.start(move |error| failure.report_failure("diamond bidder", error))?);
        }
        check_running(handle)?;
        let config = host.server;
        if config.enable && config.listen_port != 0 {
            let services = fullnode_api::Services {
                blocks: self.network.as_ref().map(|n| n.block_announcements()),
                relay: self.network.as_ref().map(|n| n.tx_relay()),
                block_miner: host.block_miner(),
                diamond_miner: host.diamond_miner(),
                submit_gate: submit_gate(std::mem::take(&mut host.submit_gates)),
                log_delete_auth_hash: host.log_delete_auth_hash.take(),
            };
            let mut routes = fullnode_api::routes(
                node.clone(),
                config,
                services,
                move || peers.as_ref().map_or(0, |count| count()),
                move || peer_list.as_ref().map_or_else(Vec::new, |list| list()),
            );
            for extend in host.api_extensions.drain(..) {
                extend(&mut routes);
            }
            self.api = Some(host.app.start_service("API", move |stop| {
                routes.serve(config, 2 * (mainnet::params::MAX_BLOCK_SIZE + 100), stop)
            })?);
        }
        self.ready(host, handle)
    }

    fn ready(&self, host: &Fullnode, handle: &ShutdownHandle) -> sys::Rerr {
        let status = host.node.node.status()?;
        let sync = status.sync;
        let production_allowed = status.production_allowed;
        let storage = host.storage;
        let active = self.network.is_some();
        let phase = if active { "p2p-ready" } else { "offline-ready" };
        let listener = self
            .network
            .as_ref()
            .and_then(|network| network.local_addr());
        let outbound = self
            .network
            .as_ref()
            .is_some_and(|network| network.has_outbound());
        // This is the final readiness check; RunningFullnode handles subsequent stops.
        check_running(handle)?;
        if host.display.enable {
            let mut message = Message::default();
            write!(message,"ready=true phase={phase} sync_status={sync:?} production_allowed={production_allowed} storage={storage} txpool=true engine=true chain=true node=true");
            let listener = listener
                .map(|address| address.to_string())
                .unwrap_or_else(|| "disabled".into());
            write!(message," p2p={active} listener={listener} outbound={outbound} indexer={} api={} service={}",self.index.is_some(),self.api.is_some(),!self.external.is_empty());
            flush!(
                message,
                " block_miner_available={} diamond_miner_available={} auto_bid_running={}",
                host.block_miner.is_some(),
                host.diamond_miner.is_some(),
                self.auto_bid.is_some()
            );
        }
        Ok(())
    }

    fn stop(&self, handle: &ShutdownHandle) {
        if failed(handle) {
            if let Some(index) = &self.index {
                index.stop();
            }
        }
        if let Some(auto_bid) = &self.auto_bid {
            auto_bid.stop();
        }
        if let Some(network) = &self.network {
            network.stop();
        }
        if let Some(maintenance) = &self.maintenance {
            maintenance.stop();
        }
    }

    fn join(self, app: &App, handle: &ShutdownHandle) {
        #[cfg(all(unix, any(feature = "leveldb", feature = "redb")))]
        drop(self.snapshot);
        let runtime = app.runtime();
        if let Some(task) = self.api {
            report_cleanup(handle, "API shutdown", runtime.block_on(task.join()));
        }
        for task in self.external.into_iter().rev() {
            report_cleanup(handle, "service shutdown", runtime.block_on(task.join()));
        }
        if let Some(auto_bid) = self.auto_bid {
            report_cleanup(handle, "diamond bidder", auto_bid.join());
        }
        if let Some(network) = self.network {
            report_cleanup(handle, "p2p shutdown", runtime.block_on(network.shutdown()));
        }
        if let Some(maintenance) = self.maintenance {
            report_cleanup(handle, "node maintenance shutdown", maintenance.join());
        }
        if let Some(display) = self.display {
            report_cleanup(handle, "block display shutdown", display.join());
        }
        handle.wait_for_work();
        if let Some(index) = self.index {
            let result = if failed(handle) {
                index.join()
            } else {
                index.drain_and_join()
            };
            report_cleanup(handle, "indexer shutdown", result);
        }
    }
}

fn failed(handle: &ShutdownHandle) -> bool {
    matches!(handle.reason(), Some(StopReason::BackgroundFailure { .. }))
}

fn report_cleanup(handle: &ShutdownHandle, component: &'static str, result: sys::Rerr) {
    if let Err(error) = result {
        if !failed(handle) {
            handle.report_failure(component, error);
        }
    }
}

fn submit_gate(gates: Vec<fullnode_api::SubmitGate>) -> Option<fullnode_api::SubmitGate> {
    if gates.is_empty() {
        return None;
    }
    Some(Arc::new(move || {
        for gate in &gates {
            gate()?;
        }
        Ok(())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn offline() -> Fullnode {
        let mut settings = crate::FullnodeSettings::memory();
        settings.p2p.enable = false;
        settings.server.enable = false;
        crate::FullnodeConfig::new(settings).unwrap().open().unwrap()
    }

    #[test]
    fn starts_all_services_in_registration_order_and_joins_on_shutdown() {
        let mut host = offline();
        let starts = Arc::new(Mutex::new(Vec::new()));
        let finishes = Arc::new(Mutex::new(Vec::new()));
        for id in 1..=3 {
            let starts = starts.clone();
            let finishes = finishes.clone();
            host = host.with_service(move |stop| {
                starts.lock().unwrap().push(id);
                let hold = stop.try_hold().unwrap();
                Ok(async move {
                    stop.cancelled().await;
                    finishes.lock().unwrap().push(id);
                    drop(hold);
                    Ok(())
                })
            });
        }

        let running = host.start().unwrap();
        assert_eq!(*starts.lock().unwrap(), [1, 2, 3]);
        running.shutdown().unwrap();
        let mut finishes = finishes.lock().unwrap();
        finishes.sort_unstable();
        assert_eq!(*finishes, [1, 2, 3]);
    }

    #[test]
    fn later_startup_failure_cancels_and_joins_earlier_service() {
        struct Pending {
            shutdown: ShutdownHandle,
            released: Arc<Mutex<Vec<u8>>>,
            id: u8,
        }
        impl Drop for Pending {
            fn drop(&mut self) {
                assert!(self.shutdown.is_stopping());
                self.released.lock().unwrap().push(self.id);
            }
        }

        let joined = Arc::new(Mutex::new(false));
        let earlier = joined.clone();
        let released = Arc::new(Mutex::new(Vec::new()));
        let mut host = offline()
            .with_service(move |stop| {
                let hold = stop.try_hold().unwrap();
                Ok(async move {
                    stop.cancelled().await;
                    *earlier.lock().unwrap() = true;
                    drop(hold);
                    Err(sys::errc("cleanup_error", "earlier service cleanup"))
                })
            })
            .with_service(|_| {
                Err::<std::future::Ready<sys::Rerr>, _>(sys::errc(
                    "startup_error",
                    "later service preparation",
                ))
            });
        for id in 1..=2 {
            let pending = Pending {
                shutdown: host.shutdown_handle(),
                released: released.clone(),
                id,
            };
            host = host.with_service(move |_| -> Ret<std::future::Ready<sys::Rerr>> {
                drop(pending);
                panic!("later service must not start");
            });
        }

        let error = host.start().err().expect("startup should fail");
        assert!(error.is("startup_error"));
        assert!(*joined.lock().unwrap());
        assert_eq!(*released.lock().unwrap(), [2, 1]);
    }

    #[test]
    fn block_submit_gates_run_in_registration_order_and_short_circuit() {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let mut host = offline();
        for id in 1..=3 {
            let observed = observed.clone();
            host = host.with_block_submit_gate(move || {
                observed.lock().unwrap().push(id);
                if id == 2 {
                    return Err(sys::errc("denied", "second policy"));
                }
                Ok(())
            });
        }
        let gate = submit_gate(std::mem::take(&mut host.submit_gates)).unwrap();
        assert!(gate().unwrap_err().is("denied"));
        assert_eq!(*observed.lock().unwrap(), [1, 2]);
    }
}

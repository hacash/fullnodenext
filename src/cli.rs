use std::num::NonZeroU64;
use std::path::Path;
use std::process::ExitCode;

use app::cli::{Args, Mode};
use app::config::{Config, ConfigNames, StorageConfig};
use db::Backend;
use engine::receipts::{self, ReceiptConfig};
use field::{Address, Amount, Fixed16};
use sys::ini::Ini;
use sys::Ret;

use crate::{
    BidSettings, ChainSettings, DisplayConfig, Fullnode, FullnodeConfig, FullnodeSettings,
    MiningConfig, StoragePlan,
};

fn version(name: &str, backend: &str) -> String {
    format!(
        "{name} v{} build={} state_db=v{} backend={backend}",
        env!("CARGO_PKG_VERSION"),
        env!("HACASH_BUILD_TIME"),
        mainnet::STATE_DB_VERSION
    )
}

fn usage(name: &str) -> String {
    format!("Usage: {name} [--config PATH | PATH] [--data-dir PATH] [--memory]\n\
       {name} [--config PATH | PATH] [--data-dir PATH] --check-config\n\
       {name} [--config PATH | PATH] [--data-dir PATH] --print-config\n\n\
  -h, --help       Show help\n\
  -V, --version    Show version\n\n\
Configuration checks cover storage, chain, transaction pool, P2P, API and mining settings. Run restores the mainnet Chain and starts the Node, P2P service and configured mining services.")
}

struct IniPresentation {
    message: String,
    receipt_enable: bool,
    receipt_config: ReceiptConfig,
}

fn storage_plan(
    memory: bool,
    config: &StorageConfig,
    default_backend: Backend,
    receipts: Option<ReceiptConfig>,
) -> Ret<StoragePlan> {
    let requested: Option<Backend> = config.backend.as_deref().map(str::parse).transpose()?;
    if memory {
        if let Some(backend) = requested {
            backend.require_available()?;
        }
        return Ok(StoragePlan::Memory { receipts });
    }
    Ok(StoragePlan::Persistent {
        data_dir: config.data_dir.clone(),
        backend: requested.unwrap_or(default_backend),
        small_machine: config.small_machine,
        sync: config.sync,
        receipts,
    })
}

fn configure<T>(
    args: &Args,
    default_file: &str,
    default_backend: Backend,
    parse: impl FnOnce(&mut Ini<'_>, bool) -> Ret<T>,
) -> Ret<(FullnodeConfig, Config, T, IniPresentation)> {
    let names = ConfigNames {
        file: Path::new(default_file),
        data_dir_env: "HACASH_DATA_DIR",
        small_machine_env: "HACASH_DB_SMALL_MACHINE",
        sync_env: "HACASH_DB_SYNC",
    };
    let (source, ((mut settings, presentation), extra)) =
        Config::load_with(args, names, |ini, warnings| {
            let settings = parse_settings(ini, warnings)?;
            let extra = parse(ini, args.memory)?;
            Ok((settings, extra))
        })?;
    settings.runtime = source.runtime;
    settings.storage = storage_plan(
        args.memory,
        &source.storage,
        default_backend,
        presentation
            .receipt_enable
            .then_some(presentation.receipt_config),
    )?;
    let host = FullnodeConfig::validate(settings, args.mode == Mode::Run).map_err(|mut error| {
        if error.is("database_data_dir_required") {
            error.msg.push_str(". Set --data-dir PATH, HACASH_DATA_DIR, or [database].data_dir, or use --memory.");
        }
        error
    })?;
    Ok((host, source, extra, presentation))
}

pub fn launch<T>(
    name: &'static str,
    default_file: &'static str,
    default_backend: Backend,
    parse: impl FnOnce(&mut sys::ini::Ini<'_>, bool) -> Ret<T>,
    print: impl FnOnce(&T),
    assemble: impl FnOnce(FullnodeConfig, T) -> Ret<Fullnode>,
) -> ExitCode {
    let args = match Args::parse(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{name}: {error} (see --help)");
            return ExitCode::from(2);
        }
    };
    match args.mode {
        Mode::Help => {
            println!("{}", usage(name));
            return ExitCode::SUCCESS;
        }
        Mode::Version => {
            println!("{}", version(name, default_backend.as_str()));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let result = (|| -> sys::Rerr {
        let (host, source, extra, presentation) =
            configure(&args, default_file, default_backend, parse)?;
        for warning in source.warnings() {
            eprintln!("warning: {warning}");
        }
        match args.mode {
            Mode::Check => {
                println!("Configuration valid for supported settings. Other values are unchecked. Storage: {}", host.storage.name());
                Ok(())
            }
            Mode::Print => {
                print_config(&host, &source, &presentation);
                print(&extra);
                Ok(())
            }
            Mode::Run => {
                if host.display.enable {
                    sys::display::line(&version(name, host.storage.name()));
                }
                drop(source);
                drop(presentation);
                match assemble(host, extra) {
                    Ok(opened) => opened.run(),
                    Err(error) if error.is("host_start_cancelled") => Ok(()),
                    Err(error) => Err(error),
                }
            }
            _ => unreachable!(),
        }
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{name}: {error}");
            ExitCode::FAILURE
        }
    }
}

fn print_config(host: &FullnodeConfig, config: &Config, presentation: &IniPresentation) {
    let plan = &host.storage;
    let p2p = host.p2p.config();
    let quoted_message = ini_quote_value(&presentation.message);
    let capacities = host
        .pool_groups
        .iter()
        .map(|group| {
            let capacity = if group.max_transactions == usize::MAX {
                0
            } else {
                group.max_transactions
            };
            capacity.to_string()
        })
        .collect::<Vec<_>>()
        .join(", ");
    println!(
                "# Effective storage: {}\n{}\n\n[txpool]\n# Normal and HACD capacities (0 means unlimited).\nmaxs = {}\nmin_fee_purity = {}\n\n[chain]\nheight_max = {}\nunstable_block = {}\nfast_sync = {}\nside_tree_capacity = {}\n\n[display]\nenable = {}\nrecent_blocks = {}\naverage_fee_purity = {}\nshow_miner_name = {}",
                plan.name(),
                config.supported(plan.backend()),
                capacities,
                host.minimum_fee_purity,
                host.chain.options.height_max.unwrap_or(0),
                host.chain.unstable_block,
                p2p.fast_sync,
                host.chain.options.side_tree_capacity,
                host.display.enable,
                host.chain.options.recent_blocks,
                host.chain.options.average_fee_purity,
                host.display.show_miner_name,
            );
    let server = host.server;
    println!(
        "\n[server]\nenable = {}\nlisten_ip = {}\nlisten_port = {}\nmax_size = {}\ndebug_routes = {}",
        server.enable, server.listen_ip, server.listen_port, server.max_size, server.debug_routes
    );
    let receipt = presentation.receipt_config;
    println!(
        "\n[receipt]\nenable = {}\nopen_height = {}\nkeep_blocks = {}",
        presentation.receipt_enable, receipt.open_height, receipt.keep_blocks,
    );
    for (name, bit, _) in RECEIPT_FLAGS {
        println!("{name} = {}", receipt.features & bit != 0);
    }
    host.mining.print(&quoted_message);
    println!(
        "\n# Effective P2P download window = {}",
        p2p.effective_sync_window()
    );
    println!("\n[p2p]\nenable = {}\nlisten_ip = {}\nlisten_port = {}\nblock_queue_cap = {}\nsync_window = {}\nsync_max_blocks = {}\nsync_max_bytes = {}\nboot_nodes = {}\nnode_name = {}\nfind_nodes = {}\naccept_nodes = {}\nuse_stable_nodes = {}\nbackbone_peers = {}\noffshoot_peers = {}", p2p.enable, p2p.listen_ip, p2p.listen_port, p2p.block_queue_cap, p2p.sync_window, p2p.sync_max_blocks, p2p.sync_max_bytes, if p2p.boot_nodes.is_empty() { "\"\"".into() } else { p2p.boot_nodes.join(", ") }, ini_quote_value(&p2p.node_name), p2p.find_nodes, p2p.accept_nodes, p2p.use_stable_nodes, p2p.backbone_peers, p2p.offshoot_peers);
    println!("max_ancestor_num = {}", p2p.max_ancestor_num);
}

fn ini_quote_value(value: &str) -> String {
    // INI preserves literal backslashes and does not decode Rust escapes.
    for quote in ['"', '\''] {
        let quoted = format!("{quote}{value}{quote}");
        let line = format!("value = {quoted}");
        if sys::ini::Ini::parse(&line)
            .is_ok_and(|mut ini| ini.take("default").take("value") == Some(value))
        {
            return quoted;
        }
    }
    // A value that required bare syntax was already accepted by the parser.
    value.to_owned()
}

impl MiningConfig {
    fn parse(ini: &mut Ini<'_>) -> Ret<(Self, String)> {
        let mut section = ini.take("miner");
        let enable = section.flag("enable", false)?;
        let reward = section.take("reward");
        let message = section.take("message").unwrap_or_default();
        let refresh = section.take("refresh_after_secs");
        let block = if enable {
            let address = reward.ok_or_else(|| section.invalid("reward"))?;
            let reward = Address::from_readable(address).map_err(|_| section.invalid("reward"))?;
            let mut bytes = [b' '; 16];
            let len = bytes.len().min(message.len());
            bytes[..len].copy_from_slice(&message.as_bytes()[..len]);
            let refresh = refresh
                .map(str::parse::<u64>)
                .transpose()
                .map_err(|_| section.invalid("refresh_after_secs"))?
                .unwrap_or(0);
            let mut config = miner::BlockMinerConfig::new(reward, Fixed16::from(bytes))?;
            config.refresh_after = NonZeroU64::new(refresh);
            Some(config)
        } else {
            None
        };
        section.finish()?;

        let mut section = ini.take("diamond_miner");
        let diamond = section.flag("enable", false)?;
        let auto_bid = section.flag("auto_bid", diamond)?;
        let reward = section.take("reward");
        let password = section.take("bid_password");
        let minimum = section.take("bid_min");
        let maximum = section.take("bid_max");
        let step = section.take("bid_step");
        let bid = if diamond || auto_bid {
            let address = reward.ok_or_else(|| section.invalid("reward"))?;
            let reward = Address::from_readable(address).map_err(|_| section.invalid("reward"))?;
            let password = password
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| section.invalid("bid_password"))?;
            let amount = |key, value: Option<&str>| {
                value
                    .map(Amount::from)
                    .transpose()
                    .map_err(|_| section.invalid(key))
            };
            let minimum = amount("bid_min", minimum)?;
            let maximum = amount("bid_max", maximum)?;
            let step = amount("bid_step", step)?;
            let account =
                sys::Account::create_by(password).map_err(|_| section.invalid("bid_password"))?;
            let config = miner::BidConfig::new(reward, minimum, maximum, step)?;
            Some(BidSettings {
                config,
                account,
                diamond,
                auto_bid,
            })
        } else {
            None
        };
        section.finish()?;
        Ok((Self { block, bid }, message.to_owned()))
    }

    fn print(&self, message: &str) {
        println!("\n[miner]\nenable = {}", self.block.is_some());
        if let Some(block) = &self.block {
            println!(
                "reward = {}\nmessage = {}\nrefresh_after_secs = {}",
                block.reward().to_readable(),
                message,
                block.refresh_after.map_or(0, NonZeroU64::get),
            );
        }
        println!(
            "\n[diamond_miner]\nenable = {}\nauto_bid = {}",
            self.bid.as_ref().is_some_and(|bid| bid.diamond),
            self.bid.as_ref().is_some_and(|bid| bid.auto_bid),
        );
        if let Some(bid) = &self.bid {
            println!(
                "reward = {}\n# bid_password omitted\nbid_min = {}\nbid_max = {}\nbid_step = {}",
                bid.config.reward().to_readable(),
                bid.config.minimum().to_fin_string(),
                bid.config.maximum().to_fin_string(),
                bid.config.step().to_fin_string(),
            );
        }
    }
}

fn parse_settings(
    ini: &mut Ini<'_>,
    warnings: &mut Vec<String>,
) -> Ret<(FullnodeSettings, IniPresentation)> {
    let mut settings = FullnodeSettings::memory();
    let mut chain = ini.take("chain");
    let unstable_block = chain.value("unstable_block", settings.chain.unstable_block)?;
    let fast_sync = chain.flag("fast_sync", settings.p2p.fast_sync)?;
    let side_tree_capacity = chain.value("side_tree_capacity", settings.chain.options.side_tree_capacity)?;
    if fast_sync {
        warnings.push("[chain].fast_sync trusts the peer-supplied historical block hash sequence; historical consensus validation may be skipped".into());
    }
    let height_max = chain.value("height_max", 0u64)?;
    chain.finish()?;

    let mut display = ini.take("display");
    let enable_display = display.flag("enable", true)?;
    let recent_blocks = display.flag("recent_blocks", settings.chain.options.recent_blocks)?;
    let average_fee_purity = display.flag("average_fee_purity", settings.chain.options.average_fee_purity)?;
    let show_miner_name = display.flag("show_miner_name", settings.display.show_miner_name)?;
    display.finish()?;

    let mut vm = ini.take("vm");
    let vm_log_enable = vm.flag("log_enable", false)?;
    let vm_log_open_height = vm.value("log_open_height", 0u64)?;
    settings.log_delete_auth_hash = vm.take("log_delete_auth_hash").map(str::to_owned);
    vm.finish()?;
    let (receipt_enable, receipt_config) = parse_receipt(ini, vm_log_enable, vm_log_open_height)?;
    let mut mint = ini.take("mint");
    if mint.value("chain_id", 0u32)? != 0 || !mint.flag("diamond_form", true)? {
        return Err(sys::errf!(
            "mainnet requires chain_id=0 and diamond_form=true"
        ));
    }
    mint.finish()?;
    let (mining, message) = MiningConfig::parse(ini)?;
    let mut section = ini.take("txpool");
    for (index, value) in section.list("maxs").enumerate() {
        let capacity = value
            .parse::<usize>()
            .map_err(|_| section.invalid("maxs"))?;
        match index {
            0 => settings.pool.normal = Some(capacity),
            1 => settings.pool.diamond = Some(capacity),
            2 => warnings
                .push("[txpool].maxs entries after the two mainnet groups are ignored".into()),
            _ => {}
        }
    }
    settings.minimum_fee_purity = section.value("min_fee_purity", settings.minimum_fee_purity)?;
    if settings.minimum_fee_purity < 1_000_000 {
        warnings
            .push("[txpool].min_fee_purity uses u232 per byte. Verify legacy u238 values".into());
    }
    section.finish()?;

    let mut section = ini.take("server");
    let server = &mut settings.server;
    server.enable = section.flag("enable", server.enable)?;
    server.listen_ip = section.value("listen_ip", server.listen_ip)?;
    server.listen_port = section.value("listen_port", server.listen_port)?;
    server.max_size = section.value("max_size", server.max_size)?;
    server.debug_routes = section.flag("debug_routes", false)?;
    section.finish()?;

    let mut section = ini.take("p2p");
    let mut p2p = settings.p2p;
    p2p.fast_sync = fast_sync;
    p2p.enable = section.flag("enable", p2p.enable)?;
    p2p.listen_ip = section.value("listen_ip", p2p.listen_ip)?;
    p2p.listen_port = section.value("listen_port", p2p.listen_port)?;
    p2p.block_queue_cap = section.value("block_queue_cap", p2p.block_queue_cap)?;
    p2p.max_ancestor_num = section.value("max_ancestor_num", p2p.max_ancestor_num)?;
    let boot_nodes = section.take("boot_nodes");
    p2p.sync_window = section.value("sync_window", p2p.sync_window)?;
    p2p.sync_max_blocks = section.value("sync_max_blocks", p2p.sync_max_blocks)?;
    p2p.sync_max_bytes = section.value("sync_max_bytes", p2p.sync_max_bytes)?;
    p2p.node_name = section.take("node_name").unwrap_or_default().into();
    p2p.find_nodes = section.flag("find_nodes", p2p.find_nodes)?;
    if let Some(boot_nodes) = boot_nodes {
        p2p.boot_nodes = boot_nodes
            .split(',')
            .map(str::trim)
            .filter(|node| !node.is_empty())
            .map(str::to_owned)
            .collect();
    } else if !p2p.find_nodes {
        p2p.boot_nodes.clear();
    }
    p2p.accept_nodes = section.flag("accept_nodes", p2p.accept_nodes)?;
    p2p.use_stable_nodes = section.flag("use_stable_nodes", p2p.use_stable_nodes)?;
    p2p.backbone_peers = section.value("backbone_peers", p2p.backbone_peers)?;
    p2p.offshoot_peers = section.value("offshoot_peers", p2p.offshoot_peers)?;
    section.finish()?;
    settings.chain = ChainSettings {
        unstable_block,
        options: chain::ChainOptions {
            height_max: (height_max != 0).then_some(height_max),
            side_tree_capacity,
            recent_blocks,
            average_fee_purity,
        },
    };
    settings.p2p = p2p;
    settings.mining = mining;
    settings.display = DisplayConfig {
        enable: enable_display,
        show_miner_name,
    };
    Ok((
        settings,
        IniPresentation {
            message,
            receipt_enable,
            receipt_config,
        },
    ))
}

const RECEIPT_FLAGS: [(&str, u64, bool); 14] = [
    ("gas", receipts::GAS, true),
    ("ast", receipts::AST, true),
    ("maincall_return", receipts::MAINCALL_RETURN, true),
    ("transfer", receipts::TRANSFER, true),
    ("contract_log", receipts::CONTRACT_LOG, true),
    ("tex", receipts::TEX, true),
    ("fee", receipts::FEE, false),
    ("gas_fee", receipts::GAS_FEE, false),
    ("reward", receipts::REWARD, false),
    ("burn", receipts::BURN, false),
    ("diamond_mint", mainnet::receipt::DIAMOND_MINT, false),
    ("inscription", mainnet::receipt::INSCRIPTION, false),
    ("channel", mainnet::receipt::CHANNEL, false),
    ("asset_create", mainnet::receipt::ASSET_CREATE, false),
];

fn parse_receipt(
    ini: &mut Ini<'_>,
    legacy_enable: bool,
    legacy_open: u64,
) -> Ret<(bool, ReceiptConfig)> {
    let mut section = ini.take("receipt");
    let mut present = false;
    let mut flag = |key: &str, default: bool| -> Ret<bool> {
        let value = section.take(key);
        present |= value.is_some();
        match value {
            Some("true" | "1") => Ok(true),
            Some("false" | "0") => Ok(false),
            Some(_) => Err(section.invalid(key)),
            None => Ok(default),
        }
    };
    let enable = flag("enable", false)?;
    let mut features = 0;
    for (name, bit, default) in RECEIPT_FLAGS {
        if flag(name, default)? {
            features |= bit;
        }
    }
    let open = section.take("open_height");
    let keep = section.take("keep_blocks");
    present |= open.is_some() || keep.is_some();
    let open_height = open
        .map(str::parse)
        .transpose()
        .map_err(|_| section.invalid("open_height"))?
        .unwrap_or(0);
    let keep_blocks = keep
        .map(str::parse)
        .transpose()
        .map_err(|_| section.invalid("keep_blocks"))?
        .unwrap_or(0);
    section.finish()?;
    if !present && legacy_enable {
        return Ok((
            true,
            ReceiptConfig {
                open_height: legacy_open,
                keep_blocks: 0,
                features: receipts::CONTRACT_LOG,
            },
        ));
    }
    Ok((
        enable,
        ReceiptConfig {
            open_height,
            keep_blocks,
            features,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_and_display_are_the_only_sources_for_their_settings() {
        let mut ini = Ini::parse("[engine]\nunstable_block=99\nfast_sync=true\nrecent_blocks=false\n[chain]\nunstable_block=7\nfast_sync=false\n[display]\nrecent_blocks=true\n").unwrap();
        let mut warnings = Vec::new();
        let (settings, _) = parse_settings(&mut ini, &mut warnings).unwrap();
        assert_eq!(settings.chain.unstable_block, 7);
        assert!(!settings.p2p.fast_sync);
        assert!(settings.chain.options.recent_blocks);
        ini.warn_unused(&mut warnings);
        assert!(warnings.iter().any(|w| w.contains("[engine]")));
    }
}

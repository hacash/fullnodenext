#![deny(unsafe_code)]

#[cfg(feature = "opencl")]
mod gpu;
mod scan;
mod submit;
mod work;
use scan::Job;

use anyhow::{bail, ensure, Result};
use reqwest::Client;
use serde_json::Value;
use std::{
    sync::{atomic::Ordering::Relaxed, Arc, Mutex},
    time::{Duration, Instant},
};
use sys::ini::Ini;
use tokio::{
    task::JoinSet,
    time::{self, sleep},
};
use work::{Solution, Work};

const HTTP_TIMEOUT_MARGIN_SECS: u64 = 10;

#[derive(Clone, Copy)]
pub enum Miner {
    Block,
    Diamond,
}

enum Device {
    Cpu(usize),
    #[cfg(feature = "opencl")]
    Gpu(Box<worker_opencl::Device>),
}

struct Worker {
    client: Client,
    url: String,
    miner: Miner,
    wait: u64,
    limit: u128,
    outbox: submit::Outbox,
}

impl Worker {
    async fn open(miner: Miner, text: &str) -> Result<(Arc<Self>, Vec<Arc<Mutex<Device>>>)> {
        let mut ini = Ini::parse(text)?;
        let mut conf = ini.take("default");
        let addr = conf
            .take("connect")
            .unwrap_or("127.0.0.1:8082")
            .trim_end_matches('/');
        let addr = addr.strip_prefix("http://").unwrap_or(addr);
        ensure!(
            !addr.is_empty() && !addr.contains("://"),
            "expected HTTP host:port"
        );
        let url = format!("http://{addr}");
        reqwest::Url::parse(&url)?;
        let wait = conf.value("notice_wait", 45u64)?.clamp(1, 300);
        let limit = match miner {
            Miner::Block => conf.value("nonce_max", 1u128 << 32)?.min(1u128 << 32),
            Miner::Diamond => 1u128 << 64,
        };
        ensure!(limit > 0, "nonce_max must be positive");
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        let worker = Arc::new(Self {
            client,
            outbox: submit::Outbox::open(
                conf.take("pending_dir").unwrap_or("worker-pending"),
                &url,
                match miner {
                    Miner::Block => "pow",
                    Miner::Diamond => "diamond",
                },
            )?,
            url,
            miner,
            wait,
            limit,
        });
        worker.recover()?;
        let mut gpu = ini.take("gpu");
        let devices: Vec<Device> = if gpu.flag("use_opencl", false)? {
            #[cfg(not(feature = "opencl"))]
            bail!("build with --features opencl to use GPU");
            #[cfg(feature = "opencl")]
            gpu::open(gpu).await?
        } else {
            let count = conf.value("supervene", 2usize)?;
            let chunk = conf.value("nonce_chunk", 4096usize)?;
            ensure!(
                (1..=512).contains(&count) && chunk > 0,
                "invalid supervene or nonce_chunk"
            );
            (0..count).map(|_| Device::Cpu(chunk.min(4096))).collect()
        };
        Ok((
            worker,
            devices
                .into_iter()
                .map(|d| Arc::new(Mutex::new(d)))
                .collect(),
        ))
    }

    async fn get(&self, path: &str, wait: u64) -> Result<Value> {
        let v: Value = self
            .client
            .get(format!("{}{path}", self.url))
            .timeout(Duration::from_secs(wait + HTTP_TIMEOUT_MARGIN_SECS))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(v["ret"] == 0, "{v}");
        Ok(v)
    }

    async fn changed(&self, path: &str) {
        let grace = Duration::from_secs(self.wait + HTTP_TIMEOUT_MARGIN_SECS);
        let mut deadline = time::Instant::now() + grace;
        while let Ok(result) = time::timeout_at(deadline, self.get(path, self.wait)).await {
            match result {
                Ok(v) if v["changed"] == true => return,
                Ok(v) if v["changed"] == false => {
                    deadline = time::Instant::now() + grace;
                    continue;
                }
                Ok(v) => sys::notice!("invalid notice {v}"),
                Err(e) => sys::notice!("notice: {e:#}"),
            }
            let next_attempt = time::Instant::now() + Duration::from_secs(1);
            time::sleep_until(next_attempt.min(deadline)).await;
            if time::Instant::now() >= deadline {
                return;
            }
        }
    }

    async fn cycle(self: &Arc<Self>, devices: &[Arc<Mutex<Device>>]) -> Result<()> {
        let path = match self.miner {
            Miner::Block => "/miner/pending",
            Miner::Diamond => "/diamondminer/init",
        };
        let work = Work::parse(self.miner, &self.get(path, 0).await?)?;
        sys::display::line(&format!("mining {}", work.label()));
        let path = work.notice(self.wait);
        let job = Arc::new(Job::new(work, devices.len()));
        struct Cancel(Arc<Job>);
        impl Drop for Cancel {
            fn drop(&mut self) {
                self.0.stop.store(true, Relaxed)
            }
        }
        let _guard = Cancel(job.clone());
        let mut tasks = JoinSet::new();
        for (id, device) in devices.iter().enumerate() {
            let device = Arc::clone(device);
            let (j, w) = (job.clone(), self.clone());
            tasks.spawn_blocking(move || j.scan(w, id, &mut device.lock().unwrap()));
        }
        let notice = self.changed(&path);
        tokio::pin!(notice);
        let begin = Instant::now();
        let mut report = tokio::time::interval(Duration::from_secs(10));
        report.tick().await;
        let mut changed = false;
        let mut ack = None;
        while !tasks.is_empty() {
            tokio::select! {
                result=tasks.join_next()=>if let Some(rx)=result.unwrap()?{ack=Some(rx)},
                _=&mut notice,if !changed=>{changed=true;job.stop.store(true,Relaxed);},
                _=report.tick()=>job.report(begin.elapsed(),self.limit)
            }
        }
        job.report(begin.elapsed(), self.limit);
        if !changed {
            if let Some(rx) = ack {
                tokio::select! {_=&mut notice=>{},_ = rx=>{}}
            }
        }
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn run(miner: Miner) -> Result<()> {
    let file = match miner {
        Miner::Block => "poworker.config.ini",
        Miner::Diamond => "diaworker.config.ini",
    };
    let name = match miner {
        Miner::Block => "poworker",
        Miner::Diamond => "diaworker",
    };
    let version = format!(
        "{name} v{} build={} opencl={}",
        env!("CARGO_PKG_VERSION"),
        env!("HACASH_BUILD_TIME"),
        cfg!(feature = "opencl")
    );
    let args: Vec<_> = std::env::args().skip(1).collect();
    let text = match args.as_slice() {
        [] => {
            let path = std::env::current_exe()?.with_file_name(file);
            if path.try_exists()? {
                std::fs::read_to_string(path)?
            } else {
                String::new()
            }
        }
        [flag, path] if flag == "--config" || flag == "-c" => std::fs::read_to_string(path)?,
        [flag] if flag == "--version" || flag == "-V" => {
            println!("{version}");
            return Ok(());
        }
        [flag] if flag == "--help" => {
            println!("--config {file}   [default] connect, supervene, nonce_chunk, nonce_max, notice_wait, pending_dir   [gpu] use_opencl, platform_id, device_ids, work_groups, local_size, unit_size");
            return Ok(());
        }
        _ => bail!("expected --config {file}"),
    };
    sys::display::line(&version);
    let (worker, devices) = Worker::open(miner, &text).await?;
    let run = async {
        loop {
            if let Err(e) = worker.cycle(&devices).await {
                sys::notice!("{e:#}");
                sleep(Duration::from_secs(2)).await;
            }
        }
    };
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let terminate = async {
        #[cfg(unix)]
        term.recv().await;
        #[cfg(not(unix))]
        std::future::pending::<()>().await;
    };
    tokio::select! {
        _ = run => {},
        _ = terminate => {},
        r = tokio::signal::ctrl_c() => r?,
    }
    Ok(())
}

//! Linux observations. Only the daemon sampler writes cordons; readers never refresh them.
use crate::{Engine, Error, Result, error::io_at};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};
use tomte_core::{ids::BootId, shift::BootInstant};

pub const MAX_AGE_MS: u64 = 15_000;
pub(crate) const COOLDOWN_MS: u64 = 60_000;
#[derive(Debug, Clone, serde::Serialize)]
pub struct Metrics {
    pub zone_millicelsius: BTreeMap<u32, i64>,
    pub load_one: f64,
    pub available_ram_bytes: u64,
    pub available_disk_bytes: u64,
}
impl Metrics {
    pub(crate) fn hazards(&self, disk_floor: u64) -> impl Iterator<Item = (String, bool)> {
        self.zone_millicelsius
            .iter()
            .map(|(id, t)| (format!("thermal:{id}"), *t >= 85_000))
            .chain([
                ("ram".into(), self.available_ram_bytes < 512 * 1024 * 1024),
                ("disk".into(), self.available_disk_bytes < disk_floor),
            ])
    }
}
pub trait Reader {
    fn now(&self) -> Result<BootInstant>;
    fn metrics(&self, state: &Path) -> Result<Metrics>;
}
pub struct LinuxReader {
    pub proc_root: PathBuf,
    pub thermal_root: PathBuf,
}
impl Default for LinuxReader {
    fn default() -> Self {
        Self {
            proc_root: "/proc".into(),
            thermal_root: "/sys/class/thermal".into(),
        }
    }
}
fn invalid(field: &str) -> Error {
    Error::Invalid(format!("missing or malformed host {field}"))
}
fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(io_at(path))
}
/// CLOCK_BOOTTIME is in the collector's boot, including after writer queue delays.
fn boot_now(boot_id: BootId) -> Result<BootInstant> {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    let elapsed_ms = u64::try_from(t.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1000))
        .and_then(|ms| ms.checked_add(u64::try_from(t.tv_nsec).ok()? / 1_000_000))
        .ok_or_else(|| invalid("boot clock"))?;
    Ok(BootInstant {
        boot_id,
        elapsed_ms,
    })
}
impl Reader for LinuxReader {
    fn now(&self) -> Result<BootInstant> {
        let id = read(&self.proc_root.join("sys/kernel/random/boot_id"))?;
        if !crate::quiescence::valid_boot_id(id.trim()) {
            return Err(invalid("boot identity"));
        }
        let boot_id = BootId::new(id.trim())?;
        boot_now(boot_id)
    }
    fn metrics(&self, state: &Path) -> Result<Metrics> {
        let mut zone_millicelsius = BTreeMap::new();
        match fs::read_dir(&self.thermal_root) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(io_at(&self.thermal_root))?;
                    if entry
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(b"thermal_zone")
                    {
                        let temp = read(&entry.path().join("temp"))?
                            .trim()
                            .parse::<i64>()
                            .map_err(|_| invalid("temperature"))?;
                        let id = entry
                            .file_name()
                            .to_str()
                            .and_then(|s| s.strip_prefix("thermal_zone"))
                            .and_then(|s| s.parse::<u32>().ok())
                            .ok_or_else(|| invalid("thermal zone ID"))?;
                        zone_millicelsius.insert(id, temp);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_at(&self.thermal_root)(e)),
        }
        let load_one = read(&self.proc_root.join("loadavg"))?
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.)
            .ok_or_else(|| invalid("load"))?;
        let mem = read(&self.proc_root.join("meminfo"))?;
        let available_ram_bytes = mem
            .lines()
            .find_map(|l| l.strip_prefix("MemAvailable:"))
            .and_then(|v| {
                let mut fields = v.split_whitespace();
                let kb = fields.next()?.parse::<u64>().ok()?;
                (fields.next() == Some("kB") && fields.next().is_none())
                    .then_some(kb)?
                    .checked_mul(1024)
            })
            .ok_or_else(|| invalid("MemAvailable"))?;
        Ok(Metrics {
            zone_millicelsius,
            load_one,
            available_ram_bytes,
            available_disk_bytes: crate::recorder::free_bytes(state)?.min(
                crate::recorder::free_bytes(&state.join(crate::supervisor::LAUNCHES_DIR))?,
            ),
        })
    }
}
#[derive(Debug, Serialize)]
#[serde(tag = "state")]
pub enum SampleStatus<'a> {
    Unknown,
    Healthy(Observation<'a>),
    Unhealthy(Observation<'a>),
}
#[derive(Debug, Serialize)]
pub struct Observation<'a> {
    boot_id: &'a str,
    elapsed_ms: u64,
    sample_seq: u64,
    age_ms: u64,
    metrics: &'a Metrics,
}
#[derive(Debug)]
pub(crate) struct Checkpoint {
    pub accepted: BootInstant,
    pub seq: u64,
}
#[derive(Debug)]
pub(crate) struct Monitor {
    last: Option<(BootInstant, Metrics)>,
    high_water: Option<Checkpoint>,
}
impl Monitor {
    pub(crate) fn restore(store: &crate::store::Store) -> Result<Self> {
        Ok(Self {
            last: None,
            high_water: store.host_checkpoint()?,
        })
    }
}
pub struct Reading {
    at: BootInstant,
    metrics: Result<Metrics>,
}
impl Reading {
    pub fn collect(reader: &impl Reader, state: &Path) -> Result<Self> {
        Ok(Self {
            at: reader.now()?,
            metrics: reader.metrics(state),
        })
    }
}
impl Engine {
    pub fn accept_reading(
        &mut self,
        reading: Result<Reading>,
        clock: impl FnOnce(BootId) -> Result<BootInstant>,
    ) -> Result<()> {
        self.monitor.last = None;
        let Reading { at, metrics } = reading?;
        let now = clock(at.boot_id.clone())?;
        let fresh = age(&now, &at).is_some_and(|a| a <= MAX_AGE_MS)
            && self.monitor.high_water.as_ref().is_none_or(|last| {
                last.accepted.boot_id != at.boot_id || at.elapsed_ms >= last.accepted.elapsed_ms
            });
        let seq = self
            .monitor
            .high_water
            .as_ref()
            .map_or(0, |c| c.seq)
            .checked_add(1)
            .ok_or_else(|| invalid("sample sequence"))?
            .max(at.elapsed_ms);
        self.store.update_cordons(
            &now,
            metrics
                .as_ref()
                .ok()
                .filter(|_| fresh)
                .map(|m| m.hazards(self.config.storage.free_floor_bytes).collect()),
            &at,
            seq,
        )?;
        if fresh {
            self.monitor.last = Some((at, metrics?));
            self.monitor.high_water = Some(Checkpoint { accepted: now, seq });
        }
        Ok(())
    }
    pub fn host_sample(&self, now: Option<&BootInstant>) -> SampleStatus<'_> {
        let (Some((at, m)), Some(checkpoint)) = (&self.monitor.last, &self.monitor.high_water)
        else {
            return SampleStatus::Unknown;
        };
        let Some(age_ms) = now
            .filter(|n| age(n, &checkpoint.accepted).is_some())
            .and_then(|n| age(n, at))
            .filter(|age| *age <= MAX_AGE_MS)
        else {
            return SampleStatus::Unknown;
        };
        let observation = Observation {
            boot_id: at.boot_id.as_str(),
            elapsed_ms: at.elapsed_ms,
            sample_seq: checkpoint.seq,
            age_ms,
            metrics: m,
        };
        if m.hazards(self.config.storage.free_floor_bytes)
            .any(|(_, bad)| bad)
        {
            SampleStatus::Unhealthy(observation)
        } else {
            SampleStatus::Healthy(observation)
        }
    }
}
/// Dropping the serving scope interrupts the interval and waits for any in-flight read.
pub(crate) struct Sampler {
    stop: std::sync::mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Sampler {
    pub(crate) fn start(
        writer: crate::gitbroker::WriterLog,
        mut collect: impl FnMut() -> Result<Reading> + Send + 'static,
    ) -> Self {
        let (stop, shutdown) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            loop {
                let observation = collect();
                match writer.ask(move |engine| Ok(engine.accept_reading(observation, boot_now))) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => crate::daemon::log(&format!("host telemetry: {e}")),
                    Err(_) => break,
                }
                if shutdown.recv_timeout(std::time::Duration::from_secs(5))
                    != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    break;
                }
            }
        });
        Self {
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Sampler {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn age(now: &BootInstant, at: &BootInstant) -> Option<u64> {
    (now.boot_id == at.boot_id)
        .then(|| now.elapsed_ms.checked_sub(at.elapsed_ms))
        .flatten()
}

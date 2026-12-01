//! Linux observations. Only the daemon sampler writes cordons; readers never refresh them.
use crate::{Engine, Error, Result, error::io_at};
use serde::Serialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tomte_core::{ids::BootId, shift::BootInstant};

pub const MAX_AGE_MS: u64 = 15_000;
pub(crate) const COOLDOWN_MS: u64 = 60_000;
#[derive(Debug, Clone, serde::Serialize)]
pub struct Metrics {
    pub max_millicelsius: Option<i64>,
    pub load_one: f64,
    pub available_ram_bytes: u64,
    pub available_disk_bytes: u64,
}
impl Metrics {
    pub(crate) fn hazards(&self, disk_floor: u64) -> [(&'static str, Option<bool>); 3] {
        [
            ("thermal", self.max_millicelsius.map(|t| t >= 85_000)),
            ("ram", Some(self.available_ram_bytes < 512 * 1024 * 1024)),
            ("disk", Some(self.available_disk_bytes < disk_floor)),
        ]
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
impl Reader for LinuxReader {
    fn now(&self) -> Result<BootInstant> {
        let id = read(&self.proc_root.join("sys/kernel/random/boot_id"))?;
        if !crate::quiescence::valid_boot_id(id.trim()) {
            return Err(invalid("boot identity"));
        }
        let boot_id = BootId::new(id.trim())?;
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
    fn metrics(&self, state: &Path) -> Result<Metrics> {
        let mut max_millicelsius = None;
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
                        max_millicelsius =
                            Some(max_millicelsius.map_or(temp, |t: i64| t.max(temp)));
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
            max_millicelsius,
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
#[derive(Debug, Default)]
pub(crate) struct Monitor {
    seq: u64,
    last: Option<(BootInstant, Metrics)>,
    high_water: Option<BootInstant>,
}
impl Engine {
    pub fn sample_host(&mut self, reader: &impl Reader) -> Result<()> {
        self.monitor.last = None;
        let at = reader.now()?;
        let metrics = reader.metrics(self.home());
        let now = reader.now()?;
        let fresh =
            age(&now, &at).is_some_and(|a| a <= MAX_AGE_MS)
                && self.monitor.high_water.as_ref().is_none_or(|last| {
                    last.boot_id != at.boot_id || at.elapsed_ms >= last.elapsed_ms
                });
        if fresh {
            self.monitor.high_water = Some(now.clone());
        }
        self.monitor.seq = self
            .monitor
            .seq
            .checked_add(1)
            .ok_or_else(|| invalid("sample sequence"))?
            .max(at.elapsed_ms);
        self.store.update_cordons(
            &now,
            metrics
                .as_ref()
                .ok()
                .filter(|_| fresh)
                .map(|m| m.hazards(self.config.storage.free_floor_bytes)),
            &at,
            self.monitor.seq,
        )?;
        if fresh {
            self.monitor.last = Some((at, metrics?));
        }
        Ok(())
    }
    pub fn host_sample(&self, now: Option<&BootInstant>) -> SampleStatus<'_> {
        let Some((at, m)) = &self.monitor.last else {
            return SampleStatus::Unknown;
        };
        let Some(age_ms) = now
            .and_then(|n| age(n, at))
            .filter(|age| *age <= MAX_AGE_MS)
        else {
            return SampleStatus::Unknown;
        };
        let observation = Observation {
            boot_id: at.boot_id.as_str(),
            elapsed_ms: at.elapsed_ms,
            sample_seq: self.monitor.seq,
            age_ms,
            metrics: m,
        };
        if m.hazards(self.config.storage.free_floor_bytes)
            .iter()
            .any(|(_, bad)| *bad == Some(true))
        {
            SampleStatus::Unhealthy(observation)
        } else {
            SampleStatus::Healthy(observation)
        }
    }
}
fn age(now: &BootInstant, at: &BootInstant) -> Option<u64> {
    (now.boot_id == at.boot_id)
        .then(|| now.elapsed_ms.checked_sub(at.elapsed_ms))
        .flatten()
}

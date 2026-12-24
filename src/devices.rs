//! The GPUs the queue hands out, as `gpu setup` registered them for this computer.

use crate::Result;
use serde::{Deserialize, Serialize};
use std::env::{self, consts::EXE_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What other programs may use on a free GPU beyond what they used during the setup.
const MARGIN_MIB: u64 = 2000;

#[derive(Clone, Serialize, Deserialize)]
pub struct Devices {
    nvidia_smi: PathBuf,
    /// Whether the computer has more than one GPU, registered or not. One that fails can drop off the list.
    several: bool,
    pub gpus: Vec<Registered>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Registered {
    pub uuid: String,
    /// The GPU is free while less than this is in use. None if it does not report its memory use, as
    /// GPUs that share the computer's memory do; it is then free whenever no job of the queue has it.
    pub max_used_mib: Option<u64>,
}

pub struct Gpu {
    pub index: u32,
    pub uuid: String,
    /// These are None on GPUs that do not report them.
    pub used_mib: Option<u64>,
    pub total_mib: Option<u64>,
    pub busy_percent: Option<u64>,
    pub name: String,
}

/// The GPUs one job gets.
pub struct Share {
    pub uuids: Vec<String>,
    /// Their indexes. None on a computer with a single GPU, which the job sees anyway.
    pub visible: Option<String>,
}

#[derive(Default)]
pub struct Choices {
    /// Indexes of the GPUs to register; all if empty.
    pub only: Vec<u32>,
    pub max_used_mib: Option<u64>,
    pub nvidia_smi: Option<PathBuf>,
}

impl Devices {
    /// Also returns the registered GPUs as they are now, in the same order, and what nvidia-smi says of failed ones.
    pub fn detect(choices: Choices) -> Result<(Devices, Vec<Gpu>, Vec<String>)> {
        let nvidia_smi = match choices.nvidia_smi {
            Some(path) => std::path::absolute(path)?,
            None => find_nvidia_smi()?,
        };
        let (mut found, failed) = read(&nvidia_smi)?;
        if let Some(missing) = choices.only.iter().find(|i| found.iter().all(|gpu| gpu.index != **i)) {
            return Err(format!("this computer has no GPU {missing}").into());
        }
        let several = found.len() + failed.len() > 1;
        found.retain(|gpu| choices.only.is_empty() || choices.only.contains(&gpu.index));
        let mut gpus = Vec::new();
        for gpu in &found {
            let max_used_mib = match (gpu.used_mib, gpu.total_mib) {
                (Some(used), Some(total)) if choices.max_used_mib.is_none() => {
                    let spare = total.saturating_sub(used);
                    if used > spare {
                        return Err(format!(
                            "GPU {} has {used} of {total} MiB in use, so what it uses when free is unknown. \
                             Run gpu setup again when no work is on it, or pass --max-used-mib",
                            gpu.index
                        )
                        .into());
                    }
                    Some(used + MARGIN_MIB.min(spare / 2))
                }
                (Some(_), _) => choices.max_used_mib,
                (None, _) => None,
            };
            gpus.push(Registered {
                uuid: gpu.uuid.clone(),
                max_used_mib,
            });
        }
        let devices = Devices {
            nvidia_smi,
            several,
            gpus,
        };
        Ok((devices, found, failed))
    }

    /// The registered GPUs as they are now.
    pub fn read(&self) -> Result<Vec<Gpu>> {
        let mut gpus = self.read_all()?;
        gpus.retain(|gpu| self.registered(gpu).is_some());
        Ok(gpus)
    }

    pub fn read_all(&self) -> Result<Vec<Gpu>> {
        Ok(read(&self.nvidia_smi)?.0)
    }

    /// The first `count` of `all` GPUs that are free and not `taken`, or None if there are fewer.
    pub fn free(&self, all: &[Gpu], count: usize, max_used_mib: Option<u64>, taken: &[String]) -> Option<Share> {
        let free: Vec<&Gpu> = all
            .iter()
            .filter(|gpu| match self.registered(gpu) {
                Some(Registered {
                    max_used_mib: Some(usual),
                    ..
                }) => gpu.used_mib.is_some_and(|used| used < max_used_mib.unwrap_or(*usual)),
                Some(_) => true,
                None => false,
            })
            .filter(|gpu| !taken.contains(&gpu.uuid))
            .take(count)
            .collect();
        if free.len() < count {
            return None;
        }
        let indexes: Vec<String> = free.iter().map(|gpu| gpu.index.to_string()).collect();
        Some(Share {
            uuids: free.iter().map(|gpu| gpu.uuid.clone()).collect(),
            visible: (self.several || all.len() > 1).then(|| indexes.join(",")),
        })
    }

    fn registered(&self, gpu: &Gpu) -> Option<&Registered> {
        self.gpus.iter().find(|registered| registered.uuid == gpu.uuid)
    }
}

fn find_nvidia_smi() -> Result<PathBuf> {
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|folder| folder.join(format!("nvidia-smi{EXE_SUFFIX}")))
        .find(|path| path.is_file())
        .ok_or_else(|| "nvidia-smi is not on PATH. Install the NVIDIA driver, or pass --nvidia-smi PATH".into())
}

/// A GPU that has failed gets an error line; the others can still be used.
fn read(nvidia_smi: &Path) -> Result<(Vec<Gpu>, Vec<String>)> {
    let output = Command::new(nvidia_smi)
        .args([
            "--query-gpu=index,uuid,memory.used,memory.total,utilization.gpu,name",
            "--format=csv,noheader,nounits",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{} did not start: {e}", nvidia_smi.display()))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (mut gpus, mut failed) = (Vec::new(), Vec::new());
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        match parse(line) {
            Some(gpu) => gpus.push(gpu),
            None => failed.push(line.trim().to_string()),
        }
    }
    if gpus.is_empty() {
        failed.push(String::from_utf8_lossy(&output.stderr).trim().to_string());
        return Err(format!("nvidia-smi lists no GPU: {}", failed.join(" ").trim()).into());
    }
    Ok((gpus, failed))
}

fn parse(line: &str) -> Option<Gpu> {
    let mut fields = line.splitn(6, ", ").map(str::trim);
    Some(Gpu {
        index: fields.next()?.parse().ok()?,
        uuid: fields.next()?.to_string(),
        used_mib: fields.next()?.parse().ok(),
        total_mib: fields.next()?.parse().ok(),
        busy_percent: fields.next()?.parse().ok(),
        name: fields.next()?.to_string(),
    })
}

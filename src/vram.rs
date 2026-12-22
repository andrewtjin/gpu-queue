use std::process::Command;

pub struct Gpu {
    pub used_mib: u64,
    pub total_mib: u64,
    pub busy_percent: u64,
}

pub fn read() -> Result<Gpu, String> {
    let output = Command::new("nvidia-smi")
        .args([
            "--query-gpu=memory.used,memory.total,utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .map_err(|e| format!("nvidia-smi did not start: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let fields: Vec<u64> = text
        .trim()
        .split(", ")
        .filter_map(|f| f.parse().ok())
        .collect();
    match fields[..] {
        [used_mib, total_mib, busy_percent] if output.status.success() => Ok(Gpu {
            used_mib,
            total_mib,
            busy_percent,
        }),
        _ => Err(format!("nvidia-smi gave no reading: {}", text.trim())),
    }
}

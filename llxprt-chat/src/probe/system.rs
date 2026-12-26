//! Volume and memory readings of the machine that runs the turns.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disk {
    /// Bytes available to this user.
    pub free: u64,
    pub total: u64,
}

pub fn disk(path: &std::path::Path) -> std::io::Result<Disk> {
    let stats = fs2::statvfs(path)?;
    Ok(Disk {
        free: stats.available_space(),
        total: stats.total_space(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub used: u64,
    pub total: u64,
    pub accounting: &'static str,
}

#[cfg(target_os = "macos")]
pub fn memory(cancel: &super::command::Cancel) -> Result<Memory, String> {
    let read = |program: &str, args: &[&str]| -> Result<String, String> {
        let mut command = std::process::Command::new(program);
        command.args(args).env("LC_ALL", "C");
        let output = super::command::run(command, None, Default::default(), cancel)
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(format!("{program}: {}", output.stderr));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let total = read("/usr/sbin/sysctl", &["-n", "hw.memsize"])?;
    let total = total
        .trim()
        .parse()
        .map_err(|_| "hw.memsize is not a number".to_string())?;
    Ok(Memory {
        used: vm_stat_used(&read("/usr/bin/vm_stat", &[])?)?,
        total,
        accounting: "approximate: active + wired + compressor pages; hw.memsize",
    })
}

#[cfg(target_os = "macos")]
fn vm_stat_used(report: &str) -> Result<u64, String> {
    let page: u64 = report
        .split("page size of ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|size| size.parse().ok())
        .ok_or("vm_stat reports no page size")?;
    let pages = |label: &str| -> Result<u64, String> {
        report
            .lines()
            .find_map(|line| line.strip_prefix(label)?.strip_prefix(':'))
            .and_then(|value| value.trim().trim_end_matches('.').parse().ok())
            .ok_or_else(|| format!("vm_stat reports no {label}"))
    };
    let used = pages("Pages active")?
        + pages("Pages wired down")?
        + pages("Pages occupied by compressor")?;
    Ok(used * page)
}

#[cfg(target_os = "linux")]
pub fn memory(_: &super::command::Cancel) -> Result<Memory, String> {
    let report = std::fs::read_to_string("/proc/meminfo").map_err(|e| e.to_string())?;
    let kib = |label: &str| -> Result<u64, String> {
        report
            .lines()
            .find_map(|line| line.strip_prefix(label)?.strip_prefix(':'))
            .and_then(|value| value.split_whitespace().next()?.parse().ok())
            .ok_or_else(|| format!("/proc/meminfo reports no {label}"))
    };
    let total = kib("MemTotal")?;
    Ok(Memory {
        used: total.saturating_sub(kib("MemAvailable")?) * 1024,
        total: total * 1024,
        accounting: "MemTotal - MemAvailable; host, not container limits",
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn memory(_: &super::command::Cancel) -> Result<Memory, String> {
    Err("memory accounting is not defined for this system".to_string())
}

use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const TOP: usize = 6;
const HWMON: &str = "/sys/class/hwmon";

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct Stats {
    pub cpu: f64,
    pub cores: usize,
    pub load: [f64; 3],
    pub memory_total: u64,
    pub memory_used: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub temperature: Option<f64>,
    pub fan: Option<u64>,
    pub disk_total: u64,
    pub disk_used: u64,
    pub uptime: u64,
    pub processes: Vec<Process>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Process {
    pub name: String,
    pub count: usize,
    pub cpu: f64,
    pub memory: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CpuTimes {
    total: u64,
    idle: u64,
}

struct Sample {
    cpu: CpuTimes,
    processes: HashMap<u32, u64>,
}

static LAST: Mutex<Option<Sample>> = Mutex::new(None);

pub fn sample() -> Stats {
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if last.is_none() {
        *last = Some(take());
        std::thread::sleep(Duration::from_millis(250));
    }
    let now = take();
    let before = last.replace(Sample {
        cpu: now.cpu,
        processes: now.processes.clone(),
    });
    drop(last);

    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let (cpu, processes) = match before {
        Some(before) => {
            let elapsed = now.cpu.total.saturating_sub(before.cpu.total);
            let idle = now.cpu.idle.saturating_sub(before.cpu.idle);
            let busy = if elapsed == 0 {
                0.0
            } else {
                100.0 * elapsed.saturating_sub(idle) as f64 / elapsed as f64
            };
            (busy, busiest(&before.processes, elapsed, cores))
        }
        None => (0.0, Vec::new()),
    };

    let memory = meminfo();
    let kib = |key: &str| memory.get(key).copied().unwrap_or(0) * 1024;
    let (disk_total, disk_used) = disk("/").unwrap_or((0, 0));
    Stats {
        cpu,
        cores,
        load: loadavg(),
        memory_total: kib("MemTotal"),
        memory_used: kib("MemTotal").saturating_sub(kib("MemAvailable")),
        swap_total: kib("SwapTotal"),
        swap_used: kib("SwapTotal").saturating_sub(kib("SwapFree")),
        temperature: temperature(),
        fan: fan(),
        disk_total,
        disk_used,
        uptime: uptime(),
        processes,
    }
}

fn take() -> Sample {
    Sample {
        cpu: fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|text| text.lines().next().and_then(cpu_times))
            .unwrap_or(CpuTimes { total: 0, idle: 0 }),
        processes: process_ticks(),
    }
}

fn cpu_times(line: &str) -> Option<CpuTimes> {
    let mut fields = line.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let values: Vec<u64> = fields.take(8).filter_map(|v| v.parse().ok()).collect();
    if values.len() < 5 {
        return None;
    }
    Some(CpuTimes {
        total: values.iter().sum(),
        idle: values[3] + values[4],
    })
}

struct PidStat {
    name: String,
    ticks: u64,
    rss_pages: u64,
}

fn pid_stat(text: &str) -> Option<PidStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    let field = |i: usize| rest.get(i).and_then(|v| v.parse::<u64>().ok());
    Some(PidStat {
        name,
        ticks: field(11)? + field(12)?,
        rss_pages: field(21).unwrap_or(0),
    })
}

fn pids() -> Vec<u32> {
    fs::read_dir("/proc")
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn process_ticks() -> HashMap<u32, u64> {
    pids()
        .into_iter()
        .filter_map(|pid| {
            let stat = pid_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
            Some((pid, stat.ticks))
        })
        .collect()
}

fn busiest(before: &HashMap<u32, u64>, elapsed: u64, cores: usize) -> Vec<Process> {
    if elapsed == 0 {
        return Vec::new();
    }
    let per_core = elapsed as f64 / cores as f64;
    let page = page_size();
    let mut groups: HashMap<String, Process> = HashMap::new();
    for pid in pids() {
        let Some(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|text| pid_stat(&text))
        else {
            continue;
        };
        let used = before
            .get(&pid)
            .map(|prev| stat.ticks.saturating_sub(*prev))
            .unwrap_or(0);
        let name = display_name(pid, &stat.name);
        let group = groups.entry(name.clone()).or_insert(Process {
            name,
            count: 0,
            cpu: 0.0,
            memory: 0,
        });
        group.count += 1;
        group.cpu += 100.0 * used as f64 / per_core;
        group.memory += stat.rss_pages * page;
    }
    let mut list: Vec<Process> = groups.into_values().collect();
    list.sort_by(|a, b| {
        b.cpu
            .total_cmp(&a.cpu)
            .then_with(|| b.memory.cmp(&a.memory))
    });
    list.truncate(TOP);
    list
}

fn display_name(pid: u32, comm: &str) -> String {
    let argv0 = fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .and_then(|bytes| {
            let first = bytes.split(|b| *b == 0).next()?;
            let text = String::from_utf8_lossy(first).to_string();
            let base = text
                .rsplit('/')
                .next()?
                .split_whitespace()
                .next()?
                .to_string();
            (!base.is_empty()).then_some(base)
        });
    tidy_name(argv0.as_deref().unwrap_or(comm))
}

fn tidy_name(raw: &str) -> String {
    let name = raw.trim_start_matches('.');
    let name = name.strip_suffix("-wrapped").unwrap_or(name);
    if name.is_empty() {
        raw.to_string()
    } else {
        name.to_string()
    }
}

fn page_size() -> u64 {
    static PAGE: OnceLock<u64> = OnceLock::new();
    *PAGE.get_or_init(|| {
        Command::new("getconf")
            .arg("PAGESIZE")
            .output()
            .ok()
            .and_then(|out| String::from_utf8_lossy(&out.stdout).trim().parse().ok())
            .unwrap_or(4096)
    })
}

fn meminfo() -> HashMap<String, u64> {
    fs::read_to_string("/proc/meminfo")
        .map(|text| parse_meminfo(&text))
        .unwrap_or_default()
}

fn parse_meminfo(text: &str) -> HashMap<String, u64> {
    text.lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let value = rest.split_whitespace().next()?.parse().ok()?;
            Some((key.to_string(), value))
        })
        .collect()
}

fn loadavg() -> [f64; 3] {
    let text = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut values = text
        .split_whitespace()
        .map(|v| v.parse::<f64>().unwrap_or(0.0));
    [
        values.next().unwrap_or(0.0),
        values.next().unwrap_or(0.0),
        values.next().unwrap_or(0.0),
    ]
}

fn uptime() -> u64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        .map(|secs| secs as u64)
        .unwrap_or(0)
}

fn disk(path: &str) -> Option<(u64, u64)> {
    let out = Command::new("df")
        .args(["-B1", "--output=size,used", path])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fields = text.lines().nth(1)?.split_whitespace();
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn hwmons() -> Vec<(String, std::path::PathBuf)> {
    fs::read_dir(HWMON)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    let dir = entry.path();
                    Some((read_trim(&dir.join("name"))?, dir))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn temperature() -> Option<f64> {
    let sensors = hwmons();
    let preferred: [(&str, &[&str]); 5] = [
        ("coretemp", &["Package id 0"]),
        ("k10temp", &["Tctl", "Tdie"]),
        ("zenpower", &["Tdie", "Tctl"]),
        ("cpu_thermal", &[]),
        ("acpitz", &[]),
    ];
    for (chip, labels) in preferred {
        for (_, dir) in sensors.iter().filter(|(name, _)| name == chip) {
            if let Some(celsius) = chip_temperature(dir, labels) {
                return Some(celsius);
            }
        }
    }
    None
}

fn chip_temperature(dir: &Path, labels: &[&str]) -> Option<f64> {
    let inputs: Vec<(Option<String>, f64)> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name().to_str()?.to_string();
            let stem = file.strip_suffix("_input")?;
            if !stem.starts_with("temp") {
                return None;
            }
            let millis: f64 = read_trim(&entry.path())?.parse().ok()?;
            let label = read_trim(&dir.join(format!("{stem}_label")));
            Some((label, millis / 1000.0))
        })
        .collect();
    if labels.is_empty() {
        return inputs.iter().map(|(_, c)| *c).reduce(f64::max);
    }
    labels.iter().find_map(|wanted| {
        inputs
            .iter()
            .find(|(label, _)| label.as_deref() == Some(*wanted))
            .map(|(_, c)| *c)
    })
}

fn fan() -> Option<u64> {
    hwmons().into_iter().find_map(|(_, dir)| {
        let mut speeds: Vec<u64> = fs::read_dir(&dir)
            .ok()?
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|f| f.starts_with("fan") && f.ends_with("_input"))
            })
            .filter_map(|entry| read_trim(&entry.path())?.parse().ok())
            .collect();
        speeds.sort_unstable();
        speeds.pop()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_times_count_iowait_as_idle() {
        let times = cpu_times("cpu  100 5 50 800 40 3 2 0 0 0").unwrap();
        assert_eq!(
            times,
            CpuTimes {
                total: 1000,
                idle: 840
            }
        );
        assert!(cpu_times("cpu0 1 2 3 4 5 6 7 8").is_none());
    }

    #[test]
    fn a_process_name_may_hold_spaces_and_parentheses() {
        let text = "4242 (Web Content (x)) S 1 2 3 4 5 6 7 8 9 10 120 30 0 0 20 0 9 0 100 2000 512";
        let stat = pid_stat(text).unwrap();
        assert_eq!(stat.name, "Web Content (x)");
        assert_eq!(stat.ticks, 150);
        assert_eq!(stat.rss_pages, 512);
    }

    #[test]
    fn nix_wrappers_read_as_the_program() {
        assert_eq!(tidy_name(".claude-wrapped"), "claude");
        assert_eq!(tidy_name("firefox"), "firefox");
        assert_eq!(tidy_name("."), ".");
    }

    #[test]
    fn meminfo_reads_kib_values() {
        let info = parse_meminfo("MemTotal:       32560460 kB\nMemAvailable:   20861224 kB\n");
        assert_eq!(info["MemTotal"], 32_560_460);
        assert_eq!(info["MemAvailable"], 20_861_224);
    }
}

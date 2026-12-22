//! Reads the machine's state from `/proc` and turns it into percentages.
//!
//! The parsers take text and return `Option`, so they can be tested without a
//! real machine and a surprising line becomes `None` instead of a crash.

use std::collections::HashMap;
use std::fs;
use std::io;

/// One, five, and fifteen minute load averages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoadAvg {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
}

/// Memory figures from `/proc/meminfo`, in kibibytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemInfo {
    pub total_kib: u64,
    pub available_kib: u64,
    pub swap_total_kib: u64,
    pub swap_free_kib: u64,
}

/// Aggregate CPU counters. `idle` includes iowait, which is not busy time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTicks {
    pub total: u64,
    pub idle: u64,
}

/// Machine wide CPU counters plus the number of cores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuStat {
    pub ticks: CpuTicks,
    pub ncpu: u32,
}

/// Fields we need from `/proc/<pid>/stat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcStat {
    pub pid: i32,
    /// Parent process id.
    pub ppid: i32,
    pub comm: String,
    pub utime: u64,
    pub stime: u64,
    pub nice: i64,
    /// Start time in ticks since boot. Pids get recycled, but a pid together
    /// with its start time names exactly one process.
    pub start: u64,
    pub rss_pages: u64,
}

impl ProcStat {
    pub fn ticks(&self) -> u64 {
        self.utime.saturating_add(self.stime)
    }
}

/// Everything read in one pass, still in raw kernel units.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineSample {
    pub load: LoadAvg,
    pub mem: MemInfo,
    pub cpu: CpuStat,
    pub procs: Vec<ProcStat>,
}

/// Previous tick counters used to turn two samples into percentages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    pub cpu: CpuTicks,
    pub ticks: HashMap<i32, u64>,
}

/// One process as shown on screen. `cpu_percent` needs two samples, so it is
/// `None` for a process seen for the first time.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcView {
    pub pid: i32,
    pub comm: String,
    pub nice: i64,
    pub start: u64,
    pub cpu_percent: Option<f64>,
    pub mem_percent: f64,
}

/// One full screen of numbers, ready to draw.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub load: LoadAvg,
    pub cpu_percent: Option<f64>,
    pub mem_percent: f64,
    pub swap_percent: Option<f64>,
    pub procs: Vec<ProcView>,
}

/// Zeros, shown for the instant before the first sample.
impl Default for View {
    fn default() -> Self {
        Self {
            load: LoadAvg {
                one: 0.0,
                five: 0.0,
                fifteen: 0.0,
            },
            cpu_percent: None,
            mem_percent: 0.0,
            swap_percent: None,
            procs: Vec::new(),
        }
    }
}

/// The first three numbers of `/proc/loadavg`.
pub fn parse_loadavg(text: &str) -> Option<LoadAvg> {
    let mut parts = text.split_whitespace();
    let one = parts.next()?.parse().ok()?;
    let five = parts.next()?.parse().ok()?;
    let fifteen = parts.next()?.parse().ok()?;
    Some(LoadAvg { one, five, fifteen })
}

/// Pick four figures out of `/proc/meminfo`. Machines without swap may leave
/// the swap lines out, so those default to zero.
pub fn parse_meminfo(text: &str) -> Option<MemInfo> {
    let mut total = None;
    let mut available = None;
    let mut swap_total = 0;
    let mut swap_free = 0;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(raw) = parts.next() else {
            continue;
        };
        let Ok(value) = raw.parse::<u64>() else {
            continue;
        };
        match key {
            "MemTotal:" => total = Some(value),
            "MemAvailable:" => available = Some(value),
            "SwapTotal:" => swap_total = value,
            "SwapFree:" => swap_free = value,
            _ => {}
        }
    }
    Some(MemInfo {
        total_kib: total?,
        available_kib: available?,
        swap_total_kib: swap_total,
        swap_free_kib: swap_free,
    })
}

/// Parse the aggregate `cpu` line and count `cpuN` lines.
///
/// Guest time is already included in user and nice, so it is not added again.
pub fn parse_cpu_stat(text: &str) -> Option<CpuStat> {
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let mut fields = line.split_whitespace();
    if fields.next() != Some("cpu") {
        return None;
    }
    let mut nums = Vec::new();
    for field in fields {
        nums.push(field.parse::<u64>().ok()?);
    }
    if nums.len() < 4 {
        return None;
    }
    let idle = nums[3].saturating_add(nums.get(4).copied().unwrap_or(0));
    let total = nums
        .iter()
        .take(8)
        .fold(0_u64, |sum, n| sum.saturating_add(*n));
    let ncpu = text
        .lines()
        .filter(|line| {
            line.strip_prefix("cpu")
                .is_some_and(|rest| rest.starts_with(|ch: char| ch.is_ascii_digit()))
        })
        .count() as u32;
    Some(CpuStat {
        ticks: CpuTicks { total, idle },
        ncpu,
    })
}

/// `comm` may contain spaces and parentheses, so it is the slice between the
/// first `(` and the last `)`.
pub fn parse_pid_stat(text: &str) -> Option<ProcStat> {
    let text = text.trim();
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid = text[..open].trim().parse().ok()?;
    let comm = text[open + 1..close].to_string();
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    // ppid, utime, stime, nice, start, and rss sit at these indexes after `comm`.
    if rest.len() < 22 {
        return None;
    }
    Some(ProcStat {
        pid,
        ppid: rest[1].parse().ok()?,
        comm,
        utime: rest[11].parse().ok()?,
        stime: rest[12].parse().ok()?,
        nice: rest[16].parse().ok()?,
        start: rest[19].parse().ok()?,
        rss_pages: rest[21].parse().ok()?,
    })
}

/// A pid can exit between `readdir` and the `stat` read. That is not a failed sample.
/// Process names may hold any bytes, so bad UTF-8 is replaced. Rejecting it
/// would let a process hide from the list by picking an odd name.
pub fn pid_stat_from_read(result: io::Result<Vec<u8>>) -> Option<ProcStat> {
    parse_pid_stat(&String::from_utf8_lossy(&result.ok()?))
}

/// Read one process right now. `None` when it is gone.
pub fn read_pid(pid: i32) -> Option<ProcStat> {
    pid_stat_from_read(fs::read(format!("/proc/{pid}/stat")))
}

/// Percent of one core: a process that pegs a single core reads as about 100.
pub fn cpu_percent(
    prev_proc: u64,
    curr_proc: u64,
    prev_total: u64,
    curr_total: u64,
    ncpu: u32,
) -> Option<f64> {
    if ncpu == 0 || curr_total <= prev_total || curr_proc < prev_proc {
        return None;
    }
    let proc_delta = (curr_proc - prev_proc) as f64;
    let total_delta = (curr_total - prev_total) as f64;
    Some(proc_delta / total_delta * f64::from(ncpu) * 100.0)
}

/// Whole-machine busy percent, 0 to 100.
pub fn busy_percent(prev: CpuTicks, curr: CpuTicks) -> Option<f64> {
    if curr.total <= prev.total {
        return None;
    }
    let total_delta = (curr.total - prev.total) as f64;
    let idle_delta = curr.idle.saturating_sub(prev.idle) as f64;
    let busy = (total_delta - idle_delta) / total_delta * 100.0;
    Some(busy.clamp(0.0, 100.0))
}

/// Memory in use. Cache the kernel can hand back counts as free.
pub fn used_mem_percent(mem: MemInfo) -> f64 {
    if mem.total_kib == 0 {
        return 0.0;
    }
    let used = mem.total_kib.saturating_sub(mem.available_kib);
    used as f64 / mem.total_kib as f64 * 100.0
}

/// Swap in use, or `None` when the machine has no swap.
pub fn used_swap_percent(mem: MemInfo) -> Option<f64> {
    if mem.swap_total_kib == 0 {
        return None;
    }
    let used = mem.swap_total_kib.saturating_sub(mem.swap_free_kib);
    Some(used as f64 / mem.swap_total_kib as f64 * 100.0)
}

/// Compare two samples and produce percentages. The counters only ever count
/// up, like an odometer, so speed is the difference between two readings.
pub fn to_view(current: &MachineSample, previous: Option<&Baseline>, page_size: u64) -> View {
    let total_bytes = current.mem.total_kib.saturating_mul(1024);
    let procs = current
        .procs
        .iter()
        .map(|proc| {
            let rss_bytes = proc.rss_pages.saturating_mul(page_size);
            let cpu_percent = previous.and_then(|prev| {
                let prev_ticks = prev.ticks.get(&proc.pid).copied()?;
                cpu_percent(
                    prev_ticks,
                    proc.ticks(),
                    prev.cpu.total,
                    current.cpu.ticks.total,
                    current.cpu.ncpu,
                )
            });
            ProcView {
                pid: proc.pid,
                comm: proc.comm.clone(),
                nice: proc.nice,
                start: proc.start,
                cpu_percent,
                mem_percent: percent(rss_bytes, total_bytes),
            }
        })
        .collect();
    View {
        load: current.load,
        cpu_percent: previous.and_then(|prev| busy_percent(prev.cpu, current.cpu.ticks)),
        mem_percent: used_mem_percent(current.mem),
        swap_percent: used_swap_percent(current.mem),
        procs,
    }
}

/// Keep only the counters the next `to_view` will need.
pub fn baseline(sample: &MachineSample) -> Baseline {
    let mut ticks = HashMap::with_capacity(sample.procs.len());
    for proc in &sample.procs {
        ticks.insert(proc.pid, proc.ticks());
    }
    Baseline {
        cpu: sample.cpu.ticks,
        ticks,
    }
}

/// Read the whole machine once. The three machine files must be readable, but
/// any single process may vanish part way through without failing the sample.
pub fn read_machine() -> io::Result<MachineSample> {
    let load = parse_loadavg(&fs::read_to_string("/proc/loadavg")?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "loadavg"))?;
    let mem = parse_meminfo(&fs::read_to_string("/proc/meminfo")?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "meminfo"))?;
    let cpu = parse_cpu_stat(&fs::read_to_string("/proc/stat")?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stat"))?;
    let mut procs = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        if let Some(stat) = read_pid(pid) {
            procs.push(stat);
        }
    }
    Ok(MachineSample {
        load,
        mem,
        cpu,
        procs,
    })
}

/// Bytes per memory page, needed because the kernel reports memory in pages.
pub fn page_size() -> u64 {
    // SAFETY: sysconf reads a libc constant. A negative return means it failed.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page > 0 { page as u64 } else { 4096 }
}

/// Percentage that treats an empty whole as zero instead of dividing by it.
fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64 * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
    }

    #[test]
    fn parses_loadavg() {
        let load = parse_loadavg("0.15 0.40 0.22 1/234 12345\n").unwrap();
        close(load.one, 0.15);
        close(load.five, 0.40);
        close(load.fifteen, 0.22);
        assert!(parse_loadavg("0.1 0.2").is_none());
    }

    #[test]
    fn parses_meminfo() {
        let text = "\
MemTotal:       16384000 kB
MemFree:         1234567 kB
MemAvailable:    8000000 kB
SwapTotal:       2000000 kB
SwapFree:        1500000 kB
";
        let mem = parse_meminfo(text).unwrap();
        assert_eq!(mem.total_kib, 16_384_000);
        assert_eq!(mem.available_kib, 8_000_000);
        assert_eq!(mem.swap_total_kib, 2_000_000);
        assert_eq!(mem.swap_free_kib, 1_500_000);
        close(used_mem_percent(mem), 51.171875);
        close(used_swap_percent(mem).unwrap(), 25.0);
        assert!(parse_meminfo("MemTotal: 10 kB\n").is_none());
        assert!(
            used_swap_percent(MemInfo {
                total_kib: 1,
                available_kib: 1,
                swap_total_kib: 0,
                swap_free_kib: 0,
            })
            .is_none()
        );
    }

    #[test]
    fn parses_cpu_stat_without_double_counting_guest() {
        let text = "\
cpu  100 0 100 700 100 0 0 0 50 10
cpu0 50 0 50 350 50 0 0 0 25 5
cpu1 50 0 50 350 50 0 0 0 25 5
";
        let stat = parse_cpu_stat(text).unwrap();
        assert_eq!(stat.ncpu, 2);
        assert_eq!(stat.ticks.total, 1000);
        assert_eq!(stat.ticks.idle, 800);

        let next = CpuTicks {
            total: 1100,
            idle: 850,
        };
        close(busy_percent(stat.ticks, next).unwrap(), 50.0);
        assert!(busy_percent(next, stat.ticks).is_none());
    }

    #[test]
    fn one_busy_core_reads_as_about_100() {
        close(cpu_percent(0, 100, 0, 400, 4).unwrap(), 100.0);
        close(cpu_percent(100, 110, 1000, 1100, 4).unwrap(), 40.0);
        assert!(cpu_percent(10, 9, 0, 100, 4).is_none());
        assert!(cpu_percent(0, 10, 100, 100, 4).is_none());
        assert!(cpu_percent(0, 10, 0, 100, 0).is_none());
    }

    fn stat_line(comm: &str, after: &[&str]) -> String {
        format!("42 ({comm}) {}", after.join(" "))
    }

    #[test]
    fn parses_pid_stat_when_comm_contains_parentheses() {
        let after = [
            "S", "1", "1", "1", "0", "-1", "0", "0", "0", "0", "0", "50", "25", "0", "0", "20",
            "-5", "1", "0", "10", "4096", "12",
        ];
        assert_eq!(after.len(), 22);
        let stat = parse_pid_stat(&stat_line("weird) name", &after)).unwrap();
        assert_eq!(stat.pid, 42);
        assert_eq!(stat.comm, "weird) name");
        assert_eq!(stat.utime, 50);
        assert_eq!(stat.stime, 25);
        assert_eq!(stat.ticks(), 75);
        assert_eq!(stat.nice, -5);
        assert_eq!(stat.rss_pages, 12);
        assert!(parse_pid_stat("42 (short) S 1\n").is_none());
    }

    #[test]
    fn vanished_pid_is_skipped() {
        let missing = io::Error::new(io::ErrorKind::NotFound, "gone");
        assert!(pid_stat_from_read(Err(missing)).is_none());
        assert!(pid_stat_from_read(Ok(b"not a stat".to_vec())).is_none());
        // A name with broken UTF-8 still shows up.
        let line = b"9 (a\xffb) S 1 0 0 0 0 0 0 0 0 0 1 2 0 0 20 0 1 0 77 0 3".to_vec();
        let stat = pid_stat_from_read(Ok(line)).unwrap();
        assert_eq!((stat.pid, stat.ppid, stat.start), (9, 1, 77));
    }

    #[test]
    fn first_sample_leaves_cpu_blank() {
        let machine = MachineSample {
            load: LoadAvg {
                one: 0.1,
                five: 0.2,
                fifteen: 0.3,
            },
            mem: MemInfo {
                total_kib: 1024,
                available_kib: 512,
                swap_total_kib: 0,
                swap_free_kib: 0,
            },
            cpu: CpuStat {
                ticks: CpuTicks {
                    total: 100,
                    idle: 80,
                },
                ncpu: 2,
            },
            procs: vec![ProcStat {
                pid: 7,
                ppid: 1,
                comm: "init".to_string(),
                utime: 1,
                stime: 1,
                nice: 0,
                start: 5,
                rss_pages: 1,
            }],
        };
        let view = to_view(&machine, None, 4096);
        assert!(view.cpu_percent.is_none());
        assert!(view.procs[0].cpu_percent.is_none());
        close(view.mem_percent, 50.0);
        close(view.procs[0].mem_percent, 0.390625);

        let prev = baseline(&machine);
        let mut later = machine.clone();
        later.cpu.ticks = CpuTicks {
            total: 300,
            idle: 180,
        };
        later.procs[0].utime = 101;
        let view = to_view(&later, Some(&prev), 4096);
        close(view.cpu_percent.unwrap(), 50.0);
        close(view.procs[0].cpu_percent.unwrap(), 100.0);
    }
}

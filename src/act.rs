//! Everything that changes the system: signals, priority, CPU pinning, the
//! CPU governor, and swappiness. Each value is checked here right before use,
//! even if the screen already checked it.

use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use crate::sample;

/// How eagerly the kernel moves idle memory to swap.
const SWAPPINESS: &str = "/proc/sys/vm/swappiness";
/// Per CPU settings, one directory each.
const CPU_ROOT: &str = "/sys/devices/system/cpu";

/// Why a process may not be touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidError {
    Protected,
    SelfProcess,
}

impl fmt::Display for PidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PidError::Protected => f.write_str("refusing to touch a protected process"),
            PidError::SelfProcess => f.write_str("refusing to signal this process"),
        }
    }
}

/// Which typed value was not acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    Nice,
    Swappiness,
    Cpu,
    Governor,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputError::Nice => f.write_str("nice must be between -20 and 19"),
            InputError::Swappiness => f.write_str("swappiness must be between 0 and 100"),
            InputError::Cpu => f.write_str("cpu list must name online cpus, like 0,2 or 0-3"),
            InputError::Governor => f.write_str("unknown cpu governor"),
        }
    }
}

/// The CPU speed policy in use, the ones on offer, and the CPUs it applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Governors {
    pub current: String,
    pub available: Vec<String>,
    pub online: Vec<u32>,
}

/// How many CPUs accepted a new governor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteCount {
    pub wrote: usize,
    pub failed: usize,
}

/// Refuse pid 1, whose death takes the machine down, and anything below it,
/// because kill treats 0 and negative numbers as whole groups of processes.
/// This monitor may be reniced or pinned but not killed.
pub fn check_pid(pid: i32, self_pid: u32, killing: bool) -> Result<(), PidError> {
    if pid <= 1 {
        return Err(PidError::Protected);
    }
    if killing && pid as u32 == self_pid {
        return Err(PidError::SelfProcess);
    }
    Ok(())
}

/// Nice runs from -20 (greedy) to 19 (polite).
pub fn parse_nice(text: &str) -> Result<i32, InputError> {
    let nice: i32 = text.trim().parse().map_err(|_| InputError::Nice)?;
    if (-20..=19).contains(&nice) {
        Ok(nice)
    } else {
        Err(InputError::Nice)
    }
}

/// Swappiness as a whole number from 0 to 100.
pub fn parse_swappiness(text: &str) -> Result<u8, InputError> {
    let value: u8 = text.trim().parse().map_err(|_| InputError::Swappiness)?;
    if value <= 100 {
        Ok(value)
    } else {
        Err(InputError::Swappiness)
    }
}

/// Parse `0,2` or `0-3` into CPU numbers. The size limit is checked before a
/// range is expanded, so `0-4000000000` cannot eat all memory.
pub fn parse_cpu_list(text: &str) -> Result<Vec<u32>, InputError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(InputError::Cpu);
    }
    let mut cpus = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(InputError::Cpu);
        }
        if let Some((start, end)) = part.split_once('-') {
            let start: u32 = start.trim().parse().map_err(|_| InputError::Cpu)?;
            let end: u32 = end.trim().parse().map_err(|_| InputError::Cpu)?;
            if end < start || end >= cpu_set_size() {
                return Err(InputError::Cpu);
            }
            for cpu in start..=end {
                push_cpu(&mut cpus, cpu);
            }
        } else {
            let cpu: u32 = part.parse().map_err(|_| InputError::Cpu)?;
            if cpu >= cpu_set_size() {
                return Err(InputError::Cpu);
            }
            push_cpu(&mut cpus, cpu);
        }
    }
    if cpus.is_empty() {
        Err(InputError::Cpu)
    } else {
        Ok(cpus)
    }
}

/// Every requested CPU must exist and be switched on.
pub fn require_online(cpus: &[u32], online: &[u32]) -> Result<(), InputError> {
    if cpus.is_empty() || cpus.iter().any(|cpu| !online.contains(cpu)) {
        Err(InputError::Cpu)
    } else {
        Ok(())
    }
}

/// Split the kernel's governor list, dropping anything that is not a plain word.
pub fn parse_governors(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter(|token| is_governor_token(token))
        .map(ToString::to_string)
        .collect()
}

/// CPU numbers joined with commas, for messages.
pub fn format_cpus(cpus: &[u32]) -> String {
    cpus.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Name of the two signals this tool sends.
pub fn signal_name(signal: i32) -> &'static str {
    if signal == libc::SIGKILL {
        "SIGKILL"
    } else {
        "SIGTERM"
    }
}

/// Turn a system error into a short line for the status row.
pub fn explain(err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::NotFound && err.to_string().contains("governor") {
        return "error: cpu governor unavailable".to_string();
    }
    match err.raw_os_error() {
        Some(code) if code == libc::EPERM || code == libc::EACCES => permission_denied(),
        Some(code) if code == libc::ESRCH => "error: process is gone".to_string(),
        _ => match err.kind() {
            io::ErrorKind::PermissionDenied => permission_denied(),
            io::ErrorKind::NotFound => "error: not found".to_string(),
            _ => format!("error: {err}"),
        },
    }
}

/// A handle on one exact process.
///
/// A pid is like a hotel room number: once a guest checks out, someone else
/// can get the same room. A pidfd refers to the guest. If the process exits
/// while a question is on screen, actions fail with "process is gone" instead
/// of landing on whichever process received the number next.
#[derive(Debug)]
pub struct Target {
    pub pid: i32,
    pub comm: String,
    fd: OwnedFd,
}

impl Target {
    /// Take hold of the process on a row. `start` is the start time shown with
    /// that row. If it differs, the pid was recycled since the last refresh.
    pub fn open(pid: i32, comm: &str, start: u64) -> io::Result<Target> {
        check_pid(pid, 0, false).map_err(invalid)?;
        // SAFETY: pidfd_open takes a pid and flags and returns a new file
        // descriptor or -1.
        let rc = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: rc is a new descriptor that nothing else owns. OwnedFd
        // closes it when the target is dropped.
        let fd = unsafe { OwnedFd::from_raw_fd(rc as i32) };
        if sample::read_pid(pid).is_none_or(|stat| stat.start != start) {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        Ok(Target {
            pid,
            comm: comm.to_string(),
            fd,
        })
    }

    /// Send a signal to this process and no other. Signal 0 sends nothing and
    /// only reports whether the process is still there and ours to change.
    fn signal(&self, signal: i32) -> io::Result<()> {
        // SAFETY: the descriptor is open for as long as self exists. The null
        // siginfo pointer asks for the same behaviour as plain kill.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// Ask a process to close (SIGTERM) or force it to (SIGKILL).
pub fn send_signal(target: &Target, self_pid: u32, signal: i32) -> io::Result<()> {
    check_pid(target.pid, self_pid, true).map_err(invalid)?;
    target.signal(signal)
}

/// Change scheduling priority. Lower nice means more CPU time.
pub fn renice(target: &Target, nice: i32) -> io::Result<()> {
    parse_nice(&nice.to_string()).map_err(invalid)?;
    // There is no pidfd form of setpriority, so confirm the pid is still ours
    // to use immediately before the call.
    target.signal(0)?;
    // SAFETY: pid is a positive process id and nice is in range. setpriority
    // reports failure through errno.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, target.pid as libc::id_t, nice) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Limit a process to certain CPUs.
pub fn set_affinity(target: &Target, cpus: &[u32], online: &[u32]) -> io::Result<()> {
    require_online(cpus, online).map_err(invalid)?;
    for cpu in cpus {
        if *cpu >= cpu_set_size() {
            return Err(invalid(InputError::Cpu));
        }
    }
    // As in renice, confirm the pid still means the same process.
    target.signal(0)?;
    // SAFETY: the set is a local bitset. CPU_ZERO and CPU_SET only write that
    // object, and every index is below CPU_SETSIZE. sched_setaffinity receives
    // the pointer and the size of that object; we check its return.
    let mut set = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
    let rc = unsafe {
        libc::CPU_ZERO(&mut set);
        for cpu in cpus {
            libc::CPU_SET(*cpu as usize, &mut set);
        }
        libc::sched_setaffinity(target.pid, std::mem::size_of::<libc::cpu_set_t>(), &set)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Current swappiness, shown in the confirm question.
pub fn read_swappiness() -> io::Result<u32> {
    let text = fs::read_to_string(SWAPPINESS)?;
    text.trim()
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Set swappiness until the next reboot.
pub fn write_swappiness(value: u8) -> io::Result<()> {
    parse_swappiness(&value.to_string()).map_err(invalid)?;
    fs::write(SWAPPINESS, format!("{value}\n"))
}

/// CPUs that are switched on right now.
pub fn online_cpus() -> io::Result<Vec<u32>> {
    let text = fs::read_to_string(format!("{CPU_ROOT}/online"))?;
    parse_cpu_list(&text).map_err(invalid)
}

/// Find the governor details from the first CPU that reports them.
pub fn read_governors() -> io::Result<Governors> {
    let online = online_cpus()?;
    let mut available = None;
    let mut current = None;
    for cpu in &online {
        let dir = format!("{CPU_ROOT}/cpu{cpu}/cpufreq");
        if available.is_none()
            && let Ok(text) = fs::read_to_string(format!("{dir}/scaling_available_governors"))
        {
            let list = parse_governors(&text);
            if !list.is_empty() {
                available = Some(list);
            }
        }
        if current.is_none()
            && let Ok(text) = fs::read_to_string(format!("{dir}/scaling_governor"))
        {
            let name = text.trim();
            if is_governor_token(name) {
                current = Some(name.to_string());
            }
        }
    }
    let Some(available) = available else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "cpu governor unavailable",
        ));
    };
    let Some(fallback) = available.first().cloned() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "cpu governor unavailable",
        ));
    };
    let current = current.unwrap_or(fallback);
    Ok(Governors {
        current,
        available,
        online,
    })
}

/// Set the governor on every CPU. The name must be one the kernel offered, so
/// typed text never reaches a system file. Partial success is reported.
pub fn write_governor(name: &str, online: &[u32], available: &[String]) -> io::Result<WriteCount> {
    if !available.iter().any(|governor| governor == name) || !is_governor_token(name) {
        return Err(invalid(InputError::Governor));
    }
    if online.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "cpu governor unavailable",
        ));
    }
    let mut wrote = 0;
    let mut failed = 0;
    let mut last_err = None;
    for cpu in online {
        let path = format!("{CPU_ROOT}/cpu{cpu}/cpufreq/scaling_governor");
        match fs::write(&path, format!("{name}\n")) {
            Ok(()) => wrote += 1,
            Err(err) => {
                failed += 1;
                last_err = Some(err);
            }
        }
    }
    if wrote == 0 {
        Err(last_err
            .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "cpu governor unavailable")))
    } else {
        Ok(WriteCount { wrote, failed })
    }
}

/// Add a CPU once, even if it was typed twice.
fn push_cpu(cpus: &mut Vec<u32>, cpu: u32) {
    if !cpus.contains(&cpu) {
        cpus.push(cpu);
    }
}

/// The most CPUs the kernel's fixed size set can hold.
fn cpu_set_size() -> u32 {
    libc::CPU_SETSIZE as u32
}

/// Letters, digits, and underscores only.
fn is_governor_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Wrap a rejected value as an `io::Error`.
fn invalid(err: impl fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, err.to_string())
}

/// The one message for every "you need root" case.
fn permission_denied() -> String {
    "error: permission denied, run as root to change this".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_pid_one_and_self() {
        assert_eq!(check_pid(1, 100, true), Err(PidError::Protected));
        assert_eq!(check_pid(0, 100, false), Err(PidError::Protected));
        assert_eq!(check_pid(-3, 100, true), Err(PidError::Protected));
        assert_eq!(check_pid(100, 100, true), Err(PidError::SelfProcess));
        assert_eq!(check_pid(100, 100, false), Ok(()));
        assert_eq!(check_pid(42, 100, true), Ok(()));
    }

    /// Uses a real child process: a wrong start time is refused, a signal
    /// arrives, and a handle to a finished process reports that it is gone.
    #[test]
    fn target_names_one_process() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let start = sample::read_pid(pid).unwrap().start;
        assert!(Target::open(pid, "sleep", start + 1).is_err());
        let target = Target::open(pid, "sleep", start).unwrap();
        renice(&target, 5).unwrap();
        assert_eq!(sample::read_pid(pid).unwrap().nice, 5);
        assert!(send_signal(&target, pid as u32, libc::SIGKILL).is_err());
        send_signal(&target, 0, libc::SIGKILL).unwrap();
        child.wait().unwrap();
        let gone = send_signal(&target, 0, libc::SIGKILL).unwrap_err();
        assert_eq!(gone.raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn nice_and_swappiness_bounds() {
        assert_eq!(parse_nice("-20"), Ok(-20));
        assert_eq!(parse_nice("19"), Ok(19));
        assert_eq!(parse_nice(" 0 "), Ok(0));
        assert!(parse_nice("-21").is_err());
        assert!(parse_nice("20").is_err());
        assert!(parse_nice("").is_err());
        assert!(parse_nice("x").is_err());

        assert_eq!(parse_swappiness("0"), Ok(0));
        assert_eq!(parse_swappiness("100"), Ok(100));
        assert!(parse_swappiness("101").is_err());
        assert!(parse_swappiness("-1").is_err());
        assert!(parse_swappiness("nope").is_err());
    }

    #[test]
    fn cpu_spec_and_online_check() {
        assert_eq!(parse_cpu_list("0,2").unwrap(), vec![0, 2]);
        assert_eq!(parse_cpu_list("0-3").unwrap(), vec![0, 1, 2, 3]);
        assert_eq!(parse_cpu_list("0-1,3").unwrap(), vec![0, 1, 3]);
        assert_eq!(parse_cpu_list("1,1,1").unwrap(), vec![1]);
        assert!(parse_cpu_list("3-1").is_err());
        assert!(parse_cpu_list("").is_err());
        assert!(parse_cpu_list("0,").is_err());
        assert!(parse_cpu_list("a").is_err());
        assert!(parse_cpu_list("0-1a").is_err());

        let online = [0, 1, 2];
        assert!(require_online(&[0, 2], &online).is_ok());
        assert!(require_online(&[0, 3], &online).is_err());
        assert!(require_online(&[], &online).is_err());
    }

    #[test]
    fn governors_are_plain_tokens() {
        assert_eq!(
            parse_governors("performance powersave schedutil\n"),
            vec!["performance", "powersave", "schedutil"]
        );
        assert_eq!(
            parse_governors("performance bad;name ondemand"),
            vec!["performance", "ondemand"]
        );
        assert!(parse_governors("").is_empty());
    }
}

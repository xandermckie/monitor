use std::fmt;
use std::fs;
use std::io;

const SWAPPINESS: &str = "/proc/sys/vm/swappiness";
const CPU_ROOT: &str = "/sys/devices/system/cpu";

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Governors {
    pub current: String,
    pub available: Vec<String>,
    pub online: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteCount {
    pub wrote: usize,
    pub failed: usize,
}

pub fn check_pid(pid: i32, self_pid: u32, killing: bool) -> Result<(), PidError> {
    if pid <= 1 {
        return Err(PidError::Protected);
    }
    if killing && pid as u32 == self_pid {
        return Err(PidError::SelfProcess);
    }
    Ok(())
}

pub fn parse_nice(text: &str) -> Result<i32, InputError> {
    let nice: i32 = text.trim().parse().map_err(|_| InputError::Nice)?;
    if (-20..=19).contains(&nice) {
        Ok(nice)
    } else {
        Err(InputError::Nice)
    }
}

pub fn parse_swappiness(text: &str) -> Result<u8, InputError> {
    let value: u8 = text.trim().parse().map_err(|_| InputError::Swappiness)?;
    if value <= 100 {
        Ok(value)
    } else {
        Err(InputError::Swappiness)
    }
}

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

pub fn require_online(cpus: &[u32], online: &[u32]) -> Result<(), InputError> {
    if cpus.is_empty() || cpus.iter().any(|cpu| !online.contains(cpu)) {
        Err(InputError::Cpu)
    } else {
        Ok(())
    }
}

pub fn parse_governors(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter(|token| is_governor_token(token))
        .map(ToString::to_string)
        .collect()
}

pub fn format_cpus(cpus: &[u32]) -> String {
    cpus.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

pub fn signal_name(signal: i32) -> &'static str {
    if signal == libc::SIGKILL {
        "SIGKILL"
    } else {
        "SIGTERM"
    }
}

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

pub fn send_signal(pid: i32, self_pid: u32, signal: i32) -> io::Result<()> {
    check_pid(pid, self_pid, true).map_err(invalid)?;
    // SAFETY: pid was rejected when it is init or this process. kill sends one
    // signal; a non-zero return is reported as the errno.
    let rc = unsafe { libc::kill(pid, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn renice(pid: i32, nice: i32) -> io::Result<()> {
    check_pid(pid, 0, false).map_err(invalid)?;
    parse_nice(&nice.to_string()).map_err(invalid)?;
    // SAFETY: pid is a positive process id and nice is in range. setpriority
    // reports failure through errno.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, nice) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn set_affinity(pid: i32, cpus: &[u32], online: &[u32]) -> io::Result<()> {
    check_pid(pid, 0, false).map_err(invalid)?;
    require_online(cpus, online).map_err(invalid)?;
    for cpu in cpus {
        if *cpu >= cpu_set_size() {
            return Err(invalid(InputError::Cpu));
        }
    }
    // SAFETY: the set is a local bitset. CPU_ZERO and CPU_SET only write that
    // object, and every index is below CPU_SETSIZE. sched_setaffinity receives
    // the pointer and the size of that object; we check its return.
    let mut set = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
    let rc = unsafe {
        libc::CPU_ZERO(&mut set);
        for cpu in cpus {
            libc::CPU_SET(*cpu as usize, &mut set);
        }
        libc::sched_setaffinity(pid, std::mem::size_of::<libc::cpu_set_t>(), &set)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn read_swappiness() -> io::Result<u32> {
    let text = fs::read_to_string(SWAPPINESS)?;
    text.trim()
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

pub fn write_swappiness(value: u8) -> io::Result<()> {
    parse_swappiness(&value.to_string()).map_err(invalid)?;
    fs::write(SWAPPINESS, format!("{value}\n"))
}

pub fn online_cpus() -> io::Result<Vec<u32>> {
    let text = fs::read_to_string(format!("{CPU_ROOT}/online"))?;
    parse_cpu_list(&text).map_err(invalid)
}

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

fn push_cpu(cpus: &mut Vec<u32>, cpu: u32) {
    if !cpus.contains(&cpu) {
        cpus.push(cpu);
    }
}

fn cpu_set_size() -> u32 {
    libc::CPU_SETSIZE as u32
}

fn is_governor_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn invalid(err: impl fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, err.to_string())
}

fn permission_denied() -> String {
    "error: permission denied — run as root to change this".to_string()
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

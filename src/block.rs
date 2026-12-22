//! Lasting blocks for programs and ports.
//!
//! The monitor does not have to be running for a block to hold, because the
//! kernel does the enforcing:
//!
//! * A program is blocked by removing its execute permission. Every later
//!   attempt to start it fails with "permission denied", even for root.
//! * A port is blocked by a firewall rule in a table only this tool touches.
//!
//! `/etc/monitor/blocked` records every block. It works like a coat check
//! ticket: it is written before the coat is taken, so a crash or power cut at
//! any point still leaves enough information to give the coat back.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::ports::{self, Proto};
use crate::sample;

const DIR: &str = "/etc/monitor";
/// Absolute, so a stray `nft` earlier in PATH is never run as root.
const NFT: &str = "/usr/sbin/nft";
/// Our own firewall table. Plain "monitor" is a reserved word in nft.
const TABLE: &str = "monitor_blocks";
/// The three execute permission bits: owner, group, and everyone else.
const EXEC: u32 = 0o111;
/// setuid and setgid. Files with these (sudo, su, mount) are never touched.
const SETID: u32 = 0o6000;

/// Programs that run other programs. Blocking one would break every script or
/// app built on it, not just the one on screen.
const RUNTIMES: [&str; 20] = [
    "ash", "bash", "busybox", "bun", "bwrap", "dash", "deno", "electron", "env", "fish", "gjs",
    "java", "lua", "mono", "node", "perl", "python", "ruby", "sh", "zsh",
];

/// One line of the block list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// `exec` holds the execute bits that were removed, so they can be put back.
    App {
        path: String,
        exec: u32,
    },
    Port {
        proto: Proto,
        port: u16,
    },
}

/// How an entry reads on screen.
impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Entry::App { path, .. } => write!(f, "{path}"),
            Entry::Port { proto, port } => write!(f, "{proto} port {port}"),
        }
    }
}

impl Entry {
    /// Do both entries block the same thing? The saved bits do not matter.
    fn same(&self, other: &Entry) -> bool {
        match (self, other) {
            (Entry::App { path: a, .. }, Entry::App { path: b, .. }) => a == b,
            _ => self == other,
        }
    }

    /// The form stored on disk, one entry per line.
    fn to_line(&self) -> String {
        match self {
            Entry::App { path, exec } => format!("app {exec:o} {path}\n"),
            Entry::Port { proto, port } => format!("port {proto} {port}\n"),
        }
    }

    /// The reverse of `to_line`. Anything unexpected is `None`.
    fn parse(line: &str) -> Option<Entry> {
        let mut parts = line.splitn(3, ' ');
        match (parts.next()?, parts.next()?, parts.next()?) {
            ("app", exec, path) if path.starts_with('/') => {
                let exec = u32::from_str_radix(exec, 8).ok()?;
                // Only execute bits may ever be restored from this file.
                (exec != 0 && exec & !EXEC == 0).then(|| Entry::App {
                    path: path.to_string(),
                    exec,
                })
            }
            ("port", proto, port) => Some(Entry::Port {
                proto: match proto {
                    "tcp" => Proto::Tcp,
                    "udp" => Proto::Udp,
                    _ => return None,
                },
                port: port.parse().ok()?,
            }),
            _ => None,
        }
    }
}

/// Read the block list. A missing file means nothing is blocked. One bad line
/// fails the whole read, because saving a half understood list would lose
/// the bits needed to undo a block.
fn load(dir: &Path) -> io::Result<Vec<Entry>> {
    let path = dir.join("blocked");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    text.lines()
        .enumerate()
        .map(|(i, line)| {
            Entry::parse(line).ok_or_else(|| {
                io::Error::other(format!("{} line {} is damaged", path.display(), i + 1))
            })
        })
        .collect()
}

/// Replace the block list in one step. The new copy is written and flushed
/// beside the old one, then renamed over it. Rename is atomic, so a reader or
/// a crash sees the old list or the new list, never half of one.
fn save(dir: &Path, entries: &[Entry]) -> io::Result<()> {
    let temp = dir.join("blocked.new");
    let mut file = File::create(&temp)?;
    for entry in entries {
        file.write_all(entry.to_line().as_bytes())?;
    }
    file.sync_all()?;
    fs::rename(&temp, dir.join("blocked"))?;
    // The rename itself lives in the directory, so flush that too.
    File::open(dir)?.sync_all()
}

/// Take the lock that keeps two monitors from editing the list at once. The
/// kernel drops it when the file closes, even if we crash while holding it.
fn lock(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let file = File::create(dir.join("lock"))?;
    file.try_lock()
        .map_err(|_| io::Error::other("another monitor is editing the block list"))?;
    Ok(file)
}

/// Remove or restore execute permission on one file.
fn set_exec(path: &str, exec: u32, blocked: bool) -> io::Result<()> {
    // All checks and the change go through one open file, so the path cannot
    // be swapped for another file in between. NOFOLLOW rejects a symlink and
    // NONBLOCK keeps a pipe planted at this path from hanging us.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.mode() & SETID != 0 {
        return Err(io::Error::other(format!("{path} is not a plain program")));
    }
    let mode = meta.mode() & 0o7777;
    let wanted = if blocked { mode & !EXEC } else { mode | exec };
    file.set_permissions(Permissions::from_mode(wanted))
}

/// The complete firewall script for these entries.
///
/// The hook runs just before address translation, so ports published by Docker
/// are covered. `fib daddr type` limits it to traffic meant for this machine,
/// and `ct state new` leaves replies to our own outgoing connections alone.
fn ruleset(entries: &[Entry]) -> String {
    // Create then delete, because deleting a missing table is an error.
    let mut text = format!("table inet {TABLE} {{}}\ndelete table inet {TABLE}\n");
    let rules: String = entries
        .iter()
        .filter_map(|entry| match entry {
            Entry::Port { proto, port } => Some(format!(
                "fib daddr type {{ local, broadcast, multicast }} ct state new {proto} dport {port} reject\n"
            )),
            Entry::App { .. } => None,
        })
        .collect();
    if !rules.is_empty() {
        text += &format!(
            "table inet {TABLE} {{\nchain blocked {{\ntype filter hook prerouting priority -150; policy accept;\n{rules}}}\n}}\n"
        );
    }
    text
}

/// Load the firewall rules. nft applies a script as one transaction: all of it
/// takes effect or none of it does. Other firewall tables are not touched.
fn sync_ports(entries: &[Entry]) -> io::Result<()> {
    let mut child = Command::new(NFT)
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(nft_missing)?;
    // Taking stdin closes it at the end of this block, so nft sees the end.
    // A write error means nft already quit, and its exit status says why.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(ruleset(entries).as_bytes());
    }
    let output = child.wait_with_output()?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!(
        "nft: {}",
        text.lines().next().unwrap_or("failed")
    )))
}

/// Turn a bare "not found" into something the user can act on.
fn nft_missing(err: io::Error) -> io::Error {
    if err.kind() == io::ErrorKind::NotFound {
        io::Error::other("nft is missing, install the nftables package")
    } else {
        err
    }
}

/// Block something now and remember it.
pub fn block(entry: &Entry) -> io::Result<()> {
    let dir = Path::new(DIR);
    let _lock = lock(dir)?;
    let mut entries = load(dir)?;
    let known = entries.iter().any(|old| old.same(entry));
    if !known {
        // Record first, act second. See the coat check note at the top.
        entries.push(entry.clone());
        save(dir, &entries)?;
    }
    let result = match entry {
        Entry::App { path, exec } => set_exec(path, *exec, true),
        Entry::Port { .. } => sync_ports(&entries),
    };
    // It did not take effect, so do not leave a false record behind.
    if result.is_err() && !known {
        entries.pop();
        save(dir, &entries)?;
    }
    result
}

/// Undo a block, then forget it. The record goes last for the same reason it
/// was written first.
pub fn unblock(entry: &Entry) -> io::Result<()> {
    let dir = Path::new(DIR);
    let _lock = lock(dir)?;
    let mut entries = load(dir)?;
    entries.retain(|old| !old.same(entry));
    match entry {
        Entry::App { path, exec } => match set_exec(path, *exec, false) {
            // Uninstalled since then, so there is nothing to give back.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        },
        Entry::Port { .. } => sync_ports(&entries)?,
    }
    save(dir, &entries)
}

/// Put every recorded block back in force. Run at boot, because firewall rules
/// live in memory, and after package upgrades, because a new copy of a program
/// arrives with its execute permission set. Returns one message per failure
/// so that a single bad entry does not stop the rest.
pub fn apply() -> io::Result<Vec<String>> {
    let dir = Path::new(DIR);
    let entries = load(dir)?;
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let _lock = lock(dir)?;
    // Read again now that nobody else can be editing.
    let entries = load(dir)?;
    let mut failed = Vec::new();
    if entries.iter().any(|e| matches!(e, Entry::Port { .. }))
        && let Err(err) = sync_ports(&entries)
    {
        failed.push(format!("ports: {err}"));
    }
    for entry in &entries {
        if let Entry::App { path, exec } = entry
            && let Err(err) = set_exec(path, *exec, true)
            && err.kind() != io::ErrorKind::NotFound
        {
            failed.push(format!("{path}: {err}"));
        }
    }
    Ok(failed)
}

/// Each block with whether it is really in force, asked of the system rather
/// than assumed from the list.
pub fn list() -> io::Result<Vec<(Entry, &'static str)>> {
    let entries = load(Path::new(DIR))?;
    // Reading the firewall needs root. `None` means we could not look.
    let mut rules = None;
    if entries.iter().any(|e| matches!(e, Entry::Port { .. })) && is_root() {
        rules = Command::new(NFT)
            .args(["list", "table", "inet", TABLE])
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
    }
    Ok(entries
        .into_iter()
        .map(|entry| {
            let state = match &entry {
                Entry::App { path, .. } => match fs::metadata(path) {
                    Ok(meta) if meta.mode() & EXEC == 0 => "active",
                    Ok(_) => "not active",
                    Err(err) if err.kind() == io::ErrorKind::NotFound => "not installed",
                    Err(_) => "unknown",
                },
                Entry::Port { proto, port } => match &rules {
                    Some(text) if text.contains(&format!("{proto} dport {port} reject")) => {
                        "active"
                    }
                    Some(_) => "not active",
                    None => "unknown, needs root",
                },
            };
            (entry, state)
        })
        .collect())
}

/// Blocks change files and the firewall for everyone, so they need root.
pub fn is_root() -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Is this program a shared runtime? Version suffixes are ignored, so
/// `python3.14` and `electron39` both match.
fn is_runtime(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let name = name.trim_end_matches(|ch: char| ch.is_ascii_digit() || ch == '.' || ch == '-');
    RUNTIMES.contains(&name) || name.starts_with("ld-linux")
}

/// A process holding both the display hardware and the input devices is the
/// desktop itself. Ordinary apps are given neither directly.
fn is_desktop(links: &[String]) -> bool {
    let holds = |prefix: &str| links.iter().any(|link| link.starts_with(prefix));
    holds("/dev/dri/card") && holds("/dev/input/event")
}

/// The real user id of a process. The owner of `/proc/<pid>` is not used,
/// because sandboxed browser processes show up there as root.
fn real_uid(pid: i32) -> Option<u32> {
    let text = fs::read(format!("/proc/{pid}/status")).ok()?;
    String::from_utf8_lossy(&text)
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// This process and everything that started it: shell, sudo, terminal, login.
fn ancestors() -> HashSet<i32> {
    let mut seen = HashSet::new();
    let mut pid = std::process::id() as i32;
    // `insert` is false on a repeat, so this ends even if the data is odd.
    while pid > 0 && seen.insert(pid) {
        pid = sample::read_pid(pid).map_or(0, |stat| stat.ppid);
    }
    seen
}

/// Would blocking the program behind `pid` hurt the system or this session?
fn is_vital(pid: i32, ancestors: &HashSet<i32>) -> bool {
    // Below 1000 are system accounts. From 61184 up are systemd's temporary
    // service accounts. An unreadable id is treated as vital.
    pid <= 1
        || ancestors.contains(&pid)
        || !real_uid(pid).is_some_and(|uid| (1000..61184).contains(&uid))
        // GNOME and KDE place their own parts in session.slice.
        || fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .is_ok_and(|text| text.contains("/session.slice/"))
        || is_desktop(&ports::fd_links(pid))
}

/// Work out what blocking a running process means, or explain the refusal.
/// The goal is that no block can stop you logging in and undoing it.
pub fn app_entry(pid: i32, all_pids: &[i32]) -> Result<Entry, String> {
    if !is_root() {
        return Err("blocking needs root, start with sudo".to_string());
    }
    let link = format!("/proc/{pid}/exe");
    let path = fs::read_link(&link).map_err(|_| "this process has no program file".to_string())?;
    let live = fs::metadata(&link).map_err(|err| err.to_string())?;
    // The path is only words. Compare device and inode to be sure the file
    // there is the one running, not a container's or an upgraded copy.
    let same_file = |meta: &fs::Metadata| (meta.dev(), meta.ino()) == (live.dev(), live.ino());
    if !fs::symlink_metadata(&path).is_ok_and(|disk| same_file(&disk)) {
        return Err("program is in a container or was replaced on disk".to_string());
    }
    let path = path
        .to_str()
        .filter(|text| !text.contains('\n'))
        .ok_or_else(|| "program path is not plain text".to_string())?
        .to_string();
    let exec = live.mode() & EXEC;
    if exec == 0 {
        return Err(format!("{path} is already blocked"));
    }
    if live.mode() & SETID != 0 {
        return Err(format!("{path} is a system program"));
    }
    if is_runtime(&path) {
        return Err(format!("{path} is shared by many programs"));
    }
    // Check every process running this file, not only the selected one.
    let ancestors = ancestors();
    let vital = all_pids.iter().any(|other| {
        fs::metadata(format!("/proc/{other}/exe")).is_ok_and(|meta| same_file(&meta))
            && is_vital(*other, &ancestors)
    });
    if vital {
        return Err(format!("{path} is in use by the system or this session"));
    }
    Ok(Entry::App { path, exec })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh empty directory for one test.
    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("monitor-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn app(path: &str) -> Entry {
        Entry::App {
            path: path.to_string(),
            exec: 0o111,
        }
    }

    #[test]
    fn list_survives_a_round_trip() {
        let dir = temp_dir("list");
        assert!(load(&dir).unwrap().is_empty());
        let entries = vec![
            app("/opt/My App/run me"),
            Entry::Port {
                proto: Proto::Udp,
                port: 5353,
            },
        ];
        save(&dir, &entries).unwrap();
        assert_eq!(load(&dir).unwrap(), entries);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn damaged_list_is_refused_not_dropped() {
        let dir = temp_dir("damaged");
        fs::write(dir.join("blocked"), "port tcp 80\ngarbage\n").unwrap();
        assert!(load(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
        for line in [
            "",
            "app 111 relative",
            "app 4755 /bin/x",
            "app 0 /bin/x",
            "port tcp 70000",
            "port tcp 80; flush ruleset",
            "port icmp 1",
        ] {
            assert_eq!(Entry::parse(line), None, "{line}");
        }
    }

    #[test]
    fn exec_bits_go_and_come_back() {
        let dir = temp_dir("exec");
        let path = dir.join("tool");
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o754)).unwrap();
        let text = path.to_str().unwrap();
        let mode = || fs::metadata(&path).unwrap().mode() & 0o7777;
        set_exec(text, 0o110, true).unwrap();
        assert_eq!(mode(), 0o644);
        set_exec(text, 0o110, false).unwrap();
        assert_eq!(mode(), 0o754);
        // setuid programs and symlinks are refused.
        fs::set_permissions(&path, Permissions::from_mode(0o4755)).unwrap();
        assert!(set_exec(text, 0o111, true).is_err());
        let link = dir.join("link");
        std::os::unix::fs::symlink("/bin/true", &link).unwrap();
        assert!(set_exec(link.to_str().unwrap(), 0o111, true).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_one_editor_at_a_time() {
        let dir = temp_dir("lock");
        let held = lock(&dir).unwrap();
        assert!(lock(&dir).is_err());
        drop(held);
        assert!(lock(&dir).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shared_and_desktop_programs_are_recognised() {
        for path in [
            "/usr/bin/python3.14",
            "/usr/lib/electron39/electron",
            "/usr/bin/bash",
        ] {
            assert!(is_runtime(path), "{path}");
        }
        assert!(!is_runtime("/usr/lib/firefox/firefox"));
        let links = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(is_desktop(&links(&["/dev/dri/card1", "/dev/input/event3"])));
        assert!(!is_desktop(&links(&[
            "/dev/dri/renderD128",
            "/dev/input/event3"
        ])));
    }

    #[test]
    fn this_session_is_vital() {
        let ancestors = ancestors();
        assert!(is_vital(std::process::id() as i32, &ancestors));
        assert!(is_vital(1, &ancestors));
    }

    #[test]
    fn rules_cover_ports_only() {
        assert!(!ruleset(&[app("/x")]).contains("chain"));
        let port = Entry::Port {
            proto: Proto::Tcp,
            port: 8080,
        };
        assert!(ruleset(&[port]).contains("tcp dport 8080 reject"));
    }
}

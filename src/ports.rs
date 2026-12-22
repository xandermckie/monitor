//! Open ports: which sockets are listening, and which process owns each one.
//!
//! The kernel keeps two lists that do not mention each other. `/proc/net/*`
//! knows ports and socket inodes. `/proc/<pid>/fd` knows processes and socket
//! inodes. The inode is the shared key, so this file is a small database join.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Transport protocol. Written in lowercase, which is also what nft expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

impl fmt::Display for Proto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
        })
    }
}

/// One open port. `pid` is `None` when we may not look inside the owner,
/// which is normal for other users' processes without root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub proto: Proto,
    pub addr: IpAddr,
    pub port: u16,
    pub inode: u64,
    pub pid: Option<i32>,
}

/// Decode the kernel's hex address. Each 32 bit word is printed in the CPU's
/// own byte order, so `to_ne_bytes` puts the bytes back in network order.
fn parse_addr(hex: &str) -> Option<IpAddr> {
    let word = |i: usize| {
        let part = hex.get(i * 8..i * 8 + 8)?;
        Some(u32::from_str_radix(part, 16).ok()?.to_ne_bytes())
    };
    match hex.len() {
        8 => Some(Ipv4Addr::from(word(0)?).into()),
        32 => {
            let mut bytes = [0_u8; 16];
            for (i, chunk) in bytes.chunks_exact_mut(4).enumerate() {
                chunk.copy_from_slice(&word(i)?);
            }
            Some(Ipv6Addr::from(bytes).into())
        }
        _ => None,
    }
}

/// Parse one row of `/proc/net/tcp` or friends. Returns `None` for the header,
/// for damaged rows, and for sockets that are not waiting for traffic.
fn parse_row(line: &str, proto: Proto) -> Option<Port> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let (addr, port) = fields.get(1)?.split_once(':')?;
    // 0A is TCP LISTEN. UDP has no listen state, so 07 (unconnected) is the
    // closest match: a socket that accepts packets from anyone.
    let open = match proto {
        Proto::Tcp => "0A",
        Proto::Udp => "07",
    };
    if *fields.get(3)? != open {
        return None;
    }
    Some(Port {
        proto,
        addr: parse_addr(addr)?,
        port: u16::from_str_radix(port, 16).ok()?,
        inode: fields.get(9)?.parse().ok()?,
        pid: None,
    })
}

/// Pull the inode out of an fd link such as `socket:[12345]`.
fn socket_inode(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

/// Where each open file descriptor of a process points. Empty when the process
/// is gone or private to another user.
pub fn fd_links(pid: i32) -> Vec<String> {
    let Ok(dir) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .map(|link| link.to_string_lossy().into_owned())
        .collect()
}

/// Every open port, sorted by number. `pids` are the processes to search for
/// owners, in ascending order so a parent wins over a child that inherited
/// the same socket.
pub fn read_ports(pids: &[i32]) -> io::Result<Vec<Port>> {
    let mut ports = Vec::new();
    for (file, proto) in [
        ("tcp", Proto::Tcp),
        ("tcp6", Proto::Tcp),
        ("udp", Proto::Udp),
        ("udp6", Proto::Udp),
    ] {
        match fs::read_to_string(format!("/proc/net/{file}")) {
            Ok(text) => ports.extend(text.lines().filter_map(|line| parse_row(line, proto))),
            // The v6 files do not exist when IPv6 is switched off.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    let mut owners = HashMap::new();
    for pid in pids {
        for inode in fd_links(*pid).iter().filter_map(|link| socket_inode(link)) {
            owners.entry(inode).or_insert(*pid);
        }
    }
    for port in &mut ports {
        port.pid = owners.get(&port.inode).copied();
    }
    ports.sort_by_key(|port| (port.port, port.addr, port.inode));
    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_open_ports() {
        let listen = "0: 0100007F:1F90 00000000:0000 0A 0:0 00:0 0 1000 0 4242 1 x";
        let port = parse_row(listen, Proto::Tcp).unwrap();
        assert_eq!((port.port, port.inode), (8080, 4242));
        // Same row, but as an established connection.
        assert!(parse_row(&listen.replace(" 0A ", " 01 "), Proto::Tcp).is_none());
        assert!(parse_row("sl local_address rem_address st", Proto::Tcp).is_none());
        assert!(parse_row("", Proto::Udp).is_none());
    }

    // The kernel prints native byte order, so these literals are little endian.
    #[cfg(target_endian = "little")]
    #[test]
    fn decodes_addresses() {
        assert_eq!(parse_addr("0100007F").unwrap().to_string(), "127.0.0.1");
        let v6 = parse_addr("00000000000000000000000001000000").unwrap();
        assert_eq!(v6.to_string(), "::1");
        assert!(parse_addr("nothex!!").is_none());
        assert!(parse_addr("01").is_none());
    }

    #[test]
    fn reads_socket_links() {
        assert_eq!(socket_inode("socket:[77]"), Some(77));
        assert_eq!(socket_inode("/dev/null"), None);
        assert_eq!(socket_inode("socket:[]"), None);
    }

    /// End to end: open a real port and find this process as its owner.
    #[test]
    fn finds_our_own_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let number = listener.local_addr().unwrap().port();
        let me = std::process::id() as i32;
        let ports = read_ports(&[me]).unwrap();
        assert!(ports.iter().any(|p| p.port == number && p.pid == Some(me)));
    }
}

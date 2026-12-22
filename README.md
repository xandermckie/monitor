# monitor

A light terminal monitor for Linux: processes, open ports, and lasting blocks. It reads `/proc` and `/sys` once a second. Nothing on the system changes until you press `y`.

![Blocking a program and a port in monitor, then failing to reopen the program](docs/demo.gif)

The demo blocks a program, closes it, blocks a port, then quits and tries to start the program again. The kernel refuses, because blocks hold while the monitor is closed.

```
cargo run --release
```

Blocking, the CPU governor, swappiness, and other users' processes and ports need root:

```
sudo ./target/release/monitor
```

Process cpu is the percent of one core, so one busy core reads as about 100. The `cpu` figure on the top row is the whole machine. Cpu stays blank until the second sample.

## Keys

`tab` moves between the three screens. `j` `k` or the arrows move. `y` confirms, `n` or `Esc` cancels, `q` or Ctrl-C quits.

Processes:

- `c` sorts by cpu or memory.
- `K` asks a process to close (SIGTERM). `X` forces it (SIGKILL). Pid 1 and this process are refused.
- `b` blocks the program from starting again.
- `n` sets nice, from -20 to 19. `p` pins cpus, as `0,2` or `0-3`.
- `g` sets the cpu governor. `s` sets swappiness, from 0 to 100.

Ports:

- `b` blocks the port. `K` and `X` close the process that owns it.

Blocked:

- `u` lifts a block. The state column shows whether each block is really in force.

## How blocks work

A blocked program loses its execute permission, so nothing can start it, root included. A blocked port gets a firewall rule that refuses new connections. A program can still open that port, but nothing can reach it. Blocks apply to every user, and they hold while the monitor is closed. Blocking does not close what is already open, so press `b` and then `K`.

Shells, runtimes like python and electron, system services, and anything your current session depends on are refused. For a systemd service use `systemctl mask`. For a Flatpak use `flatpak mask` or uninstall it.

The list is kept in `/etc/monitor/blocked`. To undo a program block by hand, run `sudo chmod +x` on its path and delete its line.

## Keep blocks after reboots and upgrades

Firewall rules are lost at reboot, and a package upgrade brings a fresh copy of a blocked program. These two files put the blocks back:

```
sudo pacman -S --needed nftables
cargo build --release
sudo install -Dm755 target/release/monitor /usr/local/bin/monitor
sudo install -Dm644 contrib/monitor-blocks.service /etc/systemd/system/monitor-blocks.service
sudo install -Dm644 contrib/90-monitor-blocks.hook /etc/pacman.d/hooks/90-monitor-blocks.hook
sudo systemctl enable monitor-blocks.service
```

Before uninstalling the monitor, lift every block on the blocked screen.

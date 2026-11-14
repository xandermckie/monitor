# monitor

A quiet Linux process monitor for the terminal. It reads `/proc` and `/sys` once a second. A kill, renice, cpu pin, governor change, or swappiness change waits until you press `y`.

```
cargo run --release
```

The CPU governor, swappiness, and other users' processes need root:

```
sudo ./target/release/monitor
```

Process cpu is the percent of one core, so one busy core reads as about 100. The `cpu` figure on the top row is the whole machine. Cpu stays blank until the second sample.

## Keys

- `j` `k` or the arrows move. `c` sorts by cpu or memory.
- `K` sends SIGTERM. `X` sends SIGKILL. Pid 1 and this process are refused.
- `n` sets nice, from -20 to 19. `p` pins cpus, as `0,2` or `0-3`.
- `g` sets the cpu governor. `s` sets swappiness, from 0 to 100.
- `y` confirms. `n` or `Esc` cancels.
- `q` quits. Ctrl-C quits too.

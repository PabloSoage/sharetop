# sharetop

**A tiny web monitor for shared Linux servers.** One page that answers the question a shared box always raises: *who is
using how much?* CPU, memory, swap, GPU and disk, broken down by person, by environment (Docker Compose project,
Testcontainers, kind cluster…) and by process, live and over the last hours.

It is a single ~2 MB Rust binary that takes around 25 MB of RAM and a fraction of a core. There is no Prometheus,
Grafana or exporter stack to run, and no agent per container. It reads `/proc`, the cgroup v2 tree, the Docker socket
and NVML directly.

```text
Overview      CPU, memory, swap, memory pressure, GPU, disk and network, with history, and alerts
Owners        each person's share of memory, swap, CPU, GPU memory and disk, now and over time
Environments  Compose projects, Testcontainers, kind clusters and loose containers, with owner and usage
GPU           per GPU: utilisation, memory, temperature, power, and which process or container uses it (nvitop-like)
Processes     an htop-like table, attributed to an owner and a container
Status        small files you want on the page: lock holders, queue state, notes
Disk          disk by owner and by folder, plus Docker images, volumes and build cache
```

## Why

A team sharing one powerful machine (a GPU workstation, a CI box, a lab server) needs to know whether there is room
for one more job, and whose job to ask about when there is not. `htop` shows processes, not people. `docker stats` shows
containers, not who started them. A full Prometheus + Grafana + cAdvisor + node exporter + GPU exporter stack answers
it, but it is five services and around a gigabyte of memory to look after. sharetop answers just that question, cheaply.

## Quick start

On the server, with Docker:

```bash
git clone https://github.com/PabloSoage/sharetop && cd sharetop
cp sharetop.example.toml sharetop.toml      # optional: edit owners, names and alerts
docker compose up -d --build
```

It listens on the server's loopback, `127.0.0.1:8099`. From your laptop:

```bash
ssh -N -L 8099:127.0.0.1:8099 your-server
open http://localhost:8099
```

No GPU, or no NVIDIA Container Toolkit? Remove the `deploy` and `environment` blocks from `compose.yaml`. sharetop
simply shows no GPU tab content then.

The same thing with plain `docker run`:

```bash
docker build -t sharetop .
docker run -d --name sharetop --restart unless-stopped \
  --pid=host --network host --cgroupns host --read-only \
  --cap-drop ALL --cap-add SYS_PTRACE --cap-add DAC_READ_SEARCH \
  --memory 256m --cpus 1 --label owner=system \
  --gpus all -e NVIDIA_DRIVER_CAPABILITIES=utility \
  -v /sys/fs/cgroup:/sys/fs/cgroup:ro -v /var/run/docker.sock:/var/run/docker.sock \
  -v /home:/host/home:ro -v /etc/passwd:/host/etc/passwd:ro -v /etc/hostname:/host/etc/hostname:ro \
  -v "$PWD/sharetop.toml":/etc/sharetop/sharetop.toml:ro \
  sharetop --bind 127.0.0.1:8099
```

## How ownership is decided

Everything sharetop measures is attributed to an **owner**, usually a person. In order of precedence:

1. **A label on the container**, `owner=<name>` by default (`owner_label` in the configuration).
2. **A mapping in the configuration**, by Compose project, by container name prefix, or by kind cluster.
3. **Where a Compose project was started from.** `/home/alice/stack` belongs to `alice`.
4. **For processes outside containers, the Linux account that runs them.** System accounts (uid below `uid_min`) are
   `system`.

Testcontainers are grouped as one environment and owned by `testcontainers` unless a label or mapping says otherwise.

**Shared accounts.** Some teams log several people into one account. List those accounts in `shared_accounts` and
sharetop goes one level deeper: inside `/home/lab`, the folder a process runs from or a project was started from
decides the owner (`/home/lab/alice-experiments/…` → `lab/alice-experiments`). `[folders]` maps those folders to people.

## Configuration

Optional. Without a file, every Linux account is its own owner. See
[`sharetop.example.toml`](sharetop.example.toml) for every key with comments. In short:

```toml
shared_accounts = ["lab"]
owner_label = "owner"

[display_names]
alice = "Alice"

[folders]                      # "<shared account>/<folder>" = "<owner>"
"lab/alice-experiments" = "alice"

[containers]                   # "<name prefix>" = "<owner>", or "kind:<cluster>" = "<owner>"
"bob-" = "bob"

[projects]                     # "<compose project>" = "<owner>"
"ml-stack" = "bob"

[alerts]
memory_pressure_pct = 20
disk_used_pct = 90

[[status_files]]               # shown in the Status tab
title = "GPU reservation"
path = "/home/lab/gpu.lock"

[access]                       # who may connect from other machines (see Security)
allow = ["192.168.1.0/24"]
user = "team"
password_hash = "$argon2id$…"  # sharetop hash < password-file
```

The file is re-read every 30 seconds, except `[access]`, which is read at start.

Command-line options:

```text
--bind ADDR:PORT       where to listen (default 127.0.0.1:8099)
--config FILE          configuration (default /etc/sharetop/sharetop.toml)
--host-root DIR        where the host's /home and /etc/passwd are mounted (default /host; use / outside a container)
--sample-secs N        live sampling period (default 2)
--history-hours N      in-memory history (default 24)
--disk-hours N         disk breakdown period (default 6)
```

## What it measures, and how

| Figure | Source |
|---|---|
| CPU, load, memory, swap | `/proc/stat`, `/proc/loadavg`, `/proc/meminfo` |
| Memory pressure | `/proc/pressure/memory` (PSI): the share of time tasks stalled waiting for memory. It shows a box thrashing before it freezes. |
| Per-container memory, swap, CPU | the container's cgroup: `memory.stat` (`anon`), `memory.swap.current`, `cpu.stat` |
| Per-process memory, swap, CPU | `/proc/<pid>/status` (`RssAnon`, `VmSwap`) and `/proc/<pid>/stat` |
| Container names and labels | the Docker API over its socket, every 10 seconds |
| GPU | NVML: utilisation, memory, temperature, power, fan, and per-process memory |
| Disk | `statvfs`, `du` on every home (at `nice 19` and `ionice -c3`), and Docker's `/system/df` |
| Network, disk I/O | `/proc/net/dev` (physical interfaces), `/proc/diskstats` (whole disks) |

Memory means anonymous memory, what processes actually hold, not the page cache. The page cache is shown apart, as the
kernel gives it back when needed.

## Security

- **It never reads process command lines or environments.** They routinely carry passwords and tokens. Processes are
  shown by name (`comm`) only.
- **It listens on loopback by default**, and anyone on the host itself, or coming through an SSH tunnel, gets in. To
  open it to other machines, bind it elsewhere (`--bind 0.0.0.0:8099`) and say who may connect in `[access]`:
  networks (`allow`), and optionally a user and password (`user`, `password_hash`). Anything else gets a 403. Only an
  argon2 hash of the password is stored; make it with `sharetop hash < password-file`. The browser asks once and
  remembers it.
- **The password travels in clear over plain HTTP** (HTTP Basic). Do not reuse a password that matters elsewhere,
  or put sharetop behind a reverse proxy with TLS.
- **It changes nothing on the host.** The container runs read-only, with every capability dropped except
  `SYS_PTRACE` and `DAC_READ_SEARCH`. The first reads which folder another user's process runs from; the second walks
  every home for the disk breakdown. Homes, `/etc/passwd` and cgroups are mounted read-only.
- **The Docker socket is the exception.** Whoever controls the socket controls the host. sharetop only issues `GET`
  requests on it, but if that worries you, put a read-only Docker socket proxy in front of it.

## API

| Endpoint | |
|---|---|
| `GET /api/now` | the latest sample, as JSON |
| `GET /api/stream` | the same, pushed as Server-Sent Events at every sample |
| `GET /api/history` | the in-memory history: one point every 10 seconds |
| `GET /api/disk` | the latest disk breakdown, or `null` until the first one is ready |

## Building from source

```bash
cargo build --release          # target/release/sharetop
cargo test
```

It needs stable Rust and runs on Linux only. Outside a container, run it as root with `--host-root /`. NVML is loaded
at run time, so the binary also starts on machines without an NVIDIA driver.

## Requirements and limits

- Linux with cgroup v2 (any current distribution). Both Docker cgroup drivers (`systemd` and `cgroupfs`) are supported.
- Docker is optional. Without it, the Environments tab is empty and everything else works.
- NVIDIA GPUs only, through NVML.
- History lives in memory and restarts with the process.

## Support

This is made in spare time and given away. If it is useful to you, you can
[buy me a coffee on Ko-fi](https://ko-fi.com/pablosoage) or
[sponsor me on GitHub](https://github.com/sponsors/PabloSoage). Nothing is locked behind it.

[![Ko-fi](https://img.shields.io/badge/Ko--fi-FF6433?style=for-the-badge&logo=kofi&logoColor=white)](https://ko-fi.com/pablosoage)
[![GitHub Sponsors](https://img.shields.io/badge/GitHub_Sponsors-EA4AAA?style=for-the-badge&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/PabloSoage)

## License

[MIT](LICENSE)

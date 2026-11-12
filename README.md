# nodemutex

A dead-simple exclusive access queue for a single machine. Think slurm, but for one node.

A server holds a FIFO queue. Clients connect, wait their turn, get exclusive access, run their command, and release. If a job crashes (even `SIGKILL`), the server detects the socket disconnect and immediately grants to the next waiter.

## Usage

```bash
# Run a command with exclusive access (waits if someone else has the lock):
nodemutex ./train.py --epochs 100

# Or with explicit separator:
nodemutex -- ./benchmark --size 4096

# Key the queue by resource name — distinct names don't block each other:
nodemutex -r db-migrations -- alembic upgrade head

# Acquire immediately, or exit 75 without queueing or running the command:
nodemutex --try-lock -r archerd -- ./run-game
# A try request also refuses when the resource has queued waiters, and while
# memory use is above the threshold unless that job passed --nomem.
# Other errors remain distinct from the busy result.

# Reserve one slot from a candidate pool — server picks the first one that's
# free, otherwise queues until one frees. Chosen slot is exported to the child
# command as $NODEMUTEX_SLOT plus any -e VAR you ask for:
nodemutex -r intel \
  --slot level_zero:0,level_zero:1 \
  -e ONEAPI_DEVICE_SELECTOR \
  -- ./train.py     # $NODEMUTEX_SLOT == $ONEAPI_DEVICE_SELECTOR == "level_zero:0" (or :1)

nodemutex -r nvidia --slot cuda:0,cuda:1,cuda:2,cuda:3 -e CUDA_VISIBLE_DEVICES -- python train.py

# Hold the granted GPU in high performance mode for the lifetime of the command.
# Supported slot prefixes are level_zero:N, cuda:N/nvidia:N, and rocm:N/hip:N/amd:N.
nodemutex -r intel \
  --slot level_zero:0 \
  --max-performance \
  -- ./bench

# See who's running, who's queued, and current memory use:
nodemutex status
nodemutex status --resource intel

# Start this job even when memory use is above the threshold:
nodemutex --nomem -- ./must-run-now
```

The default resource name is `default`. Set it via `--resource NAME` / `-r NAME`,
or with the `NODEMUTEX_RESOURCE` environment variable. A single server hosts
many independent FIFO queues — one per resource name.

Within a resource, you can either take an **exclusive** lock on the whole
resource (no `--slot`) or reserve one **slot** from a candidate list. Slot names
are arbitrary strings (`0`, `level_zero:0`, `cuda:1`, `/dev/ttyUSB0`). Conflict
rules: an exclusive holder blocks everything; a slot holder blocks only the same
slot. The FIFO scan grants the first runnable waiter, so a "slot 0 only" waiter
will not park a "slot 1" waiter behind it.

`--max-performance` is Linux-oriented and daemon-owned: Intel Level Zero slots
are pinned through Xe sysfs `min_freq/max_freq`, NVIDIA slots are pinned with
`nvidia-smi -lgc`, and AMD slots use `rocm-smi --setperflevel high`. Previous
settings are restored when the client disconnects. `--sysfs-freq
BDF,TILE,GT,MIN,MAX` remains available as a narrow Intel escape hatch; the
server constructs the sysfs path itself and does not accept arbitrary paths.
The installed service grants `CAP_DAC_OVERRIDE` to `nodemutex` so the daemon can
write root-owned sysfs frequency files without making benchmark commands
privileged.

## Memory gate

The server does not start a queued job while more than 80% of memory is in use. "In use" is total physical memory minus memory the OS still reports as available (Linux `MemAvailable`, including a cgroup limit when one is set). The job stays queued until usage is at or below the threshold. A job that passes `--nomem` is started anyway. A memory hold does not block a later job that can run, including one passed `--nomem`.

```bash
# Server default is 80. This sets it to 75:
nodemutex server --mem-threshold 75

# Or, for the systemd service, without changing the unit command:
# Environment=NODEMUTEX_MEM_THRESHOLD=75

# This job waits until usage is at or below 50%, even if the server default is higher:
nodemutex --mem-threshold 50 -- ./careful-job
```

`--mem-threshold` takes an integer percent from 0 to 100. On a job, it overrides the server value for that job only. Restart a server that was started before this flag existed; an old server grants jobs without checking memory.

## Install

```bash
./install.sh
```

On Linux with `systemd`, this builds the release binary, installs it to `/usr/local/bin/nodemutex`, and enables a system-wide service.
The installer also applies `setcap cap_dac_override+ep /usr/local/bin/nodemutex`
when `setcap` is available.

For other platforms, build normally and start the server yourself:

```bash
cargo build --release
./target/release/nodemutex server
```

The CLI stays the same on every platform:

- Linux, macOS, FreeBSD, and Linux containers use Unix domain sockets.
- Windows uses a loopback TCP listener internally.
- Users still run the same commands: `nodemutex server`, `nodemutex status`, and `nodemutex -- CMD ...`.

## Platform Defaults

- Linux prefers `/run/nodemutex/nodemutex.sock` when that service directory exists.
- Linux without `/run/nodemutex` falls back to `$XDG_RUNTIME_DIR/nodemutex/nodemutex.sock` when available, otherwise `/tmp/nodemutex/nodemutex.sock`.
- macOS and FreeBSD use `/tmp/nodemutex/nodemutex.sock`.
- Windows uses `127.0.0.1:45231`.

Overrides:

- Unix: set `NODEMUTEX_SOCK`
- Windows: set `NODEMUTEX_ADDR`

## Binaries

GitHub Actions builds release archives for Linux, macOS, and Windows on tagged releases. Download the matching asset from the repository's Releases page.

## How it works

- **Server** listens on a local transport and maintains a FIFO queue of clients.
- **Client** connects, sends a label, and blocks until the server writes `GRANT`.
- The server also waits to grant while memory use is above the threshold, unless that job passed `--nomem`.
- When the client's command exits (or crashes), the socket closes, the server detects EOF, and grants to the next waiter when memory allows it.

No external dependencies — pure Rust standard library.

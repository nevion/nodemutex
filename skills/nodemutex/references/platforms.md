# Platform Notes

Load this file only when you need endpoint defaults, resource/slot details, or platform-specific command patterns.

## Default endpoints

- Linux: prefer `/run/nodemutex/nodemutex.sock` when that directory exists; otherwise use `$XDG_RUNTIME_DIR/nodemutex/nodemutex.sock` or `/tmp/nodemutex/nodemutex.sock`
- macOS and FreeBSD: `/tmp/nodemutex/nodemutex.sock`
- Windows: `127.0.0.1:45231`

Endpoint overrides:

- Unix: `NODEMUTEX_SOCK=/path/to/socket`
- Windows: `NODEMUTEX_ADDR=host:port`

## Resources and slots

A single server hosts many independent FIFO queues, keyed by **resource** name. Within a resource you can hold the whole resource exclusively, or reserve one **slot** from a candidate list.

Selecting a resource:

- CLI: `nodemutex --resource NAME -- CMD ...` (or `-r NAME`). Default: `default`.
- Env: `NODEMUTEX_RESOURCE=NAME` (CLI flag wins).

Reserving one of several slots:

- CLI: `--slot A,B,C` (comma-separated) or `--slot A --slot B` (repeated). Server picks the first listed name that is currently free; otherwise queues until one frees.
- The chosen slot is exported as `NODEMUTEX_SLOT` in the child env.
- Add `-e VAR_NAME` (repeatable) to also export `VAR_NAME=<chosen_slot>`. Common: `-e ONEAPI_DEVICE_SELECTOR`, `-e CUDA_VISIBLE_DEVICES`, `-e HIP_VISIBLE_DEVICES`.
- Without `--slot`, the lock is exclusive over the whole resource and `NODEMUTEX_SLOT` is not set.

Status:

- `nodemutex status` lists all active resources, holders (with their slot or `[exclusive]` tag), and waiters (with their candidate slot list).
- `nodemutex status --resource NAME` shows just one.

Constraints:

- Resource and slot names: non-empty, no control characters, no newlines, max 256 bytes.
- Env var names: ASCII identifier (`[A-Za-z_][A-Za-z0-9_]*`).
- Distinct resource names → independent queues. Distinct slot names within one resource → independent within that resource.

## Recommended endpoint and slot strategy

- Shared machine queue: reuse the default endpoint. Use named resources for unrelated workloads, slots for "n of these GPUs/devices".
- Tests, CI, temporary workspaces: dedicated endpoint under the workspace or temp dir; resource and slot names can stay simple because the endpoint is already isolated.
- Container jobs: prefer a container-local socket path unless the user explicitly wants the host queue.

## Command patterns

Unix shared queue, exclusive resource lock:

```bash
nodemutex status
nodemutex -- make test                                # resource "default", exclusive
nodemutex -r db-migrations -- alembic upgrade head    # exclusive on a named resource
```

Unix shared queue, slot pool (oneAPI / Level Zero):

```bash
nodemutex -r intel \
  --slot level_zero:0,level_zero:1 \
  -e ONEAPI_DEVICE_SELECTOR \
  -- ./train.py
```

Unix shared queue, slot pool (CUDA):

```bash
nodemutex -r nvidia --slot 0,1,2,3 -e CUDA_VISIBLE_DEVICES -- python train.py
```

Unix isolated endpoint, slot pool:

```bash
python3 skills/nodemutex/scripts/ensure_server.py \
  --binary target/release/nodemutex \
  --socket "$PWD/.nodemutex/nodemutex.sock"

NODEMUTEX_SOCK="$PWD/.nodemutex/nodemutex.sock" \
  target/release/nodemutex -r intel --slot 0,1 -e ONEAPI_DEVICE_SELECTOR -- ./bench
```

Windows, slot pool:

```powershell
python skills/nodemutex/scripts/ensure_server.py `
  --binary .\target\release\nodemutex.exe `
  --addr 127.0.0.1:45231

$env:NODEMUTEX_ADDR = "127.0.0.1:45231"
.\target\release\nodemutex.exe -r nvidia --slot 0,1 -e CUDA_VISIBLE_DEVICES -- python train.py
```

## Memory gate

The server default is 80% of memory in use. It does not grant the next job while usage is above that. Usage is total physical memory minus memory the OS still reports as available. On Linux that is `MemAvailable`, tightened by a cgroup memory limit when one is set.

```bash
nodemutex server --mem-threshold 75
NODEMUTEX_MEM_THRESHOLD=75 nodemutex server
nodemutex --mem-threshold 50 -- ./train.py
nodemutex --nomem -- ./must-run-now
```

`--nomem` is per job. `--mem-threshold` on `server` is the default; on a job it replaces that default for the one job. Restart an already-running server after upgrading so it enforces the gate.

## Failure interpretation

- `status` fails immediately: wrong endpoint, missing server, or missing binary
- Protected command waits after `waiting for slot on '<resource>' from [...]`: server is reachable; every candidate slot is currently held
- Protected command waits after `waiting for exclusive lock on '<resource>'`: server is reachable; some other holder (slot or exclusive) has the resource
- Two jobs that should serialize do not: probably named different resources, different slots within a pool, or hit a typo. Confirm with `nodemutex status`.
- Separate queues appear unexpectedly: the commands are not using the same endpoint override

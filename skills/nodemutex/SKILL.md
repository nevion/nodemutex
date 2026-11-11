---
name: nodemutex
description: Serialize exclusive single-host work with nodemutex. Use when Codex needs to run commands that must not overlap on one machine, key separate FIFO queues by resource name (GPU vendor, database, build cache, etc.), reserve one slot from a candidate pool (e.g. `--slot level_zero:0,level_zero:1` and read it back as `$NODEMUTEX_SLOT` / `$ONEAPI_DEVICE_SELECTOR`), wait until memory use is at or below a threshold before a job starts, inspect or start a nodemutex server, choose safe Linux/macOS/FreeBSD/Windows/container endpoint overrides, or wrap jobs in `nodemutex --resource NAME --slot ... -- ...` while keeping the same user-facing CLI across platforms.
---

# Nodemutex

Use `nodemutex` to gate commands behind a local FIFO queue. Prefer this skill when the problem is "only one of these jobs should run at a time on this machine" rather than cross-machine orchestration.

A single nodemutex server hosts many independent queues, one per **resource name**. Within a resource you can either take an **exclusive** lock on the whole resource, or reserve **one slot** from a candidate list (e.g. one of several GPU device IDs). The chosen slot is exported into the child command's environment.

## Workflow

1. Confirm the binary you will call.
   - Prefer `nodemutex` from `PATH`.
   - In this repo, build it with `cargo build --release` and use `target/release/nodemutex` if it is not installed.
2. Pick a resource name that describes the contended thing.
   - Default is `default` if you pass nothing.
   - Use a specific name (`intel`, `nvidia`, `db-migrations`, `s3-bucket-foo`, `build-cache`) when distinct work shares a machine but contends on different physical or logical resources.
   - Pass it via `--resource NAME` (or `-r NAME`), or set `NODEMUTEX_RESOURCE=NAME`.
3. Decide if you want exclusive use or one slot from a pool.
   - **No `--slot`** → exclusive over the whole resource. Conflicts with everything on that resource.
   - **`--slot A,B,C`** → reserve one of A, B, or C. The server picks the first one in your list that is currently free; otherwise queues until one frees.
   - `--slot` can be repeated; values can also be comma-separated. Slot names are arbitrary strings (e.g. `0`, `level_zero:0`, `cuda:1`).
4. Decide which env vars should expose the chosen slot to your command.
   - `NODEMUTEX_SLOT` is always set when a slot is granted.
   - Add `-e VAR_NAME` (repeatable) to also set `VAR_NAME=<chosen_slot>`. Common: `-e ONEAPI_DEVICE_SELECTOR`, `-e CUDA_VISIBLE_DEVICES`.
5. Choose the endpoint (default vs isolated) — see [references/platforms.md](references/platforms.md).
6. Ensure the server exists.
   - Prefer `scripts/ensure_server.py` instead of hand-managing a detached server.
   - Pass `--socket` on Unix or `--addr` on Windows when you need an isolated endpoint.
7. Run the protected command.
   - `nodemutex -r NAME --slot A,B -e ONEAPI_DEVICE_SELECTOR -- <command> ...`
   - The server does not start a job while memory use is above its threshold (default 80%). `nodemutex status` includes the current usage.
   - Pass `--nomem` only when that job must start even if memory is above the threshold.
   - Pass `--mem-threshold PCT` on a job to override the server percent for that job. `PCT` is an integer from 0 to 100.
8. Inspect with `nodemutex status` (all resources) or `nodemutex status --resource NAME`. A line beginning with `memory:` reports usage, and `(holding)` means a queued job is waiting for memory.

## Quick Commands

Exclusive resource lock (no slots):

```bash
nodemutex -r db-migrations -- alembic upgrade head
nodemutex -- make train         # uses resource "default"
```

Slot pool — pick one Intel GPU device, expose to oneAPI:

```bash
nodemutex -r intel \
  --slot level_zero:0,level_zero:1 \
  -e ONEAPI_DEVICE_SELECTOR \
  -- ./train.py
# inside ./train.py: $NODEMUTEX_SLOT == $ONEAPI_DEVICE_SELECTOR == "level_zero:0" (or :1)
```

Slot pool — pick one CUDA device:

```bash
nodemutex -r nvidia --slot 0,1,2,3 -e CUDA_VISIBLE_DEVICES -- python train.py
```

Inspect:

```bash
nodemutex status                  # all resources, with holders + queue
nodemutex status --resource intel
```

Isolated Unix queue with slots:

```bash
python3 scripts/ensure_server.py --binary target/release/nodemutex --socket "$PWD/.nodemutex/nodemutex.sock"
NODEMUTEX_SOCK="$PWD/.nodemutex/nodemutex.sock" \
  target/release/nodemutex -r intel --slot 0,1 -e ONEAPI_DEVICE_SELECTOR -- ./bench
```

## Choosing resources and slots

- **Resource** = the pool ("intel", "nvidia", "db-migrations", "serial-bus").
- **Slot** = a unit within the pool that two jobs must not share ("level_zero:0", "0", "/dev/ttyUSB0").
- Keep names short, lowercase-ish, hyphenated where useful; avoid spaces, control characters, and `\n`. Slot names may contain `:`, `/`, etc.
- Order matters in `--slot A,B`: the first free name in the list wins. List your preferred device first if you have one.
- Same name → same lock. A typo (`gpu0` vs `gpu-0`) silently creates a second queue and removes the protection you wanted. Same applies to slot names within a pool.

## Conflict rules

Within a single resource:

- An **exclusive** holder blocks every other request (slot or exclusive) until it releases.
- A **slot** holder blocks only the same slot name.
- An **exclusive** waiter waits until *all* slots are free.
- A **slot** waiter waits until one of *its* candidates is free.
- FIFO scan grants the first runnable waiter — a "slot 0 only" waiter does not park a "slot 1" waiter behind it. Strict FIFO ordering is preserved only among waiters whose requests collide.

Different resources never block each other.

## Guardrails

- Keep the endpoint override identical for `server`, `status`, and protected commands. A mismatch looks like "server not running."
- Keep the resource name identical across every job that should serialize. Same for slot names within a pool.
- Prefer a dedicated endpoint in automation. Do not point CI at a shared workstation queue unless the user explicitly wants that.
- Treat `nodemutex status` failure as connectivity or endpoint mismatch, not as lock contention.
- Preserve the public CLI. Do not invent wrapper subcommands when the user expects `nodemutex server`, `nodemutex status [-r NAME]`, or `nodemutex [-r NAME] [--slot ...] [-e VAR]... -- ...`.
- On Linux, check for an existing `/run/nodemutex/nodemutex.sock` service before starting another shared server.
- Read [references/platforms.md](references/platforms.md) only when you need endpoint defaults, platform notes, or CI examples.

## Resources

- `scripts/ensure_server.py`: start or reuse a local `nodemutex server` and wait until it answers `status`
- `references/platforms.md`: endpoint defaults and examples for Linux, macOS, FreeBSD, Windows, containers, and CI

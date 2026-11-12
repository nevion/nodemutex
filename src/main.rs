use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod mem;
mod transport;

use transport::{Listener as ServerListener, Stream as ServerStream};

const DEFAULT_RESOURCE: &str = "default";
const DEFAULT_SLOT_ENV: &str = "NODEMUTEX_SLOT";
const MAX_NAME_LEN: usize = 256;
const DEFAULT_MEM_THRESHOLD: u8 = 80;
const MEMORY_POLL: Duration = Duration::from_millis(250);
const MEMORY_LOG_EVERY: Duration = Duration::from_secs(5);

// ── Server ──────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum Hold {
    Exclusive,
    Slot(String),
}

struct Holder {
    id: u64,
    label: String,
    hold: Hold,
    freq_locks: Vec<AppliedFreqLock>,
    command_locks: Vec<CommandPerfLock>,
}

enum WaitKind {
    Exclusive,
    /// Ordered candidate list; the first free one wins.
    Slot(Vec<String>),
}

struct Waiter {
    id: u64,
    label: String,
    nomem: bool,
    /// `None` uses the server default.
    mem_threshold: Option<u8>,
    kind: WaitKind,
    freq_requests: Vec<FreqRequest>,
    gpu_freq_requests: Vec<GpuFreqRequest>,
    stream: ServerStream,
    /// Last time a WAIT line was sent for this waiter. Notices are at most every 5s.
    last_hold_notice: Option<Instant>,
}

impl Waiter {
    fn display(&self) -> String {
        let mut out = self.label.clone();
        if self.nomem {
            out.push_str(" [nomem]");
        } else if let Some(threshold) = self.mem_threshold {
            out.push_str(&format!(" [mem {threshold}%]"));
        }
        out
    }

    fn threshold(&self, server_default: u8) -> u8 {
        self.mem_threshold.unwrap_or(server_default)
    }
}

#[derive(Clone, Debug)]
struct FreqRequest {
    bdf: String,
    tile: u32,
    gt: u32,
    min_mhz: u32,
    max_mhz: u32,
}

#[derive(Clone, Debug)]
struct GpuFreqRequest {
    tile: u32,
    gt: u32,
    min_mhz: u32,
    max_mhz: u32,
}

#[derive(Clone, Debug)]
struct AppliedFreqLock {
    request: FreqRequest,
    old_min_mhz: u32,
    old_max_mhz: u32,
}

#[derive(Clone, Debug)]
enum CommandPerfLock {
    Nvidia { device: String },
    Amd { device: String },
}

struct Resource {
    holders: Vec<Holder>,
    waiters: Vec<Waiter>,
}

impl Resource {
    fn new() -> Self {
        Self {
            holders: Vec::new(),
            waiters: Vec::new(),
        }
    }

    fn is_idle(&self) -> bool {
        self.holders.is_empty() && self.waiters.is_empty()
    }

    /// Return what could be granted to this waiter against the current holders,
    /// or None if it must keep waiting.
    fn try_match(&self, kind: &WaitKind) -> Option<Hold> {
        if self
            .holders
            .iter()
            .any(|h| matches!(h.hold, Hold::Exclusive))
        {
            return None;
        }
        match kind {
            WaitKind::Exclusive => {
                if self.holders.is_empty() {
                    Some(Hold::Exclusive)
                } else {
                    None
                }
            }
            WaitKind::Slot(candidates) => {
                let held: HashSet<&str> = self
                    .holders
                    .iter()
                    .filter_map(|h| match &h.hold {
                        Hold::Slot(s) => Some(s.as_str()),
                        Hold::Exclusive => None,
                    })
                    .collect();
                candidates
                    .iter()
                    .find(|c| !held.contains(c.as_str()))
                    .map(|s| Hold::Slot(s.clone()))
            }
        }
    }

    /// Walk the FIFO waiter list and grant any that can run now. A blocked
    /// waiter does not stop the scan, so a "slot 0 only" waiter cannot
    /// permanently park a "slot 1" waiter behind it. A memory hold also
    /// leaves the waiter in place and does not stop the scan.
    fn try_advance(&mut self, name: &str, default_threshold: u8, gate: &mut MemGate) {
        let mut i = 0;
        while i < self.waiters.len() {
            let Some(hold) = self.try_match(&self.waiters[i].kind) else {
                i += 1;
                continue;
            };
            if !self.waiters[i].nomem {
                let threshold = self.waiters[i].threshold(default_threshold);
                if let Some(tenths) = memory_hold_tenths(gate, threshold) {
                    if !notify_memory_hold(&mut self.waiters, i, name, tenths, threshold) {
                        continue;
                    }
                    i += 1;
                    continue;
                }
            }
            let waiter = self.waiters.remove(i);
            let shown = waiter.display();
            let (freq_locks, command_locks) = match build_and_apply_perf_locks(
                &waiter.freq_requests,
                &waiter.gpu_freq_requests,
                &hold,
            ) {
                Ok(locks) => locks,
                Err(e) => {
                    let mut stream = waiter.stream;
                    let _ = stream.write_all(format!("ERR {e}\n").as_bytes());
                    let _ = stream.flush();
                    eprintln!("nodemutex[{name}]: failed to apply frequency lock for {shown}: {e}");
                    continue;
                }
            };
            let response = match &hold {
                Hold::Exclusive => "GRANT\n".to_string(),
                Hold::Slot(s) => format!("GRANT {s}\n"),
            };
            let mut stream = waiter.stream;
            let ok = stream
                .write_all(response.as_bytes())
                .and_then(|_| stream.flush())
                .is_ok();
            if !ok {
                eprintln!("nodemutex[{name}]: {shown} disconnected while queued");
                continue;
            }
            eprintln!(
                "nodemutex[{name}]: granted to {shown} ({})",
                describe_hold(&hold)
            );
            // `stream` (the waiter's write half) is dropped here; the
            // connection stays alive via the per-client reader thread that
            // owns its own clone, so EOF still fires on disconnect.
            drop(stream);
            self.holders.push(Holder {
                id: waiter.id,
                label: shown,
                hold,
                freq_locks,
                command_locks,
            });
        }
    }
}

struct MemGate {
    warned_unknown: bool,
}

/// `Some(tenths)` when used memory is above `threshold`. Unknown memory fails open.
fn memory_hold_tenths(gate: &mut MemGate, threshold: u8) -> Option<u32> {
    match mem::sample() {
        Some(sample) => mem::exceeds_threshold(&sample, threshold),
        None => {
            if !gate.warned_unknown {
                eprintln!("nodemutex: memory usage unavailable; granting without a memory check");
                gate.warned_unknown = true;
            }
            None
        }
    }
}

/// Tell `index` it is waiting on memory. `false` means that waiter was removed.
fn notify_memory_hold(
    waiters: &mut Vec<Waiter>,
    index: usize,
    name: &str,
    tenths: u32,
    threshold: u8,
) -> bool {
    let due = match waiters[index].last_hold_notice {
        Some(at) => at.elapsed() >= MEMORY_LOG_EVERY,
        None => true,
    };
    if !due {
        return true;
    }
    let shown = waiters[index].display();
    eprintln!(
        "nodemutex[{name}]: holding {shown}: memory {} used, threshold {threshold}%",
        mem::format_percent(tenths)
    );
    let msg = format!(
        "WAIT memory {} used, threshold {threshold}%\n",
        mem::format_percent(tenths)
    );
    let write_result = {
        let waiter = &mut waiters[index];
        waiter
            .stream
            .write_all(msg.as_bytes())
            .and_then(|_| waiter.stream.flush())
    };
    if write_result.is_err() {
        eprintln!("nodemutex[{name}]: {shown} disconnected while waiting for memory");
        waiters.remove(index);
        return false;
    }
    waiters[index].last_hold_notice = Some(Instant::now());
    true
}

fn describe_hold(h: &Hold) -> String {
    match h {
        Hold::Exclusive => "exclusive".into(),
        Hold::Slot(s) => format!("slot {s}"),
    }
}

fn describe_kind(k: &WaitKind) -> String {
    match k {
        WaitKind::Exclusive => "exclusive".into(),
        WaitKind::Slot(c) => format!("slots: {}", c.join(", ")),
    }
}

fn valid_bdf(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 12 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        match i {
            4 | 7 => {
                if *c != b':' {
                    return false;
                }
            }
            10 => {
                if *c != b'.' {
                    return false;
                }
            }
            11 => {
                if !(*c >= b'0' && *c <= b'7') {
                    return false;
                }
            }
            _ => {
                if !c.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

fn valid_freq_mhz(mhz: u32) -> bool {
    (100..=5000).contains(&mhz) && mhz % 50 == 0
}

fn freq_path(req: &FreqRequest, name: &str) -> String {
    format!(
        "/sys/bus/pci/devices/{}/tile{}/gt{}/freq0/{name}",
        req.bdf, req.tile, req.gt
    )
}

fn read_freq(req: &FreqRequest, name: &str) -> io::Result<u32> {
    let raw = fs::read_to_string(freq_path(req, name))?;
    raw.trim().parse::<u32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid sysfs frequency value for {name}: {raw:?}"),
        )
    })
}

fn write_freq(req: &FreqRequest, name: &str, mhz: u32) -> io::Result<()> {
    fs::write(freq_path(req, name), format!("{mhz}\n"))
}

fn bdf_for_level_zero_slot(slot: &str) -> io::Result<String> {
    let Some(id) = slot.strip_prefix("level_zero:") else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("--max-performance requires a level_zero:N slot, got {slot}"),
        ));
    };
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid level_zero slot: {slot}"),
        ));
    }
    let output = Command::new("xpu-smi")
        .args(["discovery", "-d", id])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "xpu-smi discovery -d {id} failed"
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if line.contains("PCI BDF Address:") {
            for token in line.split(|c: char| !c.is_ascii_hexdigit() && c != ':' && c != '.') {
                if valid_bdf(token) {
                    return Ok(token.to_string());
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("could not find PCI BDF for {slot}"),
    ))
}

fn gpu_freq_requests_to_sysfs(
    requests: &[GpuFreqRequest],
    hold: &Hold,
) -> io::Result<Vec<FreqRequest>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    let slot = match hold {
        Hold::Slot(slot) => slot.as_str(),
        Hold::Exclusive => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--max-performance requires a granted GPU slot",
            ));
        }
    };
    if !slot.starts_with("level_zero:") {
        return Ok(Vec::new());
    }
    let bdf = bdf_for_level_zero_slot(slot)?;
    let mut out = Vec::with_capacity(requests.len());
    for r in requests {
        let mut req = FreqRequest {
            bdf: bdf.clone(),
            tile: r.tile,
            gt: r.gt,
            min_mhz: r.min_mhz,
            max_mhz: r.max_mhz,
        };
        if req.min_mhz == 0 && req.max_mhz == 0 {
            req.max_mhz = read_freq(&req, "rp0_freq")?;
            req.min_mhz = req.max_mhz;
        }
        out.push(req);
    }
    Ok(out)
}

fn slot_device_id<'a>(slot: &'a str, prefix: &str) -> Option<&'a str> {
    let id = slot.strip_prefix(prefix)?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then_some(id)
}

fn run_perf_command(program: &str, args: &[&str]) -> io::Result<()> {
    let output = Command::new(program).args(args).output()?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!(
        "{program} {} failed: {}",
        args.join(" "),
        stderr.trim()
    )))
}

fn query_nvidia_max_graphics_clock(device: &str) -> io::Result<String> {
    let output = Command::new("nvidia-smi")
        .args([
            "-i",
            device,
            "--query-gpu=clocks.max.graphics",
            "--format=csv,noheader,nounits",
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("nvidia-smi max clock query failed"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value = stdout
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        .ok_or_else(|| io::Error::other("nvidia-smi returned no max graphics clock"))?;
    Ok(value.to_string())
}

fn apply_command_perf_locks(
    gpu_requests: &[GpuFreqRequest],
    hold: &Hold,
) -> io::Result<Vec<CommandPerfLock>> {
    if gpu_requests.is_empty() {
        return Ok(Vec::new());
    }
    let slot = match hold {
        Hold::Slot(slot) => slot.as_str(),
        Hold::Exclusive => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--max-performance requires a granted GPU slot",
            ));
        }
    };
    if slot.starts_with("level_zero:") {
        return Ok(Vec::new());
    }
    if let Some(device) = slot_device_id(slot, "cuda:").or_else(|| slot_device_id(slot, "nvidia:"))
    {
        let max_clock = query_nvidia_max_graphics_clock(device)?;
        run_perf_command("nvidia-smi", &["-i", device, "-pm", "1"])?;
        run_perf_command(
            "nvidia-smi",
            &["-i", device, "-lgc", &format!("{max_clock},{max_clock}")],
        )?;
        return Ok(vec![CommandPerfLock::Nvidia {
            device: device.to_string(),
        }]);
    }
    if let Some(device) = slot_device_id(slot, "rocm:")
        .or_else(|| slot_device_id(slot, "hip:"))
        .or_else(|| slot_device_id(slot, "amd:"))
    {
        run_perf_command("rocm-smi", &["-d", device, "--setperflevel", "high"])?;
        return Ok(vec![CommandPerfLock::Amd {
            device: device.to_string(),
        }]);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("--max-performance does not know GPU slot format {slot}"),
    ))
}

fn restore_command_perf_locks(locks: &[CommandPerfLock]) {
    for lock in locks.iter().rev() {
        match lock {
            CommandPerfLock::Nvidia { device } => {
                let _ = run_perf_command("nvidia-smi", &["-i", device, "-rgc"]);
            }
            CommandPerfLock::Amd { device } => {
                let _ = run_perf_command("rocm-smi", &["-d", device, "--setperflevel", "auto"]);
            }
        }
    }
}

fn build_and_apply_perf_locks(
    freq_requests: &[FreqRequest],
    gpu_freq_requests: &[GpuFreqRequest],
    hold: &Hold,
) -> io::Result<(Vec<AppliedFreqLock>, Vec<CommandPerfLock>)> {
    let mut requests = freq_requests.to_vec();
    requests.extend(gpu_freq_requests_to_sysfs(gpu_freq_requests, hold)?);
    let freq_locks = apply_freq_locks(&requests)?;
    match apply_command_perf_locks(gpu_freq_requests, hold) {
        Ok(command_locks) => Ok((freq_locks, command_locks)),
        Err(e) => {
            restore_freq_locks(&freq_locks);
            Err(e)
        }
    }
}

fn apply_freq_locks(requests: &[FreqRequest]) -> io::Result<Vec<AppliedFreqLock>> {
    let mut applied = Vec::with_capacity(requests.len());
    for req in requests {
        let old_min_mhz = read_freq(req, "min_freq")?;
        let old_max_mhz = read_freq(req, "max_freq")?;
        let lock = AppliedFreqLock {
            request: req.clone(),
            old_min_mhz,
            old_max_mhz,
        };
        if let Err(e) = write_freq(req, "max_freq", req.max_mhz)
            .and_then(|_| write_freq(req, "min_freq", req.min_mhz))
        {
            restore_freq_locks(&applied);
            return Err(e);
        }
        applied.push(lock);
    }
    Ok(applied)
}

fn restore_freq_locks(locks: &[AppliedFreqLock]) {
    for lock in locks.iter().rev() {
        let _ = write_freq(&lock.request, "max_freq", lock.old_max_mhz);
        let _ = write_freq(&lock.request, "min_freq", lock.old_min_mhz);
    }
}

struct ServerState {
    next_id: u64,
    resources: BTreeMap<String, Resource>,
    mem_threshold: u8,
    warned_unknown_memory: bool,
}

impl ServerState {
    fn new(mem_threshold: u8) -> Self {
        Self {
            next_id: 0,
            resources: BTreeMap::new(),
            mem_threshold,
            warned_unknown_memory: false,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn remove_client(&mut self, resource: &str, id: u64) {
        let mut released = false;
        if let Some(res) = self.resources.get_mut(resource) {
            if let Some(pos) = res.holders.iter().position(|h| h.id == id) {
                let h = res.holders.remove(pos);
                restore_command_perf_locks(&h.command_locks);
                restore_freq_locks(&h.freq_locks);
                eprintln!(
                    "nodemutex[{resource}]: {} released ({})",
                    h.label,
                    describe_hold(&h.hold)
                );
                released = true;
            } else if let Some(pos) = res.waiters.iter().position(|w| w.id == id) {
                let w = res.waiters.remove(pos);
                eprintln!("nodemutex[{resource}]: {} left queue", w.label);
            }
        }
        if released {
            self.advance(resource);
        } else if self
            .resources
            .get(resource)
            .is_some_and(|res| res.is_idle())
        {
            self.resources.remove(resource);
        }
    }

    /// Grant whatever the memory gate and the slot scan allow on one resource.
    fn advance(&mut self, name: &str) {
        let default_threshold = self.mem_threshold;
        let mut gate = MemGate {
            warned_unknown: self.warned_unknown_memory,
        };
        let idle = if let Some(res) = self.resources.get_mut(name) {
            res.try_advance(name, default_threshold, &mut gate);
            res.is_idle()
        } else {
            false
        };
        self.warned_unknown_memory = gate.warned_unknown;
        if idle {
            self.resources.remove(name);
        }
    }

    fn advance_all(&mut self) {
        let names: Vec<String> = self
            .resources
            .iter()
            .filter(|(_, res)| !res.waiters.is_empty())
            .map(|(name, _)| name.clone())
            .collect();
        for name in names {
            self.advance(&name);
        }
    }

    fn status_string(&self, filter: Option<&str>) -> String {
        let mut out = String::new();
        let entries: Vec<(&String, &Resource)> = match filter {
            Some(name) => self
                .resources
                .get_key_value(name)
                .map(|(k, v)| vec![(k, v)])
                .unwrap_or_default(),
            None => self.resources.iter().collect(),
        };

        if entries.is_empty() {
            match filter {
                Some(name) => out.push_str(&format!("resource '{name}': idle\n")),
                None => out.push_str("(no active resources)\n"),
            }
            out.push_str(&self.memory_status_line());
            return out;
        }

        for (name, res) in entries {
            out.push_str(&format!("resource: {name}\n"));
            if res.holders.is_empty() {
                out.push_str("  holders: (none)\n");
            } else {
                out.push_str(&format!("  holders ({}):\n", res.holders.len()));
                for (i, h) in res.holders.iter().enumerate() {
                    out.push_str(&format!(
                        "    {}. {} [{}]\n",
                        i + 1,
                        h.label,
                        describe_hold(&h.hold)
                    ));
                }
            }
            if res.waiters.is_empty() {
                out.push_str("  queue: (empty)\n");
            } else {
                out.push_str(&format!("  queue ({}):\n", res.waiters.len()));
                for (i, w) in res.waiters.iter().enumerate() {
                    out.push_str(&format!(
                        "    {}. {} [{}]\n",
                        i + 1,
                        w.display(),
                        describe_kind(&w.kind)
                    ));
                }
            }
        }
        out.push_str(&self.memory_status_line());
        out
    }

    fn memory_status_line(&self) -> String {
        let threshold = self.mem_threshold;
        match mem::sample() {
            Some(sample) => {
                let holding = self.resources.values().any(|res| {
                    res.waiters.iter().any(|waiter| {
                        if waiter.nomem {
                            return false;
                        }
                        res.try_match(&waiter.kind).is_some()
                            && mem::exceeds_threshold(&sample, waiter.threshold(self.mem_threshold))
                                .is_some()
                    })
                });
                mem::format_status(&sample, threshold, holding)
            }
            None => format!("memory: unknown, threshold {threshold}%\n"),
        }
    }
}

fn run_server(mem_threshold: u8) -> io::Result<()> {
    let listener: ServerListener = transport::bind()?;
    eprintln!(
        "nodemutex: server listening on {}",
        transport::endpoint_display()
    );
    eprintln!("nodemutex: memory threshold {mem_threshold}% (--nomem bypasses it for one job)");
    if mem::sample().is_none() {
        eprintln!(
            "nodemutex: warning: cannot read memory usage; jobs will be granted without a memory check"
        );
    }

    let state = Arc::new(Mutex::new(ServerState::new(mem_threshold)));
    spawn_memory_poller(Arc::clone(&state));

    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(e) => {
                eprintln!("nodemutex: accept error: {e}");
                continue;
            }
        };
        transport::prepare_stream(&stream);

        let state = Arc::clone(&state);
        thread::spawn(move || handle_client(stream, state));
    }

    Ok(())
}

fn spawn_memory_poller(state: Arc<Mutex<ServerState>>) {
    thread::spawn(move || {
        loop {
            thread::sleep(MEMORY_POLL);
            let mut state = state.lock().unwrap();
            state.advance_all();
        }
    });
}

fn validate_name(name: &str, kind: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{kind} name is empty"));
    }
    if name.len() > MAX_NAME_LEN {
        return Err(format!("{kind} name longer than {MAX_NAME_LEN} bytes"));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(format!("{kind} name contains control characters"));
    }
    Ok(())
}

fn validate_env_var(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("env var name is empty".into());
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(format!(
            "env var '{name}' must start with letter or underscore"
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!("env var '{name}' contains invalid characters"));
    }
    Ok(())
}

fn handle_client(stream: ServerStream, state: Arc<Mutex<ServerState>>) {
    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(read_stream);

    let mut verb_line = String::new();
    if reader.read_line(&mut verb_line).is_err() {
        return;
    }
    let verb_line = verb_line.trim_end_matches(['\r', '\n']);

    let (verb, rest) = match verb_line.split_once(' ') {
        Some((v, r)) => (v, Some(r.trim())),
        None => (verb_line, None),
    };

    match verb {
        "STATUS" => {
            let s = state.lock().unwrap();
            let status = s.status_string(rest.filter(|r| !r.is_empty()));
            drop(s);
            let _ = (&stream).write_all(status.as_bytes());
        }
        "LOCK" | "TRYLOCK" => {
            let try_lock = verb == "TRYLOCK";
            let resource = match rest.filter(|r| !r.is_empty()) {
                Some(r) => r.to_string(),
                None => {
                    let _ = (&stream)
                        .write_all(format!("ERR {verb} requires resource name\n").as_bytes());
                    return;
                }
            };
            if let Err(msg) = validate_name(&resource, "resource") {
                let _ = (&stream).write_all(format!("ERR {msg}\n").as_bytes());
                return;
            }

            let mut label_line = String::new();
            if reader.read_line(&mut label_line).is_err() {
                return;
            }
            let label = label_line.trim_end_matches(['\r', '\n']).to_string();

            let mut n_line = String::new();
            if reader.read_line(&mut n_line).is_err() {
                return;
            }
            let n: usize = match n_line.trim().parse() {
                Ok(n) => n,
                Err(_) => {
                    let _ = (&stream).write_all(b"ERR invalid slot count\n");
                    return;
                }
            };
            let mut slots = Vec::with_capacity(n);
            for _ in 0..n {
                let mut s = String::new();
                if reader.read_line(&mut s).is_err() {
                    return;
                }
                let s = s.trim_end_matches(['\r', '\n']).to_string();
                if let Err(msg) = validate_name(&s, "slot") {
                    let _ = (&stream).write_all(format!("ERR {msg}\n").as_bytes());
                    return;
                }
                slots.push(s);
            }
            let mut freq_n_line = String::new();
            if reader.read_line(&mut freq_n_line).is_err() {
                return;
            }
            let freq_n: usize = match freq_n_line.trim().parse() {
                Ok(n) => n,
                Err(_) => {
                    let _ = (&stream).write_all(b"ERR invalid frequency lock count\n");
                    return;
                }
            };
            let mut freq_requests = Vec::with_capacity(freq_n);
            for _ in 0..freq_n {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() != 5 {
                    let _ = (&stream).write_all(b"ERR invalid frequency lock request\n");
                    return;
                }
                let tile = match parts[1].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = (&stream).write_all(b"ERR invalid frequency tile\n");
                        return;
                    }
                };
                let gt = match parts[2].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = (&stream).write_all(b"ERR invalid frequency gt\n");
                        return;
                    }
                };
                let min_mhz = match parts[3].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = (&stream).write_all(b"ERR invalid frequency min\n");
                        return;
                    }
                };
                let max_mhz = match parts[4].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = (&stream).write_all(b"ERR invalid frequency max\n");
                        return;
                    }
                };
                if !valid_bdf(parts[0])
                    || tile > 32
                    || gt > 32
                    || !valid_freq_mhz(min_mhz)
                    || !valid_freq_mhz(max_mhz)
                    || min_mhz > max_mhz
                {
                    let _ = (&stream).write_all(b"ERR invalid frequency lock values\n");
                    return;
                }
                freq_requests.push(FreqRequest {
                    bdf: parts[0].to_string(),
                    tile,
                    gt,
                    min_mhz,
                    max_mhz,
                });
            }
            let mut gpu_freq_n_line = String::new();
            if reader.read_line(&mut gpu_freq_n_line).is_err() {
                return;
            }
            let gpu_freq_n: usize = match gpu_freq_n_line.trim().parse() {
                Ok(n) => n,
                Err(_) => {
                    let _ = (&stream).write_all(b"ERR invalid GPU frequency lock count\n");
                    return;
                }
            };
            let mut gpu_freq_requests = Vec::with_capacity(gpu_freq_n);
            for _ in 0..gpu_freq_n {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() != 4 {
                    let _ = (&stream).write_all(b"ERR invalid GPU frequency lock request\n");
                    return;
                }
                let tile = match parts[0].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = (&stream).write_all(b"ERR invalid GPU frequency tile\n");
                        return;
                    }
                };
                let gt = match parts[1].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = (&stream).write_all(b"ERR invalid GPU frequency gt\n");
                        return;
                    }
                };
                let min_mhz = match parts[2].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = (&stream).write_all(b"ERR invalid GPU frequency min\n");
                        return;
                    }
                };
                let max_mhz = match parts[3].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = (&stream).write_all(b"ERR invalid GPU frequency max\n");
                        return;
                    }
                };
                if tile > 32
                    || gt > 32
                    || !((min_mhz == 0 && max_mhz == 0)
                        || (valid_freq_mhz(min_mhz)
                            && valid_freq_mhz(max_mhz)
                            && min_mhz <= max_mhz))
                {
                    let _ = (&stream).write_all(b"ERR invalid GPU frequency values\n");
                    return;
                }
                gpu_freq_requests.push(GpuFreqRequest {
                    tile,
                    gt,
                    min_mhz,
                    max_mhz,
                });
            }
            let kind = if slots.is_empty() {
                WaitKind::Exclusive
            } else {
                WaitKind::Slot(slots)
            };
            let (nomem, mem_threshold, label) = parse_mem_label(&label);

            let write_stream = match stream.try_clone() {
                Ok(s) => s,
                Err(_) => return,
            };

            let id;
            {
                let mut s = state.lock().unwrap();
                let default_threshold = s.mem_threshold;
                let mut warned_unknown = s.warned_unknown_memory;
                // Admission is atomic with the holder/queue state. A try
                // request never joins or jumps ahead of an existing queue,
                // and it does not wait for the memory threshold.
                let busy = {
                    let res = s
                        .resources
                        .entry(resource.clone())
                        .or_insert_with(Resource::new);
                    if try_lock {
                        let lock_blocked =
                            !res.waiters.is_empty() || res.try_match(&kind).is_none();
                        let memory_blocked = if nomem {
                            false
                        } else {
                            let threshold = mem_threshold.unwrap_or(default_threshold);
                            let mut gate = MemGate { warned_unknown };
                            let blocked = memory_hold_tenths(&mut gate, threshold).is_some();
                            warned_unknown = gate.warned_unknown;
                            blocked
                        };
                        lock_blocked || memory_blocked
                    } else {
                        false
                    }
                };
                s.warned_unknown_memory = warned_unknown;
                if busy {
                    drop(s);
                    let _ = (&stream).write_all(b"BUSY\n");
                    let _ = (&stream).flush();
                    return;
                }

                id = s.alloc_id();
                let res = s
                    .resources
                    .entry(resource.clone())
                    .or_insert_with(Resource::new);

                // Always enqueue, then scan from the front. An immediate grant
                // here would let a new arrival take a slot from an earlier
                // waiter that is only waiting on memory.
                let queued_for_lock = res.try_match(&kind).is_none();
                res.waiters.push(Waiter {
                    id,
                    label,
                    nomem,
                    mem_threshold,
                    kind,
                    freq_requests,
                    gpu_freq_requests,
                    stream: write_stream,
                    last_hold_notice: None,
                });
                s.advance(&resource);
                if queued_for_lock
                    && let Some(res) = s.resources.get(&resource)
                    && let Some((position, waiter)) = res
                        .waiters
                        .iter()
                        .enumerate()
                        .find(|(_, waiter)| waiter.id == id)
                {
                    eprintln!(
                        "nodemutex[{resource}]: {} queued ({}, position {})",
                        waiter.display(),
                        describe_kind(&waiter.kind),
                        position + 1
                    );
                }
            }

            // Block until the client disconnects.
            loop {
                let mut buf = String::new();
                match reader.read_line(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }

            let mut s = state.lock().unwrap();
            s.remove_client(&resource, id);
        }
        other => {
            let _ = (&stream).write_all(format!("ERR unknown verb: {other}\n").as_bytes());
        }
    }
}

// ── Client ──────────────────────────────────────────────────────────────────

struct JobMem {
    nomem: bool,
    threshold: Option<u8>,
}

fn run_client(
    resource: &str,
    slots: &[String],
    extra_envs: &[String],
    freq_requests: &[FreqRequest],
    gpu_freq_requests: &[GpuFreqRequest],
    mem: JobMem,
    try_lock: bool,
    cmd: &[String],
) -> io::Result<ExitCode> {
    if let Err(msg) = validate_name(resource, "resource") {
        eprintln!("nodemutex: {msg}");
        return Ok(ExitCode::from(2));
    }
    for s in slots {
        if let Err(msg) = validate_name(s, "slot") {
            eprintln!("nodemutex: {msg}");
            return Ok(ExitCode::from(2));
        }
    }
    for v in extra_envs {
        if let Err(msg) = validate_env_var(v) {
            eprintln!("nodemutex: {msg}");
            return Ok(ExitCode::from(2));
        }
    }
    for req in freq_requests {
        if !valid_bdf(&req.bdf)
            || req.tile > 32
            || req.gt > 32
            || !valid_freq_mhz(req.min_mhz)
            || !valid_freq_mhz(req.max_mhz)
            || req.min_mhz > req.max_mhz
        {
            eprintln!("nodemutex: invalid --sysfs-freq request");
            return Ok(ExitCode::from(2));
        }
    }
    for req in gpu_freq_requests {
        if req.tile > 32
            || req.gt > 32
            || !((req.min_mhz == 0 && req.max_mhz == 0)
                || (valid_freq_mhz(req.min_mhz)
                    && valid_freq_mhz(req.max_mhz)
                    && req.min_mhz <= req.max_mhz))
        {
            eprintln!("nodemutex: invalid GPU frequency request");
            return Ok(ExitCode::from(2));
        }
    }

    let endpoint = transport::endpoint_display();
    let mut stream = transport::connect().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot connect to nodemutex server at {endpoint}: {e}"),
        )
    })?;
    transport::prepare_stream(&stream);

    // The label is a single protocol line, so it MUST NOT contain newlines.
    // cmd.join(" ") can embed \n/\r when a command argument is multi-line
    // (e.g. an `sh -c '...'` block with several statements, as the archerd
    // kexec/power helpers use); leaking those into the wire desyncs the
    // line-framed LOCK protocol and the server then misreads the next line as
    // the slot count -> "ERR invalid slot count". Collapse any CR/LF to spaces;
    // the label is cosmetic (status display only), so this is lossless intent.
    // Memory flags ride in that same line (`MEM <0|1> <-|PCT> <label>`) so an
    // old server, which reads a fixed number of lines, is not asked for another.
    let nomem_flag = if mem.nomem { "1" } else { "0" };
    let threshold_flag = match mem.threshold {
        Some(threshold) => threshold.to_string(),
        None => "-".to_string(),
    };
    let raw_label = format!(
        "MEM {nomem_flag} {threshold_flag} pid={} {}",
        std::process::id(),
        cmd.join(" ")
    );
    let label: String = raw_label
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let verb = if try_lock { "TRYLOCK" } else { "LOCK" };
    write!(stream, "{verb} {resource}\n{label}\n{}\n", slots.len())?;
    for s in slots {
        write!(stream, "{s}\n")?;
    }
    writeln!(stream, "{}", freq_requests.len())?;
    for req in freq_requests {
        writeln!(
            stream,
            "{} {} {} {} {}",
            req.bdf, req.tile, req.gt, req.min_mhz, req.max_mhz
        )?;
    }
    writeln!(stream, "{}", gpu_freq_requests.len())?;
    for req in gpu_freq_requests {
        writeln!(
            stream,
            "{} {} {} {}",
            req.tile, req.gt, req.min_mhz, req.max_mhz
        )?;
    }
    stream.flush()?;

    let mut reader = BufReader::new(stream.try_clone()?);
    if try_lock {
        eprintln!("nodemutex: trying resource '{resource}'...");
    } else if slots.is_empty() {
        eprintln!("nodemutex: waiting for exclusive lock on '{resource}'...");
    } else {
        eprintln!(
            "nodemutex: waiting for slot on '{resource}' from [{}]...",
            slots.join(", ")
        );
    }

    let granted_slot: Option<String>;
    loop {
        let mut response = String::new();
        let read = reader.read_line(&mut response)?;
        if read == 0 {
            eprintln!("nodemutex: server closed the connection while waiting");
            return Ok(ExitCode::FAILURE);
        }
        let response = response.trim_end_matches(['\r', '\n']);
        if response == "GRANT" {
            granted_slot = None;
            eprintln!(
                "nodemutex: exclusive lock on '{resource}' acquired, running: {}",
                cmd.join(" ")
            );
            break;
        } else if let Some(slot) = response.strip_prefix("GRANT ") {
            granted_slot = Some(slot.to_string());
            eprintln!(
                "nodemutex: slot '{slot}' on '{resource}' acquired, running: {}",
                cmd.join(" ")
            );
            break;
        } else if let Some(detail) = response.strip_prefix("WAIT ") {
            eprintln!("nodemutex: {detail}");
        } else if response == "BUSY" && try_lock {
            eprintln!(
                "nodemutex: resource '{resource}' is busy, queued, or above the memory threshold"
            );
            return Ok(ExitCode::from(75));
        } else if let Some(detail) = response.strip_prefix("ERR ") {
            eprintln!("nodemutex: {detail}");
            return Ok(ExitCode::FAILURE);
        } else {
            eprintln!("nodemutex: unexpected response: {response}");
            return Ok(ExitCode::FAILURE);
        }
    }

    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(slot) = &granted_slot {
        command.env(DEFAULT_SLOT_ENV, slot);
        for v in extra_envs {
            command.env(v, slot);
        }
    }
    let status = command.status()?;

    drop(reader);
    drop(stream);

    let code = status.code().unwrap_or(128);
    Ok(ExitCode::from(code as u8))
}

// ── Status ──────────────────────────────────────────────────────────────────

fn run_status(resource: Option<&str>) -> io::Result<()> {
    if let Some(name) = resource {
        if let Err(msg) = validate_name(name, "resource") {
            eprintln!("nodemutex: {msg}");
            return Ok(());
        }
    }

    let endpoint = transport::endpoint_display();
    let mut stream = transport::connect().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot connect to server at {endpoint}: {e}"),
        )
    })?;
    transport::prepare_stream(&stream);

    match resource {
        Some(name) => write!(stream, "STATUS {name}\n")?,
        None => stream.write_all(b"STATUS\n")?,
    }
    stream.flush()?;

    let reader = BufReader::new(stream);
    for line in reader.lines() {
        println!("{}", line?);
    }
    Ok(())
}

// ── Main ────────────────────────────────────────────────────────────────────

fn usage() -> ! {
    eprintln!(
        "\
Usage:
  nodemutex server [--mem-threshold PCT]            Start the lock server
                                                    PCT is 0-100 (default 80).
                                                    Jobs wait while memory use
                                                    is above that percent.
                                                    NODEMUTEX_MEM_THRESHOLD
                                                    sets the default.

  nodemutex [-r|--resource NAME]
            [--slot SLOT[,SLOT...]]...              Slot pool: pick first free
            [-e|--env VAR_NAME]...                  slot from candidate list
            [--max-performance]                     hold granted GPU at max
            [--sysfs-freq BDF,TILE,GT,MIN,MAX]...   sysfs freq lock while held
            [--mem-threshold PCT]                   per-job memory percent
            [--nomem]                               start even if memory is high
            [--try-lock]                            fail with exit 75 if busy,
                                                    queued, or over the memory
                                                    threshold
            [--] CMD [ARGS...]                      and export it as VAR=slot
                                                    (default {DEFAULT_SLOT_ENV});
                                                    without --slot the resource
                                                    is held exclusively.

  nodemutex status [-r|--resource NAME]             Show queue and memory status

Resource defaults to \"{DEFAULT_RESOURCE}\" (override via NODEMUTEX_RESOURCE)."
    );
    std::process::exit(2);
}

fn parse_threshold(raw: &str) -> Result<u8, String> {
    let raw = raw.trim().trim_end_matches('%');
    match raw.parse::<u8>() {
        Ok(value) if value <= 100 => Ok(value),
        _ => Err(format!(
            "mem-threshold must be an integer from 0 to 100, got {raw}"
        )),
    }
}

fn parse_server_flags(args: &[String], env_threshold: Option<&str>) -> Result<u8, String> {
    let mut threshold = match env_threshold {
        Some(value) => parse_threshold(value)?,
        None => DEFAULT_MEM_THRESHOLD,
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--mem-threshold" {
            index += 1;
            let value = args
                .get(index)
                .ok_or_else(|| "mem-threshold needs a percent from 0 to 100".to_string())?;
            threshold = parse_threshold(value)?;
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--mem-threshold=") {
            threshold = parse_threshold(value)?;
            index += 1;
        } else {
            return Err(format!("unknown server argument: {arg}"));
        }
    }
    Ok(threshold)
}

/// `MEM <0|1> <-|PCT> <label>`. Anything else is a legacy label.
fn parse_mem_label(line: &str) -> (bool, Option<u8>, String) {
    let legacy = (false, None, line.to_string());
    let Some(rest) = line.strip_prefix("MEM ") else {
        return legacy;
    };
    let mut parts = rest.splitn(3, ' ');
    let (Some(nomem_text), Some(threshold_text), Some(label)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return legacy;
    };
    if label.is_empty() {
        return legacy;
    }
    let nomem = match nomem_text {
        "1" => true,
        "0" => false,
        _ => return (false, None, line.to_string()),
    };
    let mem_threshold = if threshold_text == "-" {
        None
    } else {
        match threshold_text.parse::<u8>() {
            Ok(value) if value <= 100 => Some(value),
            _ => return (false, None, line.to_string()),
        }
    };
    (nomem, mem_threshold, label.to_string())
}

fn default_resource() -> String {
    std::env::var("NODEMUTEX_RESOURCE").unwrap_or_else(|_| DEFAULT_RESOURCE.to_string())
}

struct ClientFlags {
    resource: Option<String>,
    slots: Vec<String>,
    envs: Vec<String>,
    freq_requests: Vec<FreqRequest>,
    gpu_freq_requests: Vec<GpuFreqRequest>,
    nomem: bool,
    mem_threshold: Option<u8>,
    try_lock: bool,
}

/// Pull `-r/--resource`, `--slot` (comma-separated, repeatable), `-e/--env`
/// (repeatable) out of `args`. Stops scanning at the first `--`.
fn extract_client_flags(args: &[String]) -> Result<(ClientFlags, Vec<String>), String> {
    let mut out: Vec<String> = Vec::with_capacity(args.len());
    let mut flags = ClientFlags {
        resource: None,
        slots: Vec::new(),
        envs: Vec::new(),
        freq_requests: Vec::new(),
        gpu_freq_requests: Vec::new(),
        nomem: false,
        mem_threshold: None,
        try_lock: false,
    };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            out.extend_from_slice(&args[i..]);
            break;
        }
        if a == "--try-lock" {
            flags.try_lock = true;
            i += 1;
            continue;
        }
        if a == "-r" || a == "--resource" {
            let next = args
                .get(i + 1)
                .ok_or_else(|| format!("{a} requires an argument"))?;
            flags.resource = Some(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--resource=") {
            flags.resource = Some(val.to_string());
            i += 1;
            continue;
        }
        if a == "--slot" {
            let next = args
                .get(i + 1)
                .ok_or_else(|| format!("{a} requires an argument"))?;
            push_slot_list(&mut flags.slots, next);
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--slot=") {
            push_slot_list(&mut flags.slots, val);
            i += 1;
            continue;
        }
        if a == "-e" || a == "--env" {
            let next = args
                .get(i + 1)
                .ok_or_else(|| format!("{a} requires an argument"))?;
            flags.envs.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--env=") {
            flags.envs.push(val.to_string());
            i += 1;
            continue;
        }
        if a == "--sysfs-freq" {
            let next = args
                .get(i + 1)
                .ok_or_else(|| format!("{a} requires an argument"))?;
            flags.freq_requests.push(parse_freq_request(next)?);
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--sysfs-freq=") {
            flags.freq_requests.push(parse_freq_request(val)?);
            i += 1;
            continue;
        }
        if a == "--max-performance" {
            flags.gpu_freq_requests.push(GpuFreqRequest {
                tile: 0,
                gt: 0,
                min_mhz: 0,
                max_mhz: 0,
            });
            i += 1;
            continue;
        }
        if a == "--nomem" {
            flags.nomem = true;
            i += 1;
            continue;
        }
        if a == "--mem-threshold" {
            let next = args
                .get(i + 1)
                .ok_or_else(|| format!("{a} requires an argument"))?;
            flags.mem_threshold = Some(parse_threshold(next)?);
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--mem-threshold=") {
            flags.mem_threshold = Some(parse_threshold(val)?);
            i += 1;
            continue;
        }
        out.push(a.clone());
        i += 1;
    }
    Ok((flags, out))
}

fn parse_freq_request(raw: &str) -> Result<FreqRequest, String> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 5 {
        return Err("--sysfs-freq expects BDF,TILE,GT,MIN_MHZ,MAX_MHZ".into());
    }
    let tile = parts[1]
        .parse::<u32>()
        .map_err(|_| "invalid --sysfs-freq tile".to_string())?;
    let gt = parts[2]
        .parse::<u32>()
        .map_err(|_| "invalid --sysfs-freq gt".to_string())?;
    let min_mhz = parts[3]
        .parse::<u32>()
        .map_err(|_| "invalid --sysfs-freq min".to_string())?;
    let max_mhz = parts[4]
        .parse::<u32>()
        .map_err(|_| "invalid --sysfs-freq max".to_string())?;
    if !valid_bdf(parts[0])
        || tile > 32
        || gt > 32
        || !valid_freq_mhz(min_mhz)
        || !valid_freq_mhz(max_mhz)
        || min_mhz > max_mhz
    {
        return Err("invalid --sysfs-freq values".into());
    }
    Ok(FreqRequest {
        bdf: parts[0].to_string(),
        tile,
        gt,
        min_mhz,
        max_mhz,
    })
}

fn push_slot_list(out: &mut Vec<String>, raw: &str) {
    for s in raw.split(',') {
        let s = s.trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
}

/// Pull just the resource flag (used for `nodemutex status`).
fn extract_resource_only(args: &[String]) -> Result<Option<String>, String> {
    let mut i = 0;
    let mut resource: Option<String> = None;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            break;
        }
        if a == "-r" || a == "--resource" {
            let next = args
                .get(i + 1)
                .ok_or_else(|| format!("{a} requires an argument"))?;
            resource = Some(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--resource=") {
            resource = Some(val.to_string());
            i += 1;
            continue;
        }
        i += 1;
    }
    Ok(resource)
}

/// Extract the command to run from args. Supports:
///   nodemutex -- sleep 10
///   nodemutex sleep 10
fn extract_cmd(args: &[String]) -> &[String] {
    if let Some(pos) = args.iter().position(|a| a == "--") {
        &args[pos + 1..]
    } else {
        &args[1..]
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
    }

    match args[1].as_str() {
        "server" => {
            let env_threshold = match std::env::var("NODEMUTEX_MEM_THRESHOLD") {
                Ok(value) if !value.trim().is_empty() => Some(value),
                _ => None,
            };
            let threshold = match parse_server_flags(&args[2..], env_threshold.as_deref()) {
                Ok(threshold) => threshold,
                Err(e) => {
                    eprintln!("nodemutex: {e}");
                    return ExitCode::from(2);
                }
            };
            if let Err(e) = run_server(threshold) {
                eprintln!("nodemutex server error: {e}");
                return ExitCode::FAILURE;
            }
        }
        "status" => {
            let resource = match extract_resource_only(&args[2..]) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("nodemutex: {e}");
                    return ExitCode::from(2);
                }
            };
            if let Err(e) = run_status(resource.as_deref()) {
                eprintln!("nodemutex: {e}");
                return ExitCode::FAILURE;
            }
        }
        _ => {
            let (flags, rest) = match extract_client_flags(&args) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("nodemutex: {e}");
                    return ExitCode::from(2);
                }
            };
            let resource = flags.resource.unwrap_or_else(default_resource);
            let cmd = extract_cmd(&rest);
            if cmd.is_empty() {
                usage();
            }
            match run_client(
                &resource,
                &flags.slots,
                &flags.envs,
                &flags.freq_requests,
                &flags.gpu_freq_requests,
                JobMem {
                    nomem: flags.nomem,
                    threshold: flags.mem_threshold,
                },
                flags.try_lock,
                cmd,
            ) {
                Ok(code) => return code,
                Err(e) => {
                    eprintln!("nodemutex: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    #[test]
    fn server_threshold_flag_overrides_env_and_default() {
        assert_eq!(parse_server_flags(&[], None).unwrap(), 80);
        assert_eq!(parse_server_flags(&[], Some("70")).unwrap(), 70);
        assert_eq!(
            parse_server_flags(&args(&["--mem-threshold", "60"]), Some("70")).unwrap(),
            60
        );
        assert_eq!(
            parse_server_flags(&args(&["--mem-threshold=90%"]), None).unwrap(),
            90
        );
    }

    #[test]
    fn rejects_threshold_outside_0_to_100() {
        let err = parse_server_flags(&args(&["--mem-threshold", "101"]), None).unwrap_err();
        assert!(err.contains("0 to 100"), "{err}");
    }

    #[test]
    fn mem_flags_stop_at_the_command_separator() {
        let (flags, rest) = extract_client_flags(&args(&[
            "nodemutex",
            "--nomem",
            "--mem-threshold",
            "50",
            "--slot",
            "cuda:0",
            "--",
            "python",
            "train.py",
            "--epochs",
            "1",
        ]))
        .unwrap();
        assert!(flags.nomem);
        assert!(!flags.try_lock);
        assert_eq!(flags.mem_threshold, Some(50));
        assert_eq!(flags.slots, args(&["cuda:0"]));
        assert_eq!(
            extract_cmd(&rest),
            args(&["python", "train.py", "--epochs", "1"]).as_slice()
        );
    }

    #[test]
    fn mem_label_carries_nomem_and_threshold() {
        let (nomem, threshold, label) = parse_mem_label("MEM 1 40 pid=9 ./train.py --epochs 1");
        assert!(nomem);
        assert_eq!(threshold, Some(40));
        assert_eq!(label, "pid=9 ./train.py --epochs 1");

        let (nomem, threshold, label) = parse_mem_label("MEM 0 - pid=9 ./train.py");
        assert!(!nomem);
        assert_eq!(threshold, None);
        assert_eq!(label, "pid=9 ./train.py");
    }

    #[test]
    fn legacy_label_uses_server_threshold() {
        let (nomem, threshold, label) = parse_mem_label("pid=9 ./train.py");
        assert!(!nomem);
        assert_eq!(threshold, None);
        assert_eq!(label, "pid=9 ./train.py");
    }
}

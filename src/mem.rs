//! Physical memory available to start new work.
//!
//! "In use" is total memory minus memory the OS can still give out.
//! Linux uses `MemAvailable` (and a cgroup limit when one is set).
//! Windows uses available physical memory. macOS and FreeBSD treat free,
//! inactive, and cached pages as available.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySample {
    pub total: u64,
    pub available: u64,
}

impl MemorySample {
    /// Used memory in tenths of a percent, rounded half up.
    /// 801 means 80.1%. `None` when total is zero.
    pub fn used_tenths(&self) -> Option<u32> {
        if self.total == 0 {
            return None;
        }
        let available = self.available.min(self.total);
        let used = self.total - available;
        let tenths = used.saturating_mul(1000).saturating_add(self.total / 2) / self.total;
        Some(u32::try_from(tenths).unwrap_or(u32::MAX))
    }
}

/// `Some(tenths)` when used memory is above `threshold` percent.
pub fn exceeds_threshold(sample: &MemorySample, threshold: u8) -> Option<u32> {
    let tenths = sample.used_tenths()?;
    if tenths > u32::from(threshold) * 10 {
        Some(tenths)
    } else {
        None
    }
}

pub fn format_percent(tenths: u32) -> String {
    format!("{}.{}%", tenths / 10, tenths % 10)
}

pub fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.0} MiB", value / MIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_status(sample: &MemorySample, threshold: u8, holding: bool) -> String {
    let Some(tenths) = sample.used_tenths() else {
        return format!("memory: unknown, threshold {threshold}%\n");
    };
    let hold = if holding { " (holding)" } else { "" };
    let available = sample.available.min(sample.total);
    format!(
        "memory: {} used, {} available / {}, threshold {threshold}%{hold}\n",
        format_percent(tenths),
        format_bytes(available),
        format_bytes(sample.total),
    )
}

/// Host memory, tightened by a cgroup limit when `cgroup` is `Some((limit, current))`.
#[cfg(any(test, target_os = "linux"))]
pub fn combine(host_total: u64, host_available: u64, cgroup: Option<(u64, u64)>) -> MemorySample {
    let mut total = host_total;
    let mut available = host_available.min(host_total);
    if let Some((limit, current)) = cgroup {
        // Unlimited cgroup v1 limits are near 2^63. Ignore those.
        if limit > 0 && limit < (1u64 << 62) {
            total = total.min(limit);
            available = available.min(limit.saturating_sub(current));
        }
    }
    if total > 0 {
        available = available.min(total);
    }
    MemorySample { total, available }
}

pub fn sample() -> Option<MemorySample> {
    sample_platform()
}

#[cfg(target_os = "linux")]
fn sample_platform() -> Option<MemorySample> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let host = parse_meminfo(&text)?;
    Some(combine(host.total, host.available, cgroup_memory()))
}

#[cfg(target_os = "macos")]
fn sample_platform() -> Option<MemorySample> {
    let total = sysctl::read_uint("hw.memsize")?;
    let pagesize = sysctl::read_uint("hw.pagesize").or_else(page_size)?;
    let (free_pages, inactive_pages) = macos_free_inactive_pages()?;
    // psutil / zabbix: available = inactive + free. `free` already includes speculative.
    let available = u64::from(free_pages)
        .saturating_add(u64::from(inactive_pages))
        .saturating_mul(pagesize);
    Some(MemorySample {
        total,
        available: available.min(total),
    })
}

#[cfg(target_os = "freebsd")]
fn sample_platform() -> Option<MemorySample> {
    let total = sysctl::read_uint("hw.physmem")?;
    let pagesize = sysctl::read_uint("hw.pagesize").or_else(page_size)?;
    let free = sysctl::read_uint("vm.stats.vm.v_free_count")?;
    let inactive = sysctl::read_uint("vm.stats.vm.v_inactive_count")?;
    let cached = sysctl::read_uint("vm.stats.vm.v_cache_count").unwrap_or(0);
    let available = free
        .saturating_add(inactive)
        .saturating_add(cached)
        .saturating_mul(pagesize);
    Some(MemorySample {
        total,
        available: available.min(total),
    })
}

#[cfg(windows)]
fn sample_platform() -> Option<MemorySample> {
    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 || status.total_phys == 0 {
        return None;
    }
    Some(MemorySample {
        total: status.total_phys,
        available: status.avail_phys.min(status.total_phys),
    })
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    windows
)))]
fn sample_platform() -> Option<MemorySample> {
    None
}

#[cfg(any(test, target_os = "linux"))]
pub fn parse_meminfo(text: &str) -> Option<MemorySample> {
    let mut total = None;
    let mut available = None;
    let mut free = None;
    let mut buffers = None;
    let mut cached = None;
    let mut sreclaimable = None;
    for line in text.lines() {
        if let Some(value) = meminfo_kb(line, "MemTotal:") {
            total = Some(value);
        } else if let Some(value) = meminfo_kb(line, "MemAvailable:") {
            available = Some(value);
        } else if let Some(value) = meminfo_kb(line, "MemFree:") {
            free = Some(value);
        } else if let Some(value) = meminfo_kb(line, "Buffers:") {
            buffers = Some(value);
        } else if let Some(value) = meminfo_kb(line, "Cached:") {
            cached = Some(value);
        } else if let Some(value) = meminfo_kb(line, "SReclaimable:") {
            sreclaimable = Some(value);
        }
    }
    let total = total?;
    let available = available.unwrap_or_else(|| {
        free.unwrap_or(0)
            .saturating_add(buffers.unwrap_or(0))
            .saturating_add(cached.unwrap_or(0))
            .saturating_add(sreclaimable.unwrap_or(0))
    });
    Some(MemorySample {
        total,
        available: available.min(total),
    })
}

#[cfg(any(test, target_os = "linux"))]
fn meminfo_kb(line: &str, key: &str) -> Option<u64> {
    let rest = line.trim().strip_prefix(key)?;
    let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

#[cfg(target_os = "linux")]
fn cgroup_memory() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    if let Some(limit) = cgroup_v2_from_text(&text) {
        return Some(limit);
    }
    cgroup_v1_from_text(&text)
}

#[cfg(target_os = "linux")]
fn cgroup_v2_from_text(text: &str) -> Option<(u64, u64)> {
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("0::") {
            return read_cgroup_v2(&cgroup_v2_dir(path)?);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn cgroup_v1_from_text(text: &str) -> Option<(u64, u64)> {
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(_id) = parts.next() else {
            continue;
        };
        let Some(controllers) = parts.next() else {
            continue;
        };
        let Some(path) = parts.next() else {
            continue;
        };
        if !controllers
            .split(',')
            .any(|controller| controller == "memory")
        {
            continue;
        }
        if path.split('/').any(|part| part == "..") {
            return None;
        }
        let dir = format!("/sys/fs/cgroup/memory{path}");
        return read_cgroup_file(
            std::path::Path::new(&dir).join("memory.limit_in_bytes"),
            std::path::Path::new(&dir).join("memory.usage_in_bytes"),
        );
    }
    None
}

#[cfg(target_os = "linux")]
fn cgroup_v2_dir(proc_path: &str) -> Option<std::path::PathBuf> {
    if proc_path.split('/').any(|part| part == "..") {
        return None;
    }
    let root = std::path::Path::new("/sys/fs/cgroup");
    if proc_path.is_empty() || proc_path == "/" {
        return Some(root.to_path_buf());
    }
    if !proc_path.starts_with('/') {
        return None;
    }
    Some(root.join(proc_path.trim_start_matches('/')))
}

#[cfg(target_os = "linux")]
fn read_cgroup_v2(start: &std::path::Path) -> Option<(u64, u64)> {
    let root = std::path::Path::new("/sys/fs/cgroup");
    let mut dir = start.to_path_buf();
    loop {
        let max_text = std::fs::read_to_string(dir.join("memory.max")).ok()?;
        let max_text = max_text.trim();
        if max_text != "max" {
            return read_cgroup_numbers(
                max_text,
                &std::fs::read_to_string(dir.join("memory.current")).ok()?,
            );
        }
        if dir == root {
            return None;
        }
        dir = dir.parent()?.to_path_buf();
        if !dir.starts_with(root) {
            return None;
        }
    }
}

#[cfg(target_os = "linux")]
fn read_cgroup_file(
    limit_path: std::path::PathBuf,
    current_path: std::path::PathBuf,
) -> Option<(u64, u64)> {
    let limit = std::fs::read_to_string(limit_path).ok()?;
    let current = std::fs::read_to_string(current_path).ok()?;
    read_cgroup_numbers(&limit, &current)
}

#[cfg(target_os = "linux")]
fn read_cgroup_numbers(limit: &str, current: &str) -> Option<(u64, u64)> {
    let limit: u64 = limit.trim().parse().ok()?;
    let current: u64 = current.trim().parse().ok()?;
    if limit == 0 || limit >= (1u64 << 62) {
        return None;
    }
    Some((limit, current))
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn page_size() -> Option<u64> {
    unsafe extern "C" {
        fn getpagesize() -> i32;
    }
    let size = unsafe { getpagesize() };
    if size > 0 { Some(size as u64) } else { None }
}

#[cfg(target_os = "macos")]
fn macos_free_inactive_pages() -> Option<(u32, u32)> {
    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        fn host_statistics64(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
        static mach_task_self_: u32;
    }

    const HOST_VM_INFO64: i32 = 4;
    // Current vm_statistics64 is 40 integer_t slots. Older kernels used 38.
    // The counts we need are the first fields and have been stable.
    // u32 slots match natural_t / integer_t and stay aligned for the kernel write.
    // free_count is slot 0, inactive_count is slot 2.
    let mut raw = [0u32; 64];
    for count_try in [40u32, 38, 36] {
        raw.fill(0);
        let mut count = count_try;
        let host = unsafe { mach_host_self() };
        let rc = unsafe {
            host_statistics64(
                host,
                HOST_VM_INFO64,
                raw.as_mut_ptr() as *mut i32,
                &mut count,
            )
        };
        let task = unsafe { mach_task_self_ };
        unsafe {
            mach_port_deallocate(task, host);
        }
        if rc == 0 && count >= 3 {
            return Some((raw[0], raw[2]));
        }
    }
    None
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
mod sysctl {
    use std::ptr::null_mut;

    unsafe extern "C" {
        fn sysctlbyname(
            name: *const i8,
            oldp: *mut u8,
            oldlenp: *mut usize,
            newp: *mut u8,
            newlen: usize,
        ) -> i32;
    }

    pub fn read_uint(name: &str) -> Option<u64> {
        let mut cname = Vec::with_capacity(name.len() + 1);
        cname.extend_from_slice(name.as_bytes());
        cname.push(0);
        if let Some(value) = read_probed(&cname) {
            return Some(value);
        }
        for size in [8usize, 4] {
            if let Some(value) = read_exact(&cname, size) {
                return Some(value);
            }
        }
        None
    }

    fn read_probed(name: &[u8]) -> Option<u64> {
        let mut len = 0usize;
        let rc = unsafe {
            sysctlbyname(
                name.as_ptr() as *const i8,
                null_mut(),
                &mut len,
                null_mut(),
                0,
            )
        };
        if rc != 0 || !(1..=8).contains(&len) {
            return None;
        }
        read_exact(name, len)
    }

    fn read_exact(name: &[u8], size: usize) -> Option<u64> {
        let mut buf = 0u64;
        let mut len = size;
        let rc = unsafe {
            sysctlbyname(
                name.as_ptr() as *const i8,
                (&mut buf as *mut u64).cast(),
                &mut len,
                null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        let bytes = buf.to_ne_bytes();
        Some(match len {
            1 => u64::from(bytes[0]),
            2 => u64::from(u16::from_ne_bytes(bytes[..2].try_into().ok()?)),
            4 => u64::from(u32::from_ne_bytes(bytes[..4].try_into().ok()?)),
            8 => buf,
            _ => return None,
        })
    }
}

#[cfg(windows)]
#[repr(C)]
struct MemoryStatusEx {
    length: u32,
    memory_load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_page_file: u64,
    avail_page_file: u64,
    total_virtual: u64,
    avail_virtual: u64,
    avail_extended_virtual: u64,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_prefers_memavailable() {
        let text = "\
MemTotal:       1000000 kB
MemFree:         100000 kB
MemAvailable:    400000 kB
Buffers:          10000 kB
Cached:           20000 kB
";
        let sample = parse_meminfo(text).unwrap();
        assert_eq!(sample.total, 1000000 * 1024);
        assert_eq!(sample.available, 400000 * 1024);
        assert_eq!(sample.used_tenths(), Some(600));
    }

    #[test]
    fn meminfo_falls_back_when_memavailable_is_missing() {
        let text = "\
MemTotal:       1000 kB
MemFree:         100 kB
Buffers:          50 kB
Cached:           25 kB
SReclaimable:     25 kB
";
        let sample = parse_meminfo(text).unwrap();
        assert_eq!(sample.available, 200 * 1024);
        assert_eq!(sample.used_tenths(), Some(800));
    }

    #[test]
    fn threshold_allows_equal_percent() {
        let sample = MemorySample {
            total: 1000,
            available: 200,
        };
        assert_eq!(sample.used_tenths(), Some(800));
        assert_eq!(exceeds_threshold(&sample, 80), None);
        assert_eq!(exceeds_threshold(&sample, 79), Some(800));
    }

    #[test]
    fn threshold_rounds_half_up() {
        // 80.05% of 100000 = 80050 used, 19950 available.
        let sample = MemorySample {
            total: 100_000,
            available: 19_950,
        };
        assert_eq!(sample.used_tenths(), Some(801));
        assert_eq!(exceeds_threshold(&sample, 80), Some(801));
    }

    #[test]
    fn cgroup_limit_tightens_host_memory() {
        let sample = combine(1000, 800, Some((500, 450)));
        assert_eq!(sample.total, 500);
        assert_eq!(sample.available, 50);
        assert_eq!(exceeds_threshold(&sample, 80), Some(900));
    }

    #[test]
    fn unlimited_cgroup_is_ignored() {
        let sample = combine(1000, 800, Some((1u64 << 62, 10)));
        assert_eq!(sample.total, 1000);
        assert_eq!(sample.available, 800);
    }

    #[test]
    fn zero_total_is_unknown() {
        let sample = MemorySample {
            total: 0,
            available: 0,
        };
        assert_eq!(sample.used_tenths(), None);
        assert_eq!(exceeds_threshold(&sample, 80), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_memory_status_layout() {
        assert_eq!(std::mem::size_of::<MemoryStatusEx>(), 64);
        assert_eq!(std::mem::align_of::<MemoryStatusEx>(), 8);
    }

    #[test]
    fn live_sample_is_plausible() {
        let Some(sample) = sample() else {
            return;
        };
        assert!(sample.total > 0);
        assert!(sample.available <= sample.total);
        let tenths = sample.used_tenths().unwrap();
        assert!(tenths <= 1000);
    }
}

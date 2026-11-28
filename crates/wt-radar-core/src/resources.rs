//! Cross-platform RSS memory inspection and resource ceiling guard.
//!
//! Enforces the lightweight daemon memory budget (`PolicyConfig.resources.max_rss_mb`,
//! default 30 MB) by gracefully degrading deep AST parsing when RSS approaches or
//! exceeds the configured ceiling.

use wt_radar_proto::ResourceLimits;

/// Point-in-time snapshot of process memory usage against configured limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceSnapshot {
    pub rss_bytes: u64,
    pub max_rss_bytes: u64,
    pub degraded_ast: bool,
}

/// Evaluates live process RSS against [`ResourceLimits`].
#[derive(Debug, Clone)]
pub struct ResourceGuard {
    max_rss_bytes: u64,
}

impl ResourceGuard {
    /// Construct a guard from [`ResourceLimits`].
    pub fn new(limits: &ResourceLimits) -> Self {
        let max_rss_bytes = u64::from(limits.max_rss_mb).saturating_mul(1024 * 1024);
        Self { max_rss_bytes }
    }

    /// Construct a guard with an explicit byte ceiling (useful for tests).
    pub fn with_max_rss_bytes(max_rss_bytes: u64) -> Self {
        Self { max_rss_bytes }
    }

    /// Configured maximum RSS ceiling in bytes.
    pub fn max_rss_bytes(&self) -> u64 {
        self.max_rss_bytes
    }

    /// Returns `true` if `rss_bytes` exceeds the configured ceiling and deep AST
    /// scans should be shed to keep the daemon within budget.
    pub fn should_degrade_for_rss(&self, rss_bytes: u64) -> bool {
        self.max_rss_bytes > 0 && rss_bytes >= self.max_rss_bytes
    }

    /// Sample live process RSS and return whether AST analysis should degrade.
    pub fn should_degrade_ast(&self) -> bool {
        self.should_degrade_for_rss(current_rss_bytes())
    }

    /// Capture a [`ResourceSnapshot`] using live process RSS.
    pub fn snapshot(&self) -> ResourceSnapshot {
        let rss_bytes = current_rss_bytes();
        ResourceSnapshot {
            rss_bytes,
            max_rss_bytes: self.max_rss_bytes,
            degraded_ast: self.should_degrade_for_rss(rss_bytes),
        }
    }
}

/// Read the current process's Resident Set Size (RSS) in bytes.
///
/// - **macOS**: queries `task_info(MACH_TASK_BASIC_INFO)` for live `resident_size`,
///   falling back to `getrusage(RUSAGE_SELF)` if `task_info` is unavailable.
/// - **Linux**: parses `/proc/self/statm` resident page count multiplied by system page size.
/// - **Other platforms**: returns `0`.
pub fn current_rss_bytes() -> u64 {
    #[cfg(target_os = "macos")]
    {
        macos_rss_bytes()
    }

    #[cfg(target_os = "linux")]
    {
        linux_rss_bytes()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        0
    }
}

#[cfg(target_os = "macos")]
fn macos_rss_bytes() -> u64 {
    // Mach `MACH_TASK_BASIC_INFO` = 20; struct layout from `<mach/task_info.h>`.
    const MACH_TASK_BASIC_INFO: u32 = 20;
    const KERN_SUCCESS: i32 = 0;

    #[repr(C)]
    struct TimeValue {
        seconds: i32,
        microseconds: i32,
    }

    #[repr(C)]
    struct MachTaskBasicInfo {
        virtual_size: u64,
        resident_size: u64,
        resident_size_max: u64,
        user_time: TimeValue,
        system_time: TimeValue,
        policy: i32,
        suspend_count: i32,
    }

    extern "C" {
        static mach_task_self_: u32;
        fn task_info(
            target_task: u32,
            flavor: u32,
            task_info_out: *mut u32,
            task_info_out_cnt: *mut u32,
        ) -> i32;
    }

    let mut info = std::mem::MaybeUninit::<MachTaskBasicInfo>::zeroed();
    let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<u32>()) as u32;

    // SAFETY: `info` is properly sized and aligned for `MACH_TASK_BASIC_INFO` and
    // `count` carries its exact word count per Mach `task_info` ABI.
    let kr = unsafe {
        task_info(
            mach_task_self_,
            MACH_TASK_BASIC_INFO,
            info.as_mut_ptr().cast::<u32>(),
            &mut count,
        )
    };

    if kr == KERN_SUCCESS {
        // SAFETY: `task_info` returned `KERN_SUCCESS`, so `info` is initialized.
        let basic = unsafe { info.assume_init() };
        if basic.resident_size > 0 {
            return basic.resident_size;
        }
    }

    // Fallback: `getrusage` reports `ru_maxrss` in bytes on macOS.
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is valid writable memory for `getrusage`.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0 {
        // SAFETY: `getrusage` succeeded.
        let usage = unsafe { usage.assume_init() };
        if usage.ru_maxrss > 0 {
            return usage.ru_maxrss as u64;
        }
    }

    0
}

#[cfg(target_os = "linux")]
fn linux_rss_bytes() -> u64 {
    let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let Some(resident_pages) = statm
        .split_whitespace()
        .nth(1)
        .and_then(|field| field.parse::<u64>().ok())
    else {
        return 0;
    };
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a standard read-only POSIX query.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = if page_size > 0 {
        page_size as u64
    } else {
        4096
    };
    resident_pages.saturating_mul(page_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_rss_bytes_returns_nonzero_on_supported_unix() {
        let rss = current_rss_bytes();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(rss > 0, "expected positive RSS measurement, got {rss}");
        let _ = rss;
    }

    #[test]
    fn resource_guard_triggers_degradation_above_ceiling() {
        let limits = ResourceLimits {
            max_rss_mb: 30,
            ..ResourceLimits::default()
        };
        let guard = ResourceGuard::new(&limits);
        assert_eq!(guard.max_rss_bytes(), 30 * 1024 * 1024);
        assert!(!guard.should_degrade_for_rss(10 * 1024 * 1024));
        assert!(guard.should_degrade_for_rss(30 * 1024 * 1024));
        assert!(guard.should_degrade_for_rss(45 * 1024 * 1024));

        let tiny = ResourceGuard::with_max_rss_bytes(1);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(tiny.snapshot().degraded_ast);
        let _ = tiny;
    }
}

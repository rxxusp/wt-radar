//! Cross-platform live process RSS memory measurement (`< 30 MB` budget verification).

use serde::{Deserialize, Serialize};

/// Snapshot of the current process's resident set size (RSS).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MemorySnapshot {
    pub live_rss_bytes: u64,
    pub peak_rss_bytes: u64,
}

impl MemorySnapshot {
    pub fn live_rss_mb(&self) -> f64 {
        self.live_rss_bytes as f64 / (1024.0 * 1024.0)
    }

    pub fn peak_rss_mb(&self) -> f64 {
        self.peak_rss_bytes as f64 / (1024.0 * 1024.0)
    }
}

/// Read the current process's live and peak RSS in bytes.
///
/// - On macOS: queries `task_info(mach_task_self_, MACH_TASK_BASIC_INFO, ...)`.
/// - On Linux: parses `/proc/self/statm` (live RSS) and `/proc/self/status` (`VmHWM`).
/// - On other platforms: returns zeros cleanly without panicking.
pub fn current_memory_snapshot() -> MemorySnapshot {
    #[cfg(target_os = "macos")]
    {
        macos_memory_snapshot()
    }
    #[cfg(target_os = "linux")]
    {
        linux_memory_snapshot()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        MemorySnapshot {
            live_rss_bytes: 0,
            peak_rss_bytes: 0,
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_memory_snapshot() -> MemorySnapshot {
    const MACH_TASK_BASIC_INFO: u32 = 20;
    const KERN_SUCCESS: i32 = 0;

    #[repr(C)]
    #[derive(Default)]
    struct TimeValue {
        seconds: i32,
        microseconds: i32,
    }

    #[repr(C)]
    #[derive(Default)]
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
            task_info_out: *mut MachTaskBasicInfo,
            task_info_out_cnt: *mut u32,
        ) -> i32;
    }

    let mut info = MachTaskBasicInfo::default();
    let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<u32>()) as u32;

    // SAFETY: `info` is a repr(C) struct matching `<mach/task_info.h>` `mach_task_basic_info`,
    // and `count` holds its exact size in `natural_t` (u32) units.
    let kr = unsafe { task_info(mach_task_self_, MACH_TASK_BASIC_INFO, &mut info, &mut count) };
    if kr == KERN_SUCCESS {
        MemorySnapshot {
            live_rss_bytes: info.resident_size,
            peak_rss_bytes: info.resident_size_max.max(info.resident_size),
        }
    } else {
        MemorySnapshot {
            live_rss_bytes: 0,
            peak_rss_bytes: 0,
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_memory_snapshot() -> MemorySnapshot {
    let page_size = linux_page_size();
    let live_rss_bytes = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|content| content.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|pages| pages.saturating_mul(page_size))
        .unwrap_or(0);

    let peak_rss_bytes = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                let rest = line.strip_prefix("VmHWM:")?;
                let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                Some(kb.saturating_mul(1024))
            })
        })
        .unwrap_or(live_rss_bytes);

    MemorySnapshot {
        live_rss_bytes,
        peak_rss_bytes: peak_rss_bytes.max(live_rss_bytes),
    }
}

#[cfg(target_os = "linux")]
fn linux_page_size() -> u64 {
    extern "C" {
        fn sysconf(name: i32) -> i64;
    }
    const SC_PAGESIZE: i32 = 30;
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a standard POSIX query with no side effects.
    let size = unsafe { sysconf(SC_PAGESIZE) };
    if size > 0 {
        size as u64
    } else {
        4096
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_snapshot_reports_positive_rss_on_supported_os() {
        let snap = current_memory_snapshot();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            assert!(
                snap.live_rss_bytes > 0,
                "expected positive live RSS on macOS/Linux"
            );
            assert!(snap.peak_rss_bytes >= snap.live_rss_bytes);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            assert_eq!(snap.live_rss_bytes, 0);
            assert_eq!(snap.peak_rss_bytes, 0);
        }
    }
}

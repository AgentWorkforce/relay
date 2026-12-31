//! What a process start time counts, and when that was.

use super::ProcessInfo;

/// What a process start time counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartClock {
    /// Linux: clock ticks since boot. Claude Code records the same number.
    Ticks,
    /// macOS: microseconds since the epoch. Claude Code records a UTC
    /// `ctime`-style string with whole seconds.
    Micros,
    /// Windows: microseconds since the epoch, from the process's creation
    /// time. What Claude Code records there is matched in each form it
    /// could take (see `windows_start_matches`).
    Windows,
}

/// When `process` started, in milliseconds since the epoch. Linux counts
/// clock ticks since boot, read against the boot time in `/proc/stat`;
/// `None` where that cannot be read.
pub(crate) fn start_epoch_ms(clock: StartClock, process: &ProcessInfo) -> Option<i64> {
    match clock {
        StartClock::Micros | StartClock::Windows => i64::try_from(process.start / 1_000).ok(),
        StartClock::Ticks => linux_boot_ms_and_tick_rate().and_then(|(boot_ms, ticks)| {
            let since_boot = i64::try_from(process.start.checked_mul(1_000)? / ticks).ok()?;
            boot_ms.checked_add(since_boot)
        }),
    }
}

/// The boot time in milliseconds since the epoch, on Linux. Its process
/// start times count `USER_HZ` ticks, which Linux fixes at 100 a second.
#[cfg(target_os = "linux")]
fn linux_boot_ms_and_tick_rate() -> Option<(i64, u64)> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let boot: i64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some((boot.saturating_mul(1_000), 100))
}

#[cfg(not(target_os = "linux"))]
fn linux_boot_ms_and_tick_rate() -> Option<(i64, u64)> {
    None
}

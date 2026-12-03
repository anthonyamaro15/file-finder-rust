//! Formatting utilities for file sizes, counts, dates, permissions and paths.

use std::path::{is_separator, MAIN_SEPARATOR_STR};
use std::time::{SystemTime, UNIX_EPOCH};

/// Format a count with thousands separators, e.g. 1234567 -> "1,234,567".
pub fn format_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Unix permission bits as `rwxr-xr-x`.
pub fn permission_bits(mode: u32) -> String {
    (0..9)
        .rev()
        .map(|bit| {
            if mode & (1 << bit) != 0 {
                ['x', 'w', 'r'][bit % 3]
            } else {
                '-'
            }
        })
        .collect()
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Local date and time like "Oct 24, 2026 at 3:41 PM", or `None` when the system
/// can't convert it.
pub fn format_local_time(time: SystemTime) -> Option<String> {
    let local = local_time(time)?;
    let hour = match local.tm_hour % 12 {
        0 => 12,
        hour => hour,
    };
    Some(format!(
        "{} {}, {} at {}:{:02} {}",
        MONTHS.get(usize::try_from(local.tm_mon).ok()?)?,
        local.tm_mday,
        local.tm_year + 1900,
        hour,
        local.tm_min,
        if local.tm_hour < 12 { "AM" } else { "PM" }
    ))
}

/// `time` broken down in the local time zone, or `None` when the system can't convert it.
#[cfg(unix)]
pub fn local_time(time: SystemTime) -> Option<libc::tm> {
    let seconds = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => libc::time_t::try_from(after.as_secs()).ok()?,
        Err(before) => -libc::time_t::try_from(before.duration().as_secs()).ok()?,
    };
    // SAFETY: zero is valid for tm, and both pointers refer to live values.
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&seconds, &mut local) }.is_null() {
        return None;
    }
    Some(local)
}

/// `time` broken down in the local time zone, using the zone's daylight saving rules
/// for that year, or `None` when the system can't convert it. `tm_wday`, `tm_yday` and
/// `tm_isdst` are left at zero.
#[cfg(windows)]
pub fn local_time(time: SystemTime) -> Option<libc::tm> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, GetDynamicTimeZoneInformation, SystemTimeToTzSpecificLocalTimeEx,
        DYNAMIC_TIME_ZONE_INFORMATION, TIME_ZONE_ID_INVALID,
    };

    let intervals = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => UNIX_EPOCH_INTERVALS + (after.as_nanos() / 100) as i128,
        Err(before) => UNIX_EPOCH_INTERVALS - (before.duration().as_nanos() / 100) as i128,
    };
    let intervals = u64::try_from(intervals).ok()?;
    let file_time = FILETIME {
        dwLowDateTime: intervals as u32,
        dwHighDateTime: (intervals >> 32) as u32,
    };
    // SAFETY: zero is valid for these plain structs, and every pointer refers to a live value.
    let mut zone: DYNAMIC_TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        if GetDynamicTimeZoneInformation(&mut zone) == TIME_ZONE_ID_INVALID
            || FileTimeToSystemTime(&file_time, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTimeEx(&zone, &utc, &mut local) == 0
        {
            return None;
        }
    }
    // SAFETY: zero is valid for tm.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = i32::from(local.wYear) - 1900;
    tm.tm_mon = i32::from(local.wMonth) - 1;
    tm.tm_mday = i32::from(local.wDay);
    tm.tm_hour = i32::from(local.wHour);
    tm.tm_min = i32::from(local.wMinute);
    tm.tm_sec = i32::from(local.wSecond);
    Some(tm)
}

/// The moment named by the local date and time in `local`, using the zone's daylight
/// saving rules for that date: the inverse of [`local_time`]. Only the date and time
/// fields are read. `None` when the system can't convert it.
#[cfg(windows)]
pub fn time_from_local(local: &libc::tm) -> Option<SystemTime> {
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        GetDynamicTimeZoneInformation, SystemTimeToFileTime, TzSpecificLocalTimeToSystemTimeEx,
        DYNAMIC_TIME_ZONE_INFORMATION, TIME_ZONE_ID_INVALID,
    };

    let field = |value: i32| u16::try_from(value).ok();
    let local = SYSTEMTIME {
        wYear: field(local.tm_year + 1900)?,
        wMonth: field(local.tm_mon + 1)?,
        wDayOfWeek: 0,
        wDay: field(local.tm_mday)?,
        wHour: field(local.tm_hour)?,
        wMinute: field(local.tm_min)?,
        wSecond: field(local.tm_sec)?,
        wMilliseconds: 0,
    };
    // SAFETY: zero is valid for these plain structs, and every pointer refers to a live value.
    let mut zone: DYNAMIC_TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut file_time: FILETIME = unsafe { std::mem::zeroed() };
    unsafe {
        if GetDynamicTimeZoneInformation(&mut zone) == TIME_ZONE_ID_INVALID
            || TzSpecificLocalTimeToSystemTimeEx(&zone, &local, &mut utc) == 0
            || SystemTimeToFileTime(&utc, &mut file_time) == 0
        {
            return None;
        }
    }
    let intervals = (i128::from(file_time.dwHighDateTime) << 32)
        + i128::from(file_time.dwLowDateTime)
        - UNIX_EPOCH_INTERVALS;
    let magnitude = intervals.unsigned_abs();
    let duration = Duration::new(
        u64::try_from(magnitude / 10_000_000).ok()?,
        u32::try_from(magnitude % 10_000_000 * 100).ok()?,
    );
    if intervals >= 0 {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
    }
}

/// FILETIME counts 100 ns intervals since 1601.
#[cfg(windows)]
const UNIX_EPOCH_INTERVALS: i128 = 116_444_736_000_000_000;

/// A moment's local calendar date and time, worked out once when an item is read so
/// that drawing never asks the time zone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalStamp {
    pub year: i32,
    /// 0 for January.
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
}

/// `time` in the local time zone, or `None` when the system can't convert it.
pub fn local_stamp(time: SystemTime) -> Option<LocalStamp> {
    let local = local_time(time)?;
    Some(LocalStamp {
        year: local.tm_year + 1900,
        month: u8::try_from(local.tm_mon).ok()?,
        day: u8::try_from(local.tm_mday).ok()?,
        hour: u8::try_from(local.tm_hour).ok()?,
        minute: u8::try_from(local.tm_min).ok()?,
    })
}

/// A list's label for a modified time, by its calendar day and year against `today`:
/// "09:15" on the same day, "Oct 21" in the same year, else "2024"; blank without one.
pub fn date_label(stamp: Option<LocalStamp>, today: LocalStamp) -> String {
    let Some(stamp) = stamp else {
        return String::new();
    };
    if stamp.year != today.year {
        stamp.year.to_string()
    } else if (stamp.month, stamp.day) != (today.month, today.day) {
        let month = MONTHS.get(usize::from(stamp.month)).unwrap_or(&"");
        format!("{month} {:>2}", stamp.day)
    } else {
        format!("{:02}:{:02}", stamp.hour, stamp.minute)
    }
}

/// The status line's word for a modified time against `today`: "today 09:15" on the
/// same day, "Oct 23" in the same year, else "Oct 23 2024".
pub fn modified_text(stamp: LocalStamp, today: LocalStamp) -> String {
    let month = MONTHS.get(usize::from(stamp.month)).unwrap_or(&"");
    if stamp.year != today.year {
        format!("{month} {} {}", stamp.day, stamp.year)
    } else if (stamp.month, stamp.day) != (today.month, today.day) {
        format!("{month} {}", stamp.day)
    } else {
        format!("today {:02}:{:02}", stamp.hour, stamp.minute)
    }
}

/// Format a file size in bytes to a human-readable string.
///
/// # Examples
/// - 512 -> "512 B"
/// - 1536 -> "1.5 KB"
/// - 1048576 -> "1.0 MB"
pub fn format_file_size(size: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut size = size as f64;
    let mut unit_index = 0;

    while size >= 1024.0 && unit_index < UNITS.len() - 1 {
        size /= 1024.0;
        unit_index += 1;
    }

    if unit_index == 0 {
        format!("{} {}", size as u64, UNITS[unit_index])
    } else {
        format!("{:.1} {}", size, UNITS[unit_index])
    }
}

/// Replace home directory prefix with ~ for display purposes. The rest keeps its own
/// separators, so it reads `~\projects` on Windows.
///
/// # Examples
/// - "/Users/foo/projects/rust" -> "~/projects/rust"
/// - "/etc/config" -> "/etc/config" (non-home path unchanged)
/// - "/" -> "/" (root unchanged)
pub fn replace_home_with_tilde(path: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        if let Some(remainder) = path.strip_prefix(home_str.as_ref()) {
            if remainder.is_empty() {
                return "~".to_string();
            } else if remainder.starts_with(is_separator) {
                return format!("~{}", remainder);
            }
        }
    }
    path.to_string()
}

/// Compress a single path segment to fit display constraints.
/// Keeps first 3 characters and adds "..." if segment is longer than 6 chars.
/// Uses chars() to handle multi-byte UTF-8 safely.
fn compress_segment(segment: &str) -> String {
    let char_count = segment.chars().count();
    if char_count <= 6 {
        segment.to_string()
    } else {
        let prefix: String = segment.chars().take(3).collect();
        format!("{}...", prefix)
    }
}

/// Format a path for display within a given width constraint.
/// Combines home directory replacement with smart compression.
///
/// # Algorithm
/// 1. Replace home directory with ~
/// 2. If path fits within max_width, return as-is
/// 3. Otherwise, compress middle segments (keeping first 3 chars + "...")
/// 4. Always preserve last segment (current directory name)
///
/// # Examples
/// - "~/projects/rust/file-finder-rust/src/render" with width 35
/// - Result: "~/pro.../rus.../file.../src/render"
pub fn format_path_for_display(path: &str, max_width: usize) -> String {
    // Step 1: Replace home with tilde
    let normalized = replace_home_with_tilde(path);

    // Step 2: If it fits, return as-is
    if normalized.len() <= max_width {
        return normalized;
    }

    // Step 3: Handle very small widths
    if max_width < 5 {
        return "...".chars().take(max_width).collect();
    }

    // Step 4: Parse path components
    let sep = MAIN_SEPARATOR_STR;
    let is_home_path = normalized.starts_with('~');
    let is_absolute = normalized.starts_with(is_separator);

    let path_without_prefix = if is_home_path {
        &normalized[1..] // Remove ~
    } else {
        &normalized
    };

    let mut segments: Vec<&str> = path_without_prefix
        .split(is_separator)
        .filter(|s| !s.is_empty())
        .collect();

    if segments.is_empty() {
        return normalized;
    }

    if segments.len() == 1 {
        // Single segment - truncate with ellipsis if needed
        return truncate_end(&normalized, max_width);
    }

    // Step 5: Calculate space budget. What's kept whole before the segments: "~/" or
    // "/", and on Windows the "\\" before a UNC server or a drive's "C:\".
    let lead = if is_home_path {
        format!("~{sep}")
    } else if cfg!(windows) && normalized.starts_with(r"\\") {
        r"\\".to_string()
    } else if cfg!(windows) && !is_absolute && segments[0].ends_with(':') {
        format!("{}{sep}", segments.remove(0))
    } else if is_absolute {
        sep.to_string()
    } else {
        String::new()
    };
    let prefix_len = lead.len();

    let last_segment = segments.last().unwrap();
    let last_segment_space = last_segment.len() + 1; // "/" + segment

    // If even last segment doesn't fit with prefix
    if prefix_len + last_segment_space > max_width {
        return truncate_end(&normalized, max_width);
    }

    // Step 6: Build result working backwards from second-to-last segment
    let available = max_width - prefix_len - last_segment.len();
    let middle_segments = &segments[..segments.len() - 1];

    let mut result_parts: Vec<String> = Vec::new();
    let mut used_width = 0;

    // Process segments from end to beginning (right to left)
    for segment in middle_segments.iter().rev() {
        let full_len = segment.len() + 1; // "/" + segment

        if used_width + full_len <= available {
            // Segment fits fully
            result_parts.insert(0, segment.to_string());
            used_width += full_len;
        } else {
            // Try compressed version
            let compressed = compress_segment(segment);
            let compressed_len = compressed.len() + 1;

            if used_width + compressed_len <= available {
                result_parts.insert(0, compressed);
                used_width += compressed_len;
            } else if used_width + 4 <= available {
                // Can't fit even compressed, add "..." and stop
                result_parts.insert(0, "...".to_string());
                break;
            } else {
                // Can't fit anything more
                break;
            }
        }
    }

    // Step 7: Reconstruct path
    if result_parts.is_empty() {
        format!("{}{}", lead, last_segment)
    } else {
        format!("{}{}{}{}", lead, result_parts.join(sep), sep, last_segment)
    }
}

/// Truncate a string at the end with ellipsis.
/// Uses chars() to handle multi-byte UTF-8 safely.
fn truncate_end(s: &str, max_width: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= max_width {
        s.to_string()
    } else if max_width <= 3 {
        "...".chars().take(max_width).collect()
    } else {
        let prefix: String = s.chars().take(max_width - 3).collect();
        format!("{}...", prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_separators_group_digits_from_the_right() {
        for (n, expected) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1,000"),
            (56_789, "56,789"),
            (1_234_567, "1,234,567"),
            (u64::MAX, "18,446,744,073,709,551,615"),
        ] {
            assert_eq!(format_thousands(n), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_time_reads_the_same_in_any_time_zone() {
        // Noon UTC mid-month is the same local month everywhere, far from DST changes.
        for (noon_utc, month) in [(1_768_478_400, "Jan"), (1_784_116_800, "Jul")] {
            let timestamp: libc::time_t = noon_utc;
            // SAFETY: zero is valid for tm, and both pointers refer to live values.
            let mut local: libc::tm = unsafe { std::mem::zeroed() };
            assert!(!unsafe { libc::localtime_r(&timestamp, &mut local) }.is_null());
            let midnight = timestamp
                - libc::time_t::from(local.tm_hour * 3600 + local.tm_min * 60 + local.tm_sec);
            for (offset, time) in [
                (0, "12:00 AM"),
                (9 * 3600 + 5 * 60, "9:05 AM"),
                (12 * 3600, "12:00 PM"),
                (15 * 3600 + 41 * 60, "3:41 PM"),
            ] {
                let at = UNIX_EPOCH + std::time::Duration::from_secs((midnight + offset) as u64);
                assert_eq!(
                    format_local_time(at).unwrap(),
                    format!("{month} {}, 2026 at {time}", local.tm_mday)
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn local_time_reads_the_same_in_any_time_zone_on_windows() {
        use windows_sys::Win32::System::Time::{
            GetTimeZoneInformationForYear, TIME_ZONE_INFORMATION,
        };
        // SAFETY: zero is valid for the struct; a null zone means the machine's own.
        let mut zone: TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
        assert_ne!(
            unsafe { GetTimeZoneInformationForYear(2026, std::ptr::null(), &mut zone) },
            0
        );
        // Minutes ahead of UTC outside and during daylight saving time.
        let standard = -(zone.Bias + zone.StandardBias);
        let daylight = -(zone.Bias + zone.DaylightBias);

        let mut offsets = Vec::new();
        // Noon UTC mid-month is the same local month everywhere, far from DST changes.
        for (noon_utc, month) in [(1_768_478_400_u64, "Jan"), (1_784_116_800, "Jul")] {
            let local = local_time(UNIX_EPOCH + std::time::Duration::from_secs(noon_utc)).unwrap();
            let since_midnight = u64::try_from(local.tm_hour * 3600 + local.tm_min * 60).unwrap()
                + u64::try_from(local.tm_sec).unwrap();
            let offset = (local.tm_mday - 15) * 24 * 60 + local.tm_hour * 60 + local.tm_min - 720;
            assert!(
                offset == standard || offset == daylight,
                "{month}: {offset}"
            );
            offsets.push(offset);

            let midnight = noon_utc - since_midnight;
            for (after, time) in [
                (0, "12:00 AM"),
                (9 * 3600 + 5 * 60, "9:05 AM"),
                (12 * 3600, "12:00 PM"),
                (15 * 3600 + 41 * 60, "3:41 PM"),
            ] {
                let at = UNIX_EPOCH + std::time::Duration::from_secs(midnight + after);
                assert_eq!(
                    format_local_time(at).unwrap(),
                    format!("{month} {}, 2026 at {time}", local.tm_mday)
                );
            }
        }
        // A zone with daylight saving time has it in only one of the two months.
        if zone.DaylightDate.wMonth != 0 && standard != daylight {
            assert_ne!(offsets[0], offsets[1]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn time_from_local_inverts_local_time_on_windows() {
        // Winter and summer instants in any zone, plus one before 1970.
        for seconds in [1_768_478_401_i64, 1_784_116_803, -315_575_999] {
            let magnitude = std::time::Duration::from_secs(seconds.unsigned_abs());
            let at = if seconds >= 0 {
                UNIX_EPOCH + magnitude
            } else {
                UNIX_EPOCH - magnitude
            };
            let local = local_time(at).unwrap();
            assert_eq!(time_from_local(&local), Some(at), "{seconds}");
        }
        // SAFETY: zero is valid for tm.
        let mut impossible: libc::tm = unsafe { std::mem::zeroed() };
        impossible.tm_year = 126;
        impossible.tm_mon = 1;
        impossible.tm_mday = 30;
        assert_eq!(time_from_local(&impossible), None);
    }

    #[test]
    fn date_labels_read_against_today() {
        let at = |year, month, day, hour, minute| {
            Some(LocalStamp {
                year,
                month,
                day,
                hour,
                minute,
            })
        };
        let today = at(2026, 9, 25, 14, 30).unwrap();
        for (stamp, label) in [
            (at(2026, 9, 25, 9, 15), "09:15"),
            (at(2026, 9, 21, 18, 0), "Oct 21"),
            (at(2026, 2, 3, 0, 0), "Mar  3"),
            (at(2024, 9, 25, 9, 15), "2024"),
            // A future date is judged the same way.
            (at(2026, 9, 25, 23, 59), "23:59"),
            (at(2026, 11, 25, 9, 15), "Dec 25"),
            (at(2027, 0, 1, 0, 0), "2027"),
            (None, ""),
        ] {
            assert_eq!(date_label(stamp, today), label, "{stamp:?}");
        }
    }

    #[test]
    fn modified_text_names_today_and_other_years() {
        let at = |year, month, day, hour, minute| LocalStamp {
            year,
            month,
            day,
            hour,
            minute,
        };
        let today = at(2026, 9, 25, 14, 30);
        for (stamp, text) in [
            (at(2026, 9, 25, 9, 15), "today 09:15"),
            (at(2026, 9, 3, 18, 0), "Oct 3"),
            (at(2024, 9, 23, 9, 15), "Oct 23 2024"),
        ] {
            assert_eq!(modified_text(stamp, today), text);
        }
    }

    #[test]
    fn test_format_file_size_bytes() {
        assert_eq!(format_file_size(0), "0 B");
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(1023), "1023 B");
    }

    #[test]
    fn test_format_file_size_kilobytes() {
        assert_eq!(format_file_size(1024), "1.0 KB");
        assert_eq!(format_file_size(1536), "1.5 KB");
    }

    #[test]
    fn test_format_file_size_megabytes() {
        assert_eq!(format_file_size(1048576), "1.0 MB");
    }

    #[test]
    fn test_format_file_size_gigabytes() {
        assert_eq!(format_file_size(1073741824), "1.0 GB");
    }

    // Path formatting tests

    /// `path` with the platform's separator, as ff spells the paths it shows.
    fn native(path: &str) -> String {
        path.replace('/', MAIN_SEPARATOR_STR)
    }

    #[test]
    fn test_replace_home_with_tilde() {
        // Test non-home paths (always work regardless of system)
        assert_eq!(replace_home_with_tilde("/etc/config"), "/etc/config");
        assert_eq!(replace_home_with_tilde("/"), "/");
        assert_eq!(replace_home_with_tilde("/usr/local/bin"), "/usr/local/bin");

        // Test home directory replacement (if home dir is available)
        if let Some(home) = dirs::home_dir() {
            let home_str = home.to_string_lossy().to_string();

            // Home directory alone
            assert_eq!(replace_home_with_tilde(&home_str), "~");

            // Home with subpath
            let path = format!("{}/projects/rust", home_str);
            assert_eq!(replace_home_with_tilde(&path), "~/projects/rust");

            // Home prefix but not at path boundary (edge case)
            let path_no_sep = format!("{}other", home_str);
            assert_eq!(replace_home_with_tilde(&path_no_sep), path_no_sep);
        }
    }

    #[test]
    fn home_is_replaced_before_a_native_separator() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let path = home.join("Desktop").join("work");
        let sep = MAIN_SEPARATOR_STR;
        assert_eq!(
            replace_home_with_tilde(&path.to_string_lossy()),
            format!("~{sep}Desktop{sep}work")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_keep_their_backslashes_and_unc_paths_stay_whole() {
        let home = dirs::home_dir().unwrap();
        let home = home.to_string_lossy();
        assert_eq!(
            replace_home_with_tilde(&format!(r"{home}\Desktop\work")),
            r"~\Desktop\work"
        );
        assert_eq!(
            replace_home_with_tilde(&format!(r"{home}other\x")),
            format!(r"{home}other\x")
        );
        assert_eq!(
            replace_home_with_tilde(r"\\server\share\dir"),
            r"\\server\share\dir"
        );
        assert_eq!(
            format_path_for_display(r"\\server\share\dir", 40),
            r"\\server\share\dir"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_are_compressed_with_backslashes_keeping_their_root() {
        let tail = r"projects\rust\file-finder\src\render";
        for (path, lead) in [
            (format!(r"~\{tail}"), r"~\"),
            (format!(r"C:\Users\someone\{tail}"), r"C:\"),
            (format!(r"\\server\share\{tail}"), r"\\"),
        ] {
            let result = format_path_for_display(&path, 30);
            assert!(result.len() <= 30, "{result}");
            assert!(result.starts_with(lead), "{result}");
            assert!(result.ends_with(r"\render"), "{result}");
            assert!(!result.contains('/'), "{result}");
        }
    }

    #[test]
    fn test_compress_segment() {
        // Short segments stay unchanged
        assert_eq!(compress_segment("src"), "src");
        assert_eq!(compress_segment("ab"), "ab");
        assert_eq!(compress_segment("abcdef"), "abcdef"); // exactly 6 chars

        // Long segments get compressed
        assert_eq!(compress_segment("projects"), "pro...");
        assert_eq!(compress_segment("file-finder-rust"), "fil...");
        assert_eq!(compress_segment("verylongdirectoryname"), "ver...");
    }

    #[test]
    fn test_format_path_no_compression_needed() {
        // Short paths that fit
        assert_eq!(format_path_for_display("~/docs", 20), "~/docs");
        assert_eq!(format_path_for_display("/etc", 20), "/etc");
        assert_eq!(format_path_for_display("~/a/b/c", 20), "~/a/b/c");
    }

    #[test]
    fn test_format_path_compression() {
        // Test compression with a predictable path (starting with ~)
        let path = native("~/projects/rust/file-finder/src/render");
        let result = format_path_for_display(&path, 30);

        // Should fit within width
        assert!(result.len() <= 30, "Result '{}' exceeds 30 chars", result);
        // Should preserve last segment
        assert!(
            result.ends_with("render"),
            "Result '{}' doesn't end with 'render'",
            result
        );
        // Should start with ~/
        assert!(
            result.starts_with(&native("~/")),
            "Result '{}' doesn't start with ~/",
            result
        );
    }

    #[test]
    fn test_format_path_very_short_width() {
        let path = "~/projects/rust";
        let result = format_path_for_display(path, 3);
        assert!(result.len() <= 3);
        assert_eq!(result, "...");
    }

    #[test]
    fn test_format_path_preserves_last_segment() {
        let path = "~/a/b/c/d/e/important";
        let result = format_path_for_display(path, 25);

        // Last segment should be preserved when possible
        assert!(result.len() <= 25);
        assert!(result.ends_with("important") || result.contains("..."));
    }

    #[test]
    fn test_format_path_root() {
        assert_eq!(format_path_for_display("/", 10), "/");
    }

    #[test]
    fn test_format_path_absolute_non_home() {
        let result = format_path_for_display(&native("/etc/nginx/sites-available"), 20);
        assert!(result.starts_with(MAIN_SEPARATOR_STR));
        assert!(result.len() <= 20);
    }

    #[test]
    fn test_truncate_end() {
        assert_eq!(truncate_end("hello world", 8), "hello...");
        assert_eq!(truncate_end("hi", 10), "hi");
        assert_eq!(truncate_end("hello", 3), "...");
        assert_eq!(truncate_end("hello", 2), "..");
        assert_eq!(truncate_end("hello", 5), "hello");
    }

    #[test]
    fn test_compress_segment_unicode() {
        // Test with multi-byte UTF-8 characters (should not panic)
        // "日本語フォルダ" = 7 chars, compressed to first 3 + "..."
        assert_eq!(compress_segment("日本語フォルダ"), "日本語...");
        // "café" = 4 chars, no compression needed (<=6)
        assert_eq!(compress_segment("café"), "café");
        // "文件夹名称" = 5 chars, no compression needed (<=6)
        assert_eq!(compress_segment("文件夹名称"), "文件夹名称");
        // "文件夹名称很长" = 7 chars, compressed
        assert_eq!(compress_segment("文件夹名称很长"), "文件夹...");
    }

    #[test]
    fn test_truncate_end_unicode() {
        // Test with multi-byte UTF-8 characters (should not panic)
        // "日本語テストです" = 8 chars, truncate to 6 (3 + "...")
        assert_eq!(truncate_end("日本語テストです", 6), "日本語...");
        // "café" = 4 chars, fits in 10
        assert_eq!(truncate_end("café", 10), "café");
        // "日本語テスト" = 6 chars, fits exactly in 6
        assert_eq!(truncate_end("日本語テスト", 6), "日本語テスト");
    }
}

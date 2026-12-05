//! One log line per connection with what the codec measurements read (spec
//! rdp-terminal-graphics, requirement 9.1, `measurements.md`): the graphics
//! choice in force, the decoder, transport bytes, duration, the process's CPU
//! time and resident memory, and the codecs the server used.
//!
//! CPU time and memory come from `/proc/self` on Linux and cover the whole
//! `rdp-client` process (all sessions, not the WebKit web process). Other
//! systems log them as `n/a`.

use std::fmt::Write as _;
use std::time::Duration;

use crate::rdp::codec_policy::GraphicsObservation;
use crate::store::connections::GraphicsChoice;

/// The process's CPU time (user plus system) and resident memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ProcessUsage {
    pub cpu: Duration,
    pub rss_kib: u64,
    pub peak_rss_kib: u64,
}

impl ProcessUsage {
    /// The current reading, or `None` where it is not available.
    pub(super) fn now() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
            let status = std::fs::read_to_string("/proc/self/status").ok()?;
            Some(Self {
                cpu: cpu_from_stat(&stat)?,
                rss_kib: status_kib(&status, "VmRSS")?,
                peak_rss_kib: status_kib(&status, "VmHWM")?,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// `utime` plus `stime` (fields 14 and 15) of `/proc/<pid>/stat`. They count
/// in USER_HZ, which the kernel ABI fixes at 100 on x86 and Arm.
#[cfg(any(target_os = "linux", test))]
fn cpu_from_stat(stat: &str) -> Option<Duration> {
    const USER_HZ: u64 = 100;
    // The command name (field 2) is in parentheses and may contain spaces.
    let after_name = &stat[stat.rfind(')')? + 1..];
    let mut fields = after_name.split_whitespace().skip(11);
    let utime: u64 = fields.next()?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let ticks = utime + stime;
    Some(Duration::from_millis(ticks * 1000 / USER_HZ))
}

/// A `kB` line of `/proc/<pid>/status`, for example `VmRSS:  7956 kB`.
#[cfg(any(target_os = "linux", test))]
fn status_kib(status: &str, key: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let value = line.strip_prefix(key)?.strip_prefix(':')?;
        value.trim().strip_suffix("kB")?.trim().parse().ok()
    })
}

/// What one connection did, from its start to its end.
pub(super) struct ConnectionSummary<'a> {
    pub session: &'a str,
    pub graphics: &'a GraphicsObservation,
    /// Transport bytes received and sent, including the handshake.
    pub totals: Option<(u64, u64)>,
    pub elapsed: Duration,
    pub width: u32,
    pub height: u32,
    pub start: Option<ProcessUsage>,
    pub end: Option<ProcessUsage>,
    pub ended: &'a str,
}

fn choice_word(choice: Option<GraphicsChoice>) -> &'static str {
    match choice {
        None => "undecided",
        Some(GraphicsChoice::Automatic) => "automatic",
        Some(GraphicsChoice::Avc420) => "avc420",
        Some(GraphicsChoice::Avc444) => "avc444",
        Some(GraphicsChoice::RemoteFx) => "remotefx",
    }
}

fn mib(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

impl ConnectionSummary<'_> {
    pub(super) fn line(&self) -> String {
        let g = self.graphics;
        let mut line = format!(
            "Session {} graphics {} decoder {}: ",
            self.session,
            choice_word(g.choice),
            g.decoder.as_deref().unwrap_or("none"),
        );
        match self.totals {
            Some((rx, tx)) => {
                let _ = write!(line, "received {rx} bytes, sent {tx} bytes");
            }
            None => line.push_str("received n/a, sent n/a"),
        }
        let _ = write!(
            line,
            " over {:.1} s at {}x{}; ",
            self.elapsed.as_secs_f64(),
            self.width,
            self.height
        );
        match (self.start, self.end) {
            (Some(start), Some(end)) => {
                let cpu = end.cpu.saturating_sub(start.cpu);
                let _ = write!(
                    line,
                    "process CPU {:.2} s, RSS {:.1} MiB (peak {:.1} MiB)",
                    cpu.as_secs_f64(),
                    mib(end.rss_kib),
                    mib(end.peak_rss_kib)
                );
            }
            _ => line.push_str("process CPU n/a, RSS n/a"),
        }
        let _ = write!(
            line,
            "; codecs [{}]; channels [{}]; ended {}",
            g.codecs.join(", "),
            g.channels.join(", "),
            self.ended
        );
        if let Some(reason) = &g.h264_not_offered {
            let _ = write!(line, "; H.264 not offered: {reason}");
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "3441487 (rdp client (x)) S 3441469 3441487 3441469 0 -1 4194304 \
        490 0 0 0 1234 56 7 8 20 0 1 0 61497937 18214912 1846 18446744073709551615";

    #[test]
    fn cpu_time_adds_user_and_system_ticks_after_a_name_with_spaces() {
        assert_eq!(cpu_from_stat(STAT), Some(Duration::from_millis(12_900)));
        assert_eq!(cpu_from_stat("12 (x) S 1 2"), None);
        assert_eq!(cpu_from_stat("no name here"), None);
    }

    #[test]
    fn memory_reads_the_kib_lines_of_status() {
        let status = "Name:\trdp-client\nVmHWM:\t  301000 kB\nVmRSS:\t  287400 kB\n";
        assert_eq!(status_kib(status, "VmRSS"), Some(287_400));
        assert_eq!(status_kib(status, "VmHWM"), Some(301_000));
        assert_eq!(status_kib(status, "VmSwap"), None);
        // A key that only starts the same way is not the key.
        assert_eq!(status_kib("VmRSSx:\t1 kB\n", "VmRSS"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_has_a_reading_on_linux() {
        let usage = ProcessUsage::now().expect("/proc/self is readable");
        assert!(usage.rss_kib > 0 && usage.peak_rss_kib >= usage.rss_kib);
    }

    fn usage(cpu_ms: u64, rss_kib: u64, peak_rss_kib: u64) -> ProcessUsage {
        ProcessUsage {
            cpu: Duration::from_millis(cpu_ms),
            rss_kib,
            peak_rss_kib,
        }
    }

    #[test]
    fn the_line_names_choice_decoder_bytes_time_cpu_memory_and_codecs() {
        let graphics = GraphicsObservation {
            channels: vec!["egfx".into()],
            codecs: vec!["avc444".into(), "clearcodec".into()],
            choice: Some(GraphicsChoice::Avc444),
            decoder: Some("VA-API (GStreamer vah264dec)".into()),
            h264_not_offered: None,
            ..GraphicsObservation::default()
        };
        let summary = ConnectionSummary {
            session: "s1",
            graphics: &graphics,
            totals: Some((18_234_567, 412_345)),
            elapsed: Duration::from_millis(63_240),
            width: 1920,
            height: 1080,
            start: Some(usage(1_000, 200_000, 210_000)),
            end: Some(usage(10_840, 294_298, 308_224)),
            ended: "UserDisconnect",
        };
        assert_eq!(
            summary.line(),
            "Session s1 graphics avc444 decoder VA-API (GStreamer vah264dec): \
             received 18234567 bytes, sent 412345 bytes over 63.2 s at 1920x1080; \
             process CPU 9.84 s, RSS 287.4 MiB (peak 301.0 MiB); \
             codecs [avc444, clearcodec]; channels [egfx]; ended UserDisconnect"
        );
    }

    #[test]
    fn missing_readings_say_n_a_and_a_fallback_says_why() {
        let graphics = GraphicsObservation {
            channels: vec!["egfx".into()],
            codecs: vec!["clearcodec".into()],
            choice: Some(GraphicsChoice::Automatic),
            decoder: None,
            h264_not_offered: Some("decoder not installed".into()),
            ..GraphicsObservation::default()
        };
        let summary = ConnectionSummary {
            session: "s2",
            graphics: &graphics,
            totals: None,
            elapsed: Duration::from_secs(5),
            width: 800,
            height: 600,
            start: None,
            end: Some(usage(0, 1, 1)),
            ended: "ConnectionLost",
        };
        assert_eq!(
            summary.line(),
            "Session s2 graphics automatic decoder none: received n/a, sent n/a \
             over 5.0 s at 800x600; process CPU n/a, RSS n/a; codecs [clearcodec]; \
             channels [egfx]; ended ConnectionLost; H.264 not offered: decoder not installed"
        );
    }
}

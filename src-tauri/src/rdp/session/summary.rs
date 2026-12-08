//! One log line per connection with what the codec measurements read (spec
//! rdp-terminal-graphics, requirement 9.1, `measurements.md`): the graphics
//! choice in force, the decoder, transport bytes, duration, the process's CPU
//! time and resident memory, and the codecs the server used. Spec
//! rdp-h264-zero-copy (requirements 9.1 and 9.2) adds the graphics frames
//! with H.264 per picture path, the read-backs, and on the native layer the
//! time from received data to the presented picture.
//!
//! CPU time and memory come from `/proc/self` on Linux and cover the whole
//! `rdp-client` process (all sessions, not the WebKit web process). Other
//! systems log them as `n/a`.

use std::fmt::Write as _;
use std::time::Duration;

use crate::rdp::codec_policy::{GraphicsObservation, H264Counts};
use crate::renderer::picture::PicturePath;
use crate::renderer::shared_frame::PresentTimes;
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
    pub h264: H264Counts,
    pub screen: Screen,
    pub ended: &'a str,
}

/// Where the connection's pictures were shown at its end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Screen {
    /// The web canvas: the time to the presented picture is not taken there.
    Canvas,
    /// The native layer, with the times its render thread measured; only a
    /// session on screen is presented, so a hidden one has none.
    NativeLayer(PresentTimes),
}

/// The median and 95th percentile of a set of times.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Percentiles {
    pub median: Duration,
    pub p95: Duration,
}

/// The median and 95th percentile of `samples` (any order), `None` for none.
///
/// Nearest rank: the p-th percentile is the sample at rank ceil(p / 100 x n)
/// of the n samples sorted ascending, ranks counted from 1. So the median of
/// an even count is the lower of the two middle samples, and the 95th
/// percentile of fewer than 20 samples is the largest. Every result is a
/// measured sample, never an interpolation.
pub(super) fn percentiles(samples: &[Duration]) -> Option<Percentiles> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let at = |percent: usize| sorted[(percent * sorted.len()).div_ceil(100) - 1];
    Some(Percentiles {
        median: at(50),
        p95: at(95),
    })
}

fn millis(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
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
            "; codecs [{}]; channels [{}]",
            g.codecs.join(", "),
            g.channels.join(", "),
        );
        if g.picture_path.is_some() || self.h264 != H264Counts::default() {
            let frames = [
                PicturePath::NoCopy,
                PicturePath::GpuConversion,
                PicturePath::CpuConversion,
            ]
            .map(|path| {
                let frames = self.h264.frames(path);
                let reasons = self.h264.cpu_reasons();
                if path != PicturePath::CpuConversion || reasons.is_empty() {
                    return format!("{path} {frames}");
                }
                // Each reason with its frames (task 4.2 fix round).
                let reasons: Vec<String> = reasons
                    .into_iter()
                    .map(|(reason, frames)| format!("{frames}: {reason}"))
                    .collect();
                format!("{path} {frames} ({})", reasons.join(", "))
            });
            let _ = write!(
                line,
                "; H.264 frames {}; read-backs {}",
                frames.join(", "),
                self.h264.read_backs()
            );
            let full_queue = self.h264.full_queue_read_backs();
            if full_queue > 0 {
                let _ = write!(line, " ({full_queue} for a full picture queue)");
            }
        }
        line.push_str("; received to presented ");
        match &self.screen {
            Screen::Canvas => line.push_str("n/a on the canvas"),
            Screen::NativeLayer(times) => match percentiles(&times.samples) {
                None => line.push_str("n/a, nothing presented"),
                Some(p) => {
                    let _ = write!(
                        line,
                        "median {:.1} ms, p95 {:.1} ms over {} of {} presents",
                        millis(p.median),
                        millis(p.p95),
                        times.samples.len(),
                        times.total
                    );
                }
            },
        }
        let _ = write!(line, "; ended {}", self.ended);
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
            h264: H264Counts::default(),
            screen: Screen::NativeLayer(PresentTimes::default()),
            ended: "UserDisconnect",
        };
        assert_eq!(
            summary.line(),
            "Session s1 graphics avc444 decoder VA-API (GStreamer vah264dec): \
             received 18234567 bytes, sent 412345 bytes over 63.2 s at 1920x1080; \
             process CPU 9.84 s, RSS 287.4 MiB (peak 301.0 MiB); \
             codecs [avc444, clearcodec]; channels [egfx]; \
             received to presented n/a, nothing presented; ended UserDisconnect"
        );
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    // Spec rdp-h264-zero-copy 9.1 and 9.2: what the measurements read.
    #[test]
    fn an_h264_session_on_the_native_layer_shows_frames_per_path_read_backs_and_times() {
        let graphics = GraphicsObservation {
            channels: vec!["egfx".into()],
            codecs: vec!["avc420".into()],
            choice: Some(GraphicsChoice::Avc420),
            decoder: Some("OpenH264".into()),
            picture_path: Some(PicturePath::CpuConversion),
            picture_path_reason: Some("the defaults of this platform".into()),
            ..GraphicsObservation::default()
        };
        let mut h264 = H264Counts::default();
        for _ in 0..3 {
            h264.add_frame(PicturePath::CpuConversion);
        }
        let summary = ConnectionSummary {
            session: "s3",
            graphics: &graphics,
            totals: Some((1_000, 100)),
            elapsed: Duration::from_secs(10),
            width: 1920,
            height: 1080,
            start: None,
            end: None,
            h264,
            screen: Screen::NativeLayer(PresentTimes {
                samples: (1..=20).rev().map(ms).collect(),
                total: 25,
            }),
            ended: "UserDisconnect",
        };
        assert_eq!(
            summary.line(),
            "Session s3 graphics avc420 decoder OpenH264: received 1000 bytes, sent 100 bytes \
             over 10.0 s at 1920x1080; process CPU n/a, RSS n/a; codecs [avc420]; \
             channels [egfx]; H.264 frames no copy 0, conversion on the GPU 0, \
             conversion on the CPU 3; read-backs 0; received to presented median 10.0 ms, \
             p95 19.0 ms over 20 of 25 presents; ended UserDisconnect"
        );
    }

    // Task 4.2 fix round: the frames converted on the CPU name their
    // reasons, the most frames first, and the read-backs a full picture
    // queue cost are named among the read-backs.
    #[test]
    fn frames_converted_on_the_cpu_name_their_reasons() {
        let graphics = GraphicsObservation {
            channels: vec!["egfx".into()],
            codecs: vec!["avc444v2".into()],
            choice: Some(GraphicsChoice::Avc444),
            decoder: Some("MFT".into()),
            picture_path: Some(PicturePath::NoCopy),
            picture_path_reason: Some("chosen with ONE_ONE_H264_PICTURE".into()),
            ..GraphicsObservation::default()
        };
        let mut h264 = H264Counts::default();
        h264.add_frame(PicturePath::NoCopy);
        h264.add_cpu_frame("surface not mapped");
        for _ in 0..3 {
            h264.add_cpu_frame("surface mapped scaled");
        }
        let line = |h264: H264Counts| {
            ConnectionSummary {
                session: "s4",
                graphics: &graphics,
                totals: None,
                elapsed: Duration::from_secs(1),
                width: 3150,
                height: 1305,
                start: None,
                end: None,
                h264,
                screen: Screen::Canvas,
                ended: "UserDisconnect",
            }
            .line()
        };
        assert!(
            line(H264Counts::default()).contains("conversion on the CPU 0; read-backs 0;"),
            "no reasons without frames on the CPU"
        );
        // Read-backs a full queue cost, as the codec policy counts them.
        let policy = crate::rdp::codec_policy::CodecErrorPolicy::new();
        policy.note_read_back();
        policy.note_read_back();
        policy.note_full_queue_read_back();
        assert!(
            line(policy.h264_counts()).contains("read-backs 2 (1 for a full picture queue);"),
            "{}",
            line(policy.h264_counts())
        );
        let summary = ConnectionSummary {
            session: "s4",
            graphics: &graphics,
            totals: None,
            elapsed: Duration::from_secs(1),
            width: 3150,
            height: 1305,
            start: None,
            end: None,
            h264,
            screen: Screen::Canvas,
            ended: "UserDisconnect",
        };
        assert_eq!(
            summary.line(),
            "Session s4 graphics avc444 decoder MFT: received n/a, sent n/a over 1.0 s at \
             3150x1305; process CPU n/a, RSS n/a; codecs [avc444v2]; channels [egfx]; \
             H.264 frames no copy 1, conversion on the GPU 0, conversion on the CPU 4 \
             (3: surface mapped scaled, 1: surface not mapped); read-backs 0; received to \
             presented n/a on the canvas; ended UserDisconnect"
        );
    }

    #[test]
    fn no_samples_have_no_percentiles() {
        assert_eq!(percentiles(&[]), None);
    }

    #[test]
    fn one_sample_is_both_the_median_and_the_95th_percentile() {
        assert_eq!(
            percentiles(&[ms(7)]),
            Some(Percentiles {
                median: ms(7),
                p95: ms(7)
            })
        );
    }

    #[test]
    fn an_odd_count_has_the_middle_sample_as_its_median() {
        // Unsorted on purpose: the function sorts.
        assert_eq!(
            percentiles(&[ms(9), ms(1), ms(5)]),
            Some(Percentiles {
                median: ms(5),
                p95: ms(9)
            })
        );
    }

    #[test]
    fn an_even_count_has_the_lower_middle_sample_as_its_median() {
        assert_eq!(
            percentiles(&[ms(4), ms(1), ms(3), ms(2)]),
            Some(Percentiles {
                median: ms(2),
                p95: ms(4)
            })
        );
    }

    #[test]
    fn the_95th_percentile_takes_the_nearest_rank_rounded_up() {
        // 20 samples: rank 0.95 x 20 = 19 exactly.
        let twenty: Vec<_> = (1..=20).map(ms).collect();
        assert_eq!(percentiles(&twenty).map(|p| p.p95), Some(ms(19)));
        // 21 samples: rank 19.95 rounds up to 20.
        let twenty_one: Vec<_> = (1..=21).map(ms).collect();
        assert_eq!(percentiles(&twenty_one).map(|p| p.p95), Some(ms(20)));
        // 19 samples: rank 18.05 rounds up to 19, the largest.
        let nineteen: Vec<_> = (1..=19).map(ms).collect();
        assert_eq!(percentiles(&nineteen).map(|p| p.p95), Some(ms(19)));
        let hundred: Vec<_> = (1..=100).rev().map(ms).collect();
        assert_eq!(
            percentiles(&hundred),
            Some(Percentiles {
                median: ms(50),
                p95: ms(95)
            })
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
            h264: H264Counts::default(),
            screen: Screen::Canvas,
            ended: "ConnectionLost",
        };
        assert_eq!(
            summary.line(),
            "Session s2 graphics automatic decoder none: received n/a, sent n/a \
             over 5.0 s at 800x600; process CPU n/a, RSS n/a; codecs [clearcodec]; \
             channels [egfx]; received to presented n/a on the canvas; ended ConnectionLost; \
             H.264 not offered: decoder not installed"
        );
    }
}

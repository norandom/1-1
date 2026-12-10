//! Probe for task 9.1 of spec `rdp-h264-zero-copy`: does VideoToolbox
//! decode one picture per access unit, with IOSurface-backed NV12 output
//! whose two planes become Metal textures that wgpu samples, equal to
//! what Cisco's decoder makes? See README.md for the commands and
//! results-*.md for what they showed.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("this probe runs on macOS only");
}

#[cfg(target_os = "macos")]
mod cisco;
#[cfg(target_os = "macos")]
mod compare;
#[cfg(target_os = "macos")]
mod encode;
#[cfg(target_os = "macos")]
mod metal;
#[cfg(target_os = "macos")]
mod stream;
#[cfg(target_os = "macos")]
mod verify;
#[cfg(target_os = "macos")]
mod vt;

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    use anyhow::bail;

    let level = match std::env::var("PROBE_LOG").as_deref() {
        Ok("debug") => log::LevelFilter::Debug,
        Ok("info") => log::LevelFilter::Info,
        _ => log::LevelFilter::Warn,
    };
    log::set_logger(&LOGGER)
        .map(|()| log::set_max_level(level))
        .ok();
    let options = Options::parse(std::env::args().skip(1))?;
    std::fs::create_dir_all(options.streams_dir())?;
    match options.command.as_str() {
        "encode" => encode::run(&options),
        "verify" => verify::run(&options),
        "all" => {
            if options.streams()?.is_empty() {
                encode::run(&options)?;
            }
            verify::run(&options)
        }
        other => bail!("unknown command {other:?}\n{USAGE}"),
    }
}

#[cfg(target_os = "macos")]
const USAGE: &str =
    "usage: probe-macos-vt-h264 <command> [--dir PATH] [--frames N] [--stream SUBSTRING] [--range full|video]
commands: encode verify all";

/// Command-line options.
#[cfg(target_os = "macos")]
pub struct Options {
    pub command: String,
    pub dir: std::path::PathBuf,
    pub frames: Option<usize>,
    pub filter: Option<String>,
    /// Full-range NV12 output (`'420f'`); video range (`'420v'`, the
    /// samples as coded) when `false`.
    pub full_range: bool,
}

#[cfg(target_os = "macos")]
impl Options {
    fn parse(mut args: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        use anyhow::{Context, bail};
        let mut options = Self {
            command: args.next().unwrap_or_else(|| "all".to_owned()),
            dir: std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/out")),
            frames: None,
            filter: None,
            full_range: false,
        };
        while let Some(flag) = args.next() {
            let value = args
                .next()
                .with_context(|| format!("{flag} needs a value"))?;
            match flag.as_str() {
                "--dir" => options.dir = value.into(),
                "--frames" => options.frames = Some(value.parse()?),
                "--stream" => options.filter = Some(value),
                "--range" => match value.as_str() {
                    "full" => options.full_range = true,
                    "video" => options.full_range = false,
                    other => bail!("--range {other:?}: full or video"),
                },
                _ => bail!("unknown option {flag}\n{USAGE}"),
            }
        }
        Ok(options)
    }

    pub fn streams_dir(&self) -> std::path::PathBuf {
        self.dir.join("streams")
    }

    /// The `.264` files of the stream directory, sorted, filtered by
    /// `--stream`.
    pub fn streams(&self) -> anyhow::Result<Vec<std::path::PathBuf>> {
        let mut found: Vec<_> = std::fs::read_dir(self.streams_dir())?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|extension| extension == "264"))
            .filter(|path| {
                self.filter.as_ref().is_none_or(|filter| {
                    path.file_name()
                        .is_some_and(|name| name.to_string_lossy().contains(filter.as_str()))
                })
            })
            .collect();
        found.sort();
        Ok(found)
    }
}

/// Prints wgpu's warnings and errors (its Metal backend logs driver
/// messages through `log`); `PROBE_LOG=info|debug` for more.
#[cfg(target_os = "macos")]
struct StderrLogger;

#[cfg(target_os = "macos")]
static LOGGER: StderrLogger = StderrLogger;

#[cfg(target_os = "macos")]
impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!("[{} {}] {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

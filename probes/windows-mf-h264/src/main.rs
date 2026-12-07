//! Probe for task 8.1 of spec `rdp-h264-zero-copy`: can the Windows system
//! H.264 decoder feed wgpu's D3D12 device without bringing pictures back to
//! main memory? See README.md for the commands and results-*.md for what
//! they showed.

#[cfg(not(windows))]
fn main() {
    eprintln!("this probe runs on Windows only");
}

#[cfg(windows)]
mod checks;
#[cfg(windows)]
mod cisco;
#[cfg(windows)]
mod com;
#[cfg(windows)]
mod compare;
#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod d3d12_direct;
#[cfg(windows)]
mod dxgi;
#[cfg(windows)]
mod encode;
#[cfg(windows)]
mod import;
#[cfg(windows)]
mod mf;
#[cfg(windows)]
mod mf_encode;
#[cfg(windows)]
mod session;
#[cfg(windows)]
mod stream;
#[cfg(windows)]
mod verify;

#[cfg(windows)]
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
    com::start()?;
    std::fs::create_dir_all(options.streams_dir())?;
    match options.command.as_str() {
        "adapters" => checks::adapters(),
        "decoders" => checks::decoders(&options),
        "encode" => encode::run(&options),
        "verify" => verify::run(&options),
        "latency" => checks::latency(&options),
        "sequences" => checks::sequences(&options),
        "sharing" => checks::sharing(&options),
        "stale" => verify::stale(&options),
        "d3d12" => checks::d3d12_aware(&options),
        "d3d12-direct" => d3d12_direct::run(&options),
        "d3d12-order" => checks::d3d12_order(&options),
        "decoder-surfaces" => checks::decoder_surfaces(&options),
        "limits" => checks::limits(&options),
        "timing" => verify::timing(&options),
        "all" => {
            checks::adapters()?;
            checks::decoders(&options)?;
            if options.streams()?.is_empty() {
                encode::run(&options)?;
            }
            verify::run(&options)?;
            checks::latency(&options)?;
            checks::sequences(&options)?;
            checks::sharing(&options)?;
            verify::stale(&options)?;
            checks::d3d12_aware(&options)?;
            checks::limits(&options)?;
            verify::timing(&options)?;
            // Last: it removes wgpu's device on this machine.
            checks::decoder_surfaces(&options)
        }
        other => bail!("unknown command {other:?}\n{USAGE}"),
    }
}

#[cfg(windows)]
const USAGE: &str = "usage: probe-windows-mf-h264 <command> [--adapter N] [--dir PATH] \
[--latency off|codecapi|attribute|both] [--frames N] [--stream SUBSTRING]
commands: adapters decoders encode verify latency sequences sharing stale d3d12 d3d12-direct \
d3d12-order limits timing decoder-surfaces all";

/// Command-line options.
#[cfg(windows)]
pub struct Options {
    pub command: String,
    pub adapter: u32,
    pub dir: std::path::PathBuf,
    pub latency: mf::LowLatency,
    pub frames: Option<usize>,
    pub filter: Option<String>,
}

#[cfg(windows)]
impl Options {
    fn parse(mut args: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        use anyhow::{Context, bail};
        let mut options = Self {
            command: args.next().unwrap_or_else(|| "all".to_owned()),
            adapter: 0,
            dir: std::path::PathBuf::from(r"D:\BuildArtifacts\drift-rdp\probe-windows-mf-h264"),
            latency: mf::LowLatency::Both,
            frames: None,
            filter: None,
        };
        while let Some(flag) = args.next() {
            let value = args
                .next()
                .with_context(|| format!("{flag} needs a value"))?;
            match flag.as_str() {
                "--adapter" => options.adapter = value.parse()?,
                "--dir" => options.dir = value.into(),
                "--latency" => {
                    options.latency = mf::LowLatency::parse(&value)
                        .context("latency: off, codecapi, attribute, both")?;
                }
                "--frames" => options.frames = Some(value.parse()?),
                "--stream" => options.filter = Some(value),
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

    /// The stream whose name contains `part`, ignoring `--stream`.
    pub fn stream_named(&self, part: &str) -> anyhow::Result<std::path::PathBuf> {
        use anyhow::Context;
        let mut found: Vec<_> = std::fs::read_dir(self.streams_dir())?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().contains(part))
            })
            .collect();
        found.sort();
        found
            .into_iter()
            .next()
            .with_context(|| format!("no stream named *{part}* (run `encode` first)"))
    }
}

/// Prints wgpu's warnings and errors (the DX12 backend logs driver and
/// debug-layer messages through `log`); `PROBE_LOG=info|debug` for more.
#[cfg(windows)]
struct StderrLogger;

#[cfg(windows)]
static LOGGER: StderrLogger = StderrLogger;

#[cfg(windows)]
impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("[{} {}] {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

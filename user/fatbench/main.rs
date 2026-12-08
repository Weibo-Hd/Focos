#![no_std]
#![no_main]

#[path = "../common/mod.rs"]
mod common;

use common::{fs, print, process, syscall::*};
use core::{
    ffi::CStr,
    fmt::{self, Write},
};

const TARGET: &CStr = c"/mnt/fatbench";
const MAX_REQUESTS: usize = 4096;
const MAX_REQ_BYTES: usize = 16_384;
const MAX_CACHE_BLOCKS: usize = 16_384;
const SECTOR_BYTES: usize = 512;

#[derive(Clone, Copy)]
enum Workload {
    HotRandom,
    UniformRandom,
    Sequential,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Self::HotRandom => "hot_random",
            Self::UniformRandom => "uniform_random",
            Self::Sequential => "sequential",
        }
    }

    fn block(self, i: usize, rng: &mut u64, total: u64, hot: u64) -> u64 {
        match self {
            Self::Sequential => i as u64 % total,
            Self::UniformRandom => splitmix64(rng) % total,
            Self::HotRandom => {
                let pick_hot = splitmix64(rng) % 10 < 9;
                splitmix64(rng) % if pick_hot { hot } else { total }
            }
        }
    }
}

struct Config<'a> {
    dev: &'a str,
    file: &'a str,
    workloads: &'static [Workload],
    cache: usize,
    schedule: Option<&'a str>,
    round: usize,
    requests: usize,
    req_bytes: usize,
    file_bytes: u64,
    hot_bytes: u64,
    seed: u64,
}

impl<'a> Config<'a> {
    fn parse(args: &[&'a CStr]) -> Result<Self> {
        use Workload::*;
        let mut config = Self {
            dev: "vda",
            file: "corpus.bin",
            workloads: &[HotRandom, UniformRandom, Sequential],
            cache: 512,
            schedule: None,
            round: 1,
            requests: 1024,
            req_bytes: 4096,
            file_bytes: 4_194_304,
            hot_bytes: 131_072,
            seed: 0x202612080009cafe,
        };
        for arg in args {
            let (flag, value) = arg
                .to_str()
                .map_err(|_| EINVAL)?
                .split_once('=')
                .ok_or(EINVAL)?;
            match flag {
                "--dev" => config.dev = value.strip_prefix("/dev/").unwrap_or(value),
                "--file" => config.file = value,
                "--workload" => {
                    config.workloads = match value {
                        "all" => &[HotRandom, UniformRandom, Sequential],
                        "hot_random" => &[HotRandom],
                        "uniform_random" => &[UniformRandom],
                        "sequential" => &[Sequential],
                        _ => return Err(EINVAL),
                    }
                }
                "--bcache" => config.cache = capacity(value)?,
                "--schedule" => config.schedule = Some(value),
                "--round" => config.round = decimal(value)?,
                "--requests" => config.requests = decimal(value)?,
                "--req-bytes" => config.req_bytes = decimal(value)?,
                "--file-bytes" => config.file_bytes = decimal(value)?,
                "--hot-bytes" => config.hot_bytes = decimal(value)?,
                "--seed" => {
                    config.seed = match value.strip_prefix("0x") {
                        Some(hex) => u64::from_str_radix(hex, 16).map_err(|_| EINVAL)?,
                        None => decimal(value)?,
                    }
                }
                _ => return Err(EINVAL),
            }
        }
        if config.dev.is_empty()
            || config.dev.contains('/')
            || matches!(config.dev, "." | "..")
            || config
                .file
                .split('/')
                .any(|part| part.is_empty() || matches!(part, "." | ".."))
            || !(1..=MAX_REQUESTS).contains(&config.requests)
            || !(SECTOR_BYTES..=MAX_REQ_BYTES).contains(&config.req_bytes)
            || !config.req_bytes.is_multiple_of(SECTOR_BYTES)
            || config.file_bytes < config.req_bytes as u64
            || config.file_bytes > i64::MAX as u64
        {
            return Err(EINVAL);
        }
        if let Some(schedule) = config.schedule {
            for value in schedule.split(',') {
                capacity(value)?;
            }
        }
        Ok(config)
    }
}

fn decimal<T: core::str::FromStr>(value: &str) -> Result<T> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(EINVAL);
    }
    value.parse().map_err(|_| EINVAL)
}

fn capacity(value: &str) -> Result<usize> {
    let blocks = decimal(value)?;
    if blocks > MAX_CACHE_BLOCKS {
        return Err(EINVAL);
    }
    Ok(blocks)
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e3779b97f4a7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

struct Text<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> Text<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        self.buf
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn write_all(fd: usize, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        match write(fd, data) {
            Ok(0) => return Err(EIO),
            Ok(n) => data = &data[n..],
            Err(EINTR) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn control(path: &CStr, data: &[u8]) -> Result<()> {
    let fd = open(path, O_WRONLY | O_TRUNC, 0)?;
    // Each sysfs command must be delivered as one write at offset zero.
    let result = write(fd, data);
    let closed = close(fd);
    if result? != data.len() {
        return Err(EIO);
    }
    closed?;
    Ok(())
}

fn stat_value(stats: &str, key: &str) -> Result<u64> {
    let value = stats
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
        .ok_or(EIO)?;
    decimal(value)
}

struct Paths<'a> {
    device: &'a CStr,
    file: &'a CStr,
    capacity: &'a CStr,
    reset: &'a CStr,
    stats: &'a CStr,
}

struct Measurement {
    checksum: u64,
    wall_ns: u64,
}

fn measure(
    fd: usize,
    config: &Config<'_>,
    workload: Workload,
    latency: &mut [u64],
) -> Result<Measurement> {
    let mut io = [0; MAX_REQ_BYTES];
    let io = &mut io[..config.req_bytes];
    let req_bytes = config.req_bytes as u64;
    let total = config.file_bytes / req_bytes;
    let hot = (config.hot_bytes / req_bytes).clamp(1, total);
    let mut rng = config.seed;
    let mut checksum = 0xcbf29ce484222325u64;
    let start = monotonic_ns()?;
    for (i, sample) in latency.iter_mut().enumerate() {
        let offset = workload.block(i, &mut rng, total, hot) * req_bytes;
        let before = monotonic_ns()?;
        let n = pread64(fd, io, offset)?;
        let after = monotonic_ns()?;
        if n != io.len() {
            return Err(EIO);
        }
        *sample = after.saturating_sub(before);
        for sector in io.chunks_exact(SECTOR_BYTES) {
            for byte in [sector[0], sector[SECTOR_BYTES - 1]] {
                checksum = (checksum ^ u64::from(byte)).wrapping_mul(0x100000001b3);
            }
        }
    }
    Ok(Measurement {
        checksum,
        wall_ns: monotonic_ns()?.saturating_sub(start),
    })
}

fn sort_latency(samples: &mut [u64]) {
    let mut gap = samples.len() / 2;
    while gap != 0 {
        for index in gap..samples.len() {
            let value = samples[index];
            let mut position = index;
            while position >= gap && samples[position - gap] > value {
                samples[position] = samples[position - gap];
                position -= gap;
            }
            samples[position] = value;
        }
        gap /= 2;
    }
}

fn run_round(
    config: &Config<'_>,
    paths: &Paths<'_>,
    workload: Workload,
    round: usize,
    cache: usize,
) -> Result<()> {
    let mut cache_storage = [0; 24];
    let mut cache_text = Text::new(&mut cache_storage);
    writeln!(cache_text, "{cache}").map_err(|_| E2BIG)?;
    control(paths.capacity, cache_text.bytes())?;
    mount(Some(paths.device), TARGET, Some(c"vfat"), MS_RDONLY)?;

    let mut lat_ns = [0; MAX_REQUESTS];
    let lat_ns = &mut lat_ns[..config.requests];
    let mut stats_storage = [0; 4096];
    let result: Result<_> = (|| {
        let fd = open(paths.file, O_RDONLY, 0)?;
        let result: Result<_> = (|| {
            let mut stat = Stat::default();
            fstat(fd, &mut stat)?;
            if stat.mode & S_IFMT != S_IFREG || stat.size < config.file_bytes as i64 {
                return Err(EINVAL);
            }
            let mount_open_ctrl_reads = stat_value(
                fs::read_text(paths.stats, &mut stats_storage)?,
                "ctrl_read_submissions",
            )?;
            control(paths.reset, b"cold\n")?;
            let measurement = measure(fd, config, workload, lat_ns)?;
            let stats_len = fs::read_text(paths.stats, &mut stats_storage)?.len();
            Ok((measurement, mount_open_ctrl_reads, stats_len))
        })();
        let closed = close(fd);
        let measured = result?;
        closed?;
        Ok(measured)
    })();
    let unmounted = umount(TARGET);
    let (measured, mount_open_ctrl_reads, stats_len) = result?;
    unmounted?;
    let stats = core::str::from_utf8(&stats_storage[..stats_len]).map_err(|_| EIO)?;

    sort_latency(lat_ns);
    let q = |p| lat_ns[(lat_ns.len() - 1) * p / 100];
    let mean =
        (lat_ns.iter().map(|&ns| u128::from(ns)).sum::<u128>() / lat_ns.len() as u128) as u64;
    let mut output_storage = [0; 4096];
    let mut out = Text::new(&mut output_storage);
    write!(
        out,
        concat!(
            "FATBENCH_RESULT {{\"workload\":\"{}\",\"round\":{},\"bcache_blocks\":{},",
            "\"requests\":{},\"req_bytes\":{},\"file_bytes\":{},\"hot_bytes\":{},",
            "\"seed\":\"0x{:016x}\",\"checksum\":\"0x{:016x}\",\"wall_ns\":{},",
            "\"min_ns\":{},\"p25_ns\":{},\"p50_ns\":{},\"p75_ns\":{},\"iqr_ns\":{},",
            "\"p95_ns\":{},\"p99_ns\":{},\"max_ns\":{},\"mean_ns\":{},\"mount_open_ctrl_reads\":{}",
        ),
        workload.name(),
        round,
        cache,
        config.requests,
        config.req_bytes,
        config.file_bytes,
        config.hot_bytes,
        config.seed,
        measured.checksum,
        measured.wall_ns,
        q(0),
        q(25),
        q(50),
        q(75),
        q(75) - q(25),
        q(95),
        q(99),
        q(100),
        mean,
        mount_open_ctrl_reads,
    )
    .map_err(|_| E2BIG)?;
    for key in [
        "cache_enabled",
        "cache_capacity_blocks",
        "cache_resident_blocks",
        "cache_data_budget_bytes",
        "cache_metadata_bytes",
        "cache_total_bytes",
        "cache_read_requests",
        "cache_read_hits",
        "cache_read_misses",
        "cache_write_requests",
        "cache_write_hits",
        "cache_write_misses",
        "cache_flush_requests",
        "cache_evictions",
        "cache_invalidations",
        "ctrl_read_submissions",
        "ctrl_write_submissions",
        "ctrl_flush_submissions",
        "ctrl_read_bytes",
        "ctrl_write_bytes",
        "ctrl_failures",
        "ctrl_retries",
        "driver_cache_bytes",
        "driver_readahead_bytes",
        "driver_buffer_bytes",
        "total_software_budget_bytes",
    ] {
        let value = stat_value(stats, key)?;
        write!(out, ",\"{key}\":{value}").map_err(|_| E2BIG)?;
    }
    writeln!(out, "}}").map_err(|_| E2BIG)?;
    write_all(1, out.bytes())
}

fn run(args: &[&CStr]) -> Result<()> {
    let config = Config::parse(args)?;
    for dir in [c"/dev", c"/proc", c"/mnt", TARGET] {
        match fs::stat_mode(dir) {
            Ok(mode) if mode & S_IFMT == S_IFDIR => {}
            Ok(_) => return Err(EINVAL),
            Err(ENOENT) => {
                mkdir(dir, 0o755)?;
            }
            Err(error) => return Err(error),
        }
    }

    let mut device = [0; 256];
    let mut file = [0; 4096];
    let mut cache = [0; 256];
    let mut reset = [0; 256];
    let mut stats = [0; 256];
    let dev = config.dev.as_bytes();
    let control_path = |buf, name| fs::path(buf, &[b"/sys/block/", dev, name]);
    let paths = Paths {
        device: fs::path(&mut device, &[b"/dev/", dev])?,
        file: fs::path(&mut file, &[b"/mnt/fatbench/", config.file.as_bytes()])?,
        capacity: control_path(&mut cache, b"/cache_blocks")?,
        reset: control_path(&mut reset, b"/reset")?,
        stats: control_path(&mut stats, b"/stats")?,
    };
    if let Some(schedule) = config.schedule {
        for (index, blocks) in schedule.split(',').enumerate() {
            let blocks = capacity(blocks)?;
            for &workload in config.workloads {
                run_round(&config, &paths, workload, index + 1, blocks)?;
            }
        }
    } else {
        for &workload in config.workloads {
            run_round(&config, &paths, workload, config.round, config.cache)?;
        }
    }
    write_all(1, b"FATBENCH_DONE\n")
}

#[unsafe(no_mangle)]
extern "C" fn user_main(sp: *const usize) -> ! {
    let mut args = [c""; process::MAX_WORDS];
    // SAFETY: _start passes the original Linux entry stack.
    let result = unsafe { process::startup_args(sp, &mut args) }
        .and_then(|len| run(args[..len].get(1..).unwrap_or_default()));
    if let Err(errno) = result {
        print(2, format_args!("fatbench failed errno={errno}\n"));
        exit_group(1);
    }
    exit_group(0)
}

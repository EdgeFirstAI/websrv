// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Times the packing and compression of recorded messages. See README.md.

#[path = "../../../src/packed_cloud/mod.rs"]
#[allow(dead_code)]
mod packed_cloud;

use std::mem::MaybeUninit;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{env, fs, io, process};

use bytes::{BufMut, Bytes, BytesMut};
use flate2::{Compress, Compression, FlushCompress, Status};
use miniz_oxide::deflate::core::CompressorOxide;
use miniz_oxide::{DataFormat, MZFlush};

const USAGE: &str = "\
Usage: pack-timing [OPTIONS] <DIRECTORY>

Times packing and compressing every .cdr file of a directory.

  --published        Only compress the messages as published, of any type
  --core <N>         CPU core to run on [default: 3]
  --repeats <N>      Times each method goes through the scans [default: 5]
  --interval <MS>    Time from one scan to the next, 0 for none [default: 0]
  --rate <HZ>        Scans a second for the bandwidth and load columns [default: 10]";

struct Settings {
    published: bool,
    core: usize,
    repeats: usize,
    interval: Duration,
    rate: f64,
    directory: String,
}

fn settings() -> Option<Settings> {
    let mut settings = Settings {
        published: false,
        core: 3,
        repeats: 5,
        interval: Duration::ZERO,
        rate: 10.0,
        directory: String::new(),
    };
    let mut arguments = env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--published" => settings.published = true,
            "--core" => settings.core = arguments.next()?.parse().ok()?,
            "--repeats" => settings.repeats = arguments.next()?.parse().ok()?,
            "--interval" => {
                settings.interval = Duration::from_millis(arguments.next()?.parse().ok()?);
            }
            "--rate" => settings.rate = arguments.next()?.parse().ok()?,
            directory if !directory.starts_with('-') && settings.directory.is_empty() => {
                settings.directory = directory.to_string();
            }
            _ => return None,
        }
    }
    (settings.repeats > 0 && !settings.directory.is_empty()).then_some(settings)
}

fn pin_to(core: usize) -> io::Result<()> {
    // SAFETY: `set` is a plain bit set that lives through the calls, and
    // `CPU_SET` ignores a core beyond its size.
    let result = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(core, &mut set);
        libc::sched_setaffinity(0, size_of_val(&set), &set)
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Returns the CPU time this thread has used.
fn cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for the call to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Returns room for at least 1024 bytes after the end of `output`.
fn room(output: &mut BytesMut) -> &mut [MaybeUninit<u8>] {
    if output.capacity() - output.len() < 1024 {
        output.reserve(1024);
    }
    output.spare_capacity_mut()
}

/// Returns the first 16 KiB of `room` at most, filled with zeros.
fn zeroed(room: &mut [MaybeUninit<u8>]) -> &mut [u8] {
    let length = room.len().min(16 * 1024);
    let room = &mut room[..length];
    room.fill(MaybeUninit::new(0));
    // SAFETY: Every byte has just been initialized.
    unsafe { &mut *(room as *mut [MaybeUninit<u8>] as *mut [u8]) }
}

/// A deflate stream, used the way the WebSocket library uses it.
trait Deflate {
    /// Returns the bytes read, the bytes written and whether it can go on.
    fn step(
        &mut self,
        input: &[u8],
        output: &mut [MaybeUninit<u8>],
        flush: bool,
    ) -> (usize, usize, bool);
    fn reset(&mut self);

    fn message(&mut self, mut input: &[u8], output: &mut BytesMut) -> Bytes {
        while !input.is_empty() {
            let (read, written, good) = self.step(input, room(output), false);
            assert!(good, "the compressor failed");
            // SAFETY: The compressor wrote this many bytes.
            unsafe { output.advance_mut(written) };
            input = &input[read..];
        }
        while !output.ends_with(&[0, 0, 0xff, 0xff]) {
            let (_, written, _) = self.step(&[], room(output), true);
            // SAFETY: The compressor wrote this many bytes.
            unsafe { output.advance_mut(written) };
        }
        output.truncate(output.len() - 4);
        output.split().freeze()
    }
}

struct ZlibRs(Compress);

impl Deflate for ZlibRs {
    fn step(
        &mut self,
        input: &[u8],
        output: &mut [MaybeUninit<u8>],
        flush: bool,
    ) -> (usize, usize, bool) {
        let before = (self.0.total_in(), self.0.total_out());
        let flush = if flush {
            FlushCompress::Sync
        } else {
            FlushCompress::Partial
        };
        let status = self.0.compress_uninit(input, output, flush);
        (
            (self.0.total_in() - before.0) as usize,
            (self.0.total_out() - before.1) as usize,
            matches!(status, Ok(Status::Ok)),
        )
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

struct Miniz(Box<CompressorOxide>);

impl Deflate for Miniz {
    fn step(
        &mut self,
        input: &[u8],
        output: &mut [MaybeUninit<u8>],
        flush: bool,
    ) -> (usize, usize, bool) {
        let flush = if flush {
            MZFlush::Sync
        } else {
            MZFlush::Partial
        };
        let output = zeroed(output);
        let result = miniz_oxide::deflate::stream::deflate(&mut self.0, input, output, flush);
        (
            result.bytes_consumed,
            result.bytes_written,
            result.status.is_ok(),
        )
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

type Method = Box<dyn FnMut(&[u8]) -> usize>;

fn deflate(mut engine: impl Deflate + 'static, carried: bool) -> Method {
    let mut output = BytesMut::with_capacity(1024);
    Box::new(move |scan| {
        let length = engine.message(scan, &mut output).len();
        if !carried {
            engine.reset();
        }
        length
    })
}

fn zlib_rs(level: u32, window: u8, carried: bool) -> Method {
    let engine = Compress::new_with_window_bits(Compression::new(level), false, window);
    deflate(ZlibRs(engine), carried)
}

fn miniz(level: i32, carried: bool) -> Method {
    let mut engine = Box::<CompressorOxide>::default();
    engine.set_format_and_level(DataFormat::Raw, level as u8);
    deflate(Miniz(engine), carried)
}

/// Compresses each packed scan the way websrv does.
fn compress(level: u8) -> Method {
    Box::new(move |scan| {
        let message = packed_cloud::compress(scan, level);
        message.expect("a packed scan can be compressed").len()
    })
}

fn zstd(level: i32) -> Method {
    let mut engine = zstd::bulk::Compressor::new(level).expect("the zstd compressor starts");
    Box::new(move |scan| engine.compress(scan).expect("zstd compresses a scan").len())
}

fn packing(pack: fn(&[u8]) -> Option<Vec<u8>>) -> Method {
    Box::new(move |scan| pack(scan).expect("the scan was packed before").len())
}

fn percentile(sorted: &[f64], share: f64) -> f64 {
    let rank = (sorted.len() as f64 * share).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Runs a method over every scan and prints its line of the table.
fn time(name: &str, scans: &[Vec<u8>], settings: &Settings, mut method: Method) {
    method(&scans[0]);
    let mut times = Vec::new();
    let mut sizes = Vec::new();
    let mut due = Instant::now();
    for scan in (0..settings.repeats).flat_map(|_| scans) {
        if !settings.interval.is_zero() {
            due += settings.interval;
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        let before = cpu_time();
        let size = std::hint::black_box(method(std::hint::black_box(scan)));
        times.push((cpu_time() - before).as_secs_f64() * 1e3);
        sizes.push(size as f64);
    }
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    let mean_size = sizes.iter().sum::<f64>() / sizes.len() as f64;
    times.sort_unstable_by(f64::total_cmp);
    sizes.sort_unstable_by(f64::total_cmp);
    println!(
        "| {name} | {:.2} | {:.3} | {:.3} | {:.3} | {:.3} | {:.2} |",
        percentile(&sizes, 0.5) / 1e3,
        mean_size * 8.0 * settings.rate / 1e6,
        percentile(&times, 0.5),
        percentile(&times, 0.95),
        percentile(&times, 1.0),
        mean * settings.rate / 10.0,
    );
}

fn read_scans(directory: &Path) -> io::Result<Vec<Vec<u8>>> {
    let mut paths: Vec<_> = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<_>>()?;
    paths.retain(|path| path.extension().is_some_and(|extension| extension == "cdr"));
    paths.sort();
    paths.iter().map(fs::read).collect()
}

/// Packs every scan, and fails if the scalar and the NEON packing differ.
fn pack_all(scans: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, String> {
    let mut packed = Vec::new();
    for (index, scan) in scans.iter().enumerate() {
        let message = packed_cloud::pack_scalar(scan)
            .ok_or_else(|| format!("scan {} can't be packed", index + 1))?;
        if packed_cloud::pack(scan).as_ref() != Some(&message) {
            return Err(format!("scan {}: the two packings differ", index + 1));
        }
        packed.push(message);
    }
    Ok(packed)
}

fn print_header(count: usize, settings: &Settings) {
    println!(
        "{}: {} messages, {} repeats, {} ms apart, core {}, {}\n",
        settings.directory,
        count,
        settings.repeats,
        settings.interval.as_millis(),
        settings.core,
        env::consts::ARCH,
    );
    println!(
        "| Method | Size, kB | Mbit/s at {0} Hz | Median, ms | 95%, ms | Worst, ms | Core at {0} Hz, % |",
        settings.rate
    );
    println!("|---|---|---|---|---|---|---|");
}

/// Times compressing the messages with each deflate implementation.
fn time_published(messages: &[Vec<u8>], settings: &Settings) {
    let unpaced = Settings {
        interval: Duration::ZERO,
        directory: String::new(),
        ..*settings
    };
    time("As published", messages, &unpaced, Box::new(<[u8]>::len));
    for (name, carried) in [("", true), (", nothing carried", false)] {
        let row = format!("zlib-rs level 1, window 15{name}");
        time(&row, messages, settings, zlib_rs(1, 15, carried));
        let row = format!("miniz_oxide level 1{name}");
        time(&row, messages, settings, miniz(1, carried));
    }
}

fn time_packed(scans: &[Vec<u8>], packed: &[Vec<u8>], settings: &Settings) {
    time(
        "Pack, scalar",
        scans,
        settings,
        packing(packed_cloud::pack_scalar),
    );
    if cfg!(target_arch = "aarch64") {
        time("Pack, NEON", scans, settings, packing(packed_cloud::pack));
    }
    for level in [1, 2] {
        for window in (9..=15).rev() {
            let name = format!("zlib-rs level {level}, window {window}");
            time(&name, packed, settings, zlib_rs(level, window, true));
        }
        for window in [15, 12] {
            let name = format!("zlib-rs level {level}, window {window}, nothing carried");
            time(&name, packed, settings, zlib_rs(level, window, false));
        }
        let name = format!("miniz_oxide level {level}");
        time(&name, packed, settings, miniz(level as i32, true));
        let name = format!("miniz_oxide level {level}, nothing carried");
        time(&name, packed, settings, miniz(level as i32, false));
    }
    time("As websrv, level 1", packed, settings, compress(1));
    time("zstd level 1", packed, settings, zstd(1));
    let name = "Plain scan, zlib-rs level 1, window 15";
    time(name, scans, settings, zlib_rs(1, 15, true));
}

fn run(settings: &Settings) -> Result<(), String> {
    let directory = Path::new(&settings.directory);
    let messages = read_scans(directory).map_err(|e| format!("{}: {e}", settings.directory))?;
    if messages.is_empty() {
        return Err(format!("{} holds no .cdr files", settings.directory));
    }
    let packed = if settings.published {
        None
    } else {
        Some(pack_all(&messages)?)
    };
    pin_to(settings.core).map_err(|e| format!("core {}: {e}", settings.core))?;
    print_header(messages.len(), settings);
    match packed {
        Some(packed) => time_packed(&messages, &packed, settings),
        None => time_published(&messages, settings),
    }
    Ok(())
}

fn main() {
    let Some(settings) = settings() else {
        eprintln!("{USAGE}");
        process::exit(2);
    };
    if let Err(message) = run(&settings) {
        eprintln!("{message}");
        process::exit(1);
    }
}

//! Decompression with a limit on output size and time. Everything but gzip runs
//! as a separate program from the extraction tools, with a memory limit.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// No kernel is larger than this when unpacked.
pub const MAX_OUTPUT: usize = 256 << 20;
/// Nor does one take more than this when packed.
const MAX_INPUT: usize = 128 << 20;
const MAX_TIME: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Gzip,
    Xz,
    Lzma,
    /// LZMA whose header has no size field, as Broadcom's boot loader wants it.
    LzmaNoSize,
    Bzip2,
    Lz4,
    Zstd,
    Lzo,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Gzip => "gzip",
            Format::Xz => "xz",
            Format::Lzma | Format::LzmaNoSize => "lzma",
            Format::Bzip2 => "bzip2",
            Format::Lz4 => "lz4",
            Format::Zstd => "zstd",
            Format::Lzo => "lzo",
        }
    }

    /// The format of a stream that starts at the start of `data`. Checks more
    /// than the magic number where the format allows it.
    pub fn detect(data: &[u8]) -> Option<Format> {
        match *data.first()? {
            0x1f if data.starts_with(&[0x1f, 0x8b, 8]) && *data.get(3)? < 0x20 => {
                Some(Format::Gzip)
            }
            0xfd if data.starts_with(b"\xfd7zXZ\0") => {
                let stored = data.get(8..12)?.try_into().unwrap();
                (crc32(&data[6..8]) == u32::from_le_bytes(stored)).then_some(Format::Xz)
            }
            b'B' if data.starts_with(b"BZh") && data.get(4..10)? == b"1AY&SY" => {
                Some(Format::Bzip2)
            }
            0x02 if data.starts_with(&[0x02, 0x21, 0x4c, 0x18]) => Some(Format::Lz4),
            0x04 if data.starts_with(&[0x04, 0x22, 0x4d, 0x18]) => Some(Format::Lz4),
            0x28 if data.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) => Some(Format::Zstd),
            0x89 if data.starts_with(b"\x89LZO\0\r\n\x1a\n") => Some(Format::Lzo),
            0x5d | 0x6d => {
                let header = data.get(..14)?;
                let dictionary = u32::from_le_bytes(header[1..5].try_into().unwrap());
                if !(1 << 12..=1 << 27).contains(&dictionary) || dictionary % 4096 != 0 {
                    return None;
                }
                let size = u64::from_le_bytes(header[5..13].try_into().unwrap());
                // The first byte of the packed data is always zero.
                if header[13] == 0 && (size == u64::MAX || size <= MAX_OUTPUT as u64) {
                    Some(Format::Lzma)
                } else {
                    (header[5] == 0 && dictionary.is_power_of_two()).then_some(Format::LzmaNoSize)
                }
            }
            _ => None,
        }
    }
}

/// Whether `layer` is the name of a compression format and not of a header.
pub fn is_format(layer: &str) -> bool {
    ["gzip", "xz", "lzma", "bzip2", "lz4", "zstd", "lzo"].contains(&layer)
}

pub struct Unpacked {
    pub data: Vec<u8>,
    /// Whether the stream ended the way it should. `None` when that cannot be
    /// told apart from other data following it.
    pub complete: Option<bool>,
}

/// Unpack the stream at the start of `data`; anything may follow it. Returns
/// what could be unpacked before an error or a limit.
pub fn unpack(format: Format, data: &[u8]) -> Unpacked {
    let data = &data[..data.len().min(MAX_INPUT)];
    match format {
        Format::Gzip => gunzip(data),
        Format::Xz => {
            // The end can be found, so give xz exactly one stream.
            let end = xz_end(data);
            let mut result = run(
                "xz",
                &["-dcq", "--memlimit=512MiB"],
                &[],
                &data[..end.unwrap_or(data.len())],
            );
            if end.is_none() && result.complete != Some(false) {
                result.complete = None;
            }
            result
        }
        Format::Lzma => {
            let size = u64::from_le_bytes(data[5..13].try_into().unwrap());
            let mut result = run_lzma(&[], data);
            if size != u64::MAX {
                result.complete = Some(result.data.len() as u64 == size);
            }
            result
        }
        Format::LzmaNoSize => {
            let header = [&data[..5], &[0xff; 8]].concat();
            run_lzma(&header, &data[5..])
        }
        Format::Bzip2 => run("bzip2", &["-dcq"], &[], data),
        Format::Lz4 => run("lz4", &["-dcq"], &[], data),
        Format::Zstd => run("zstd", &["-dcq", "--memory=512MB"], &[], data),
        Format::Lzo => run("lzop", &["-dcq"], &[], data),
    }
}

fn run_lzma(header: &[u8], data: &[u8]) -> Unpacked {
    run(
        "xz",
        &["-dcq", "--format=lzma", "--memlimit=512MiB"],
        header,
        data,
    )
}

fn gunzip(data: &[u8]) -> Unpacked {
    let mut out = Vec::new();
    let result = flate2::bufread::GzDecoder::new(data)
        .take(MAX_OUTPUT as u64)
        .read_to_end(&mut out);
    Unpacked {
        complete: Some(result.is_ok() && out.len() < MAX_OUTPUT),
        data: out,
    }
}

/// Where the xz stream at the start of `data` ends, going by a footer that
/// repeats the header's flags and has the right checksum.
fn xz_end(data: &[u8]) -> Option<usize> {
    (24..=data.len()).step_by(4).find(|&end| {
        let footer = &data[end - 12..end];
        footer.ends_with(b"YZ")
            && footer[8..10] == data[6..8]
            && footer[..4] == crc32(&footer[4..10]).to_le_bytes()
    })
}

fn run(program: &str, args: &[&str], header: &[u8], data: &[u8]) -> Unpacked {
    let nothing = Unpacked {
        data: Vec::new(),
        complete: Some(false),
    };
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => {
            log::warn!("cannot run {program}: {e}");
            return nothing;
        }
    };
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let deadline = Instant::now() + MAX_TIME;
    let mut out = Vec::new();
    let mut cut_short = false;

    thread::scope(|scope| {
        scope.spawn(move || {
            // Fails once the program has seen enough, which is fine.
            let _ = stdin.write_all(header).and_then(|_| stdin.write_all(data));
        });
        let (sender, receiver) = sync_channel::<Vec<u8>>(16);
        scope.spawn(move || {
            let mut buffer = vec![0; 1 << 16];
            while let Ok(n @ 1..) = stdout.read(&mut buffer) {
                if sender.send(buffer[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receiver.recv_timeout(left) {
                Ok(chunk) if out.len() + chunk.len() <= MAX_OUTPUT => out.extend(chunk),
                Err(RecvTimeoutError::Disconnected) => break,
                _ => {
                    cut_short = true;
                    break;
                }
            }
        }
        // Ends both threads, whatever they were waiting for.
        drop(receiver);
        if cut_short {
            let _ = child.kill();
        }
    });

    let complete = match child.wait() {
        _ if cut_short => Some(false),
        Ok(status) if status.success() => Some(true),
        _ => None,
    };
    Unpacked {
        data: out,
        complete,
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Pack with a command line tool, or `None` when it is not installed.
    pub fn pack(program: &str, args: &[&str], data: &[u8]) -> Option<Vec<u8>> {
        Command::new(program).arg("--version").output().ok()?;
        let result = run(program, args, &[], data);
        assert_eq!(result.complete, Some(true), "{program}");
        Some(result.data)
    }

    #[test]
    fn unpacks_every_format_with_data_after_it() {
        let data: Vec<u8> = (0..200_000u32)
            .flat_map(|n| (n / 7).to_le_bytes())
            .collect();
        let tools: &[(&str, &[&str], Format)] = &[
            ("gzip", &["-c"], Format::Gzip),
            ("xz", &["-c"], Format::Xz),
            ("xz", &["-c", "--format=lzma"], Format::Lzma),
            ("bzip2", &["-c"], Format::Bzip2),
            ("lz4", &["-cl"], Format::Lz4),
            ("zstd", &["-cq"], Format::Zstd),
            ("lzop", &["-c"], Format::Lzo),
        ];
        for (program, args, format) in tools {
            let Some(mut packed) = pack(program, args, &data) else {
                eprintln!("{program} is not installed, not tested");
                continue;
            };
            assert_eq!(Format::detect(&packed), Some(*format));
            let whole = packed.len();
            packed.extend([0xa5; 512]);
            let result = unpack(*format, &packed);
            assert!(result.data.starts_with(&data), "{program}");
            assert_ne!(result.complete, Some(false), "{program}");

            let result = unpack(*format, &packed[..whole / 2]);
            assert_ne!(result.complete, Some(true), "{program} cut in half");
        }
    }

    #[test]
    fn lzma_without_a_size_field() {
        let data = vec![7; 100_000];
        let packed = pack("xz", &["-c", "--format=lzma"], &data).unwrap();
        let stripped = [&packed[..5], &packed[13..]].concat();
        assert_eq!(Format::detect(&stripped), Some(Format::LzmaNoSize));
        assert!(unpack(Format::LzmaNoSize, &stripped)
            .data
            .starts_with(&data));
    }

    #[test]
    fn output_is_limited() {
        let zeros = vec![0; MAX_OUTPUT + (1 << 20)];
        let packed = pack("xz", &["-c0"], &zeros).unwrap();
        let result = unpack(Format::Xz, &packed);
        assert!(result.data.len() <= MAX_OUTPUT);
        assert_eq!(result.complete, Some(false));
    }
}

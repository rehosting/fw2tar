//! What an unpacked kernel says about itself.

use super::unpack::{unpack, Format};

/// Smaller than any Linux kernel that can run a root filesystem.
const MIN_SIZE: usize = 512 << 10;

pub fn find(data: &[u8], pattern: &[u8]) -> Option<usize> {
    find_from(data, pattern, 0)
}

pub fn find_from(data: &[u8], pattern: &[u8], start: usize) -> Option<usize> {
    let (first, last) = (pattern[0], pattern.len() - 1);
    let mut at = start;
    loop {
        let end = data.len().checked_sub(last)?;
        at += data.get(at..end)?.iter().position(|&byte| byte == first)?;
        if data[at..].starts_with(pattern) {
            return Some(at);
        }
        at += 1;
    }
}

/// The text the kernel prints first when it boots, and where it is. Other files
/// can hold the words, but only a kernel has the whole line as a C string. Newer
/// ones have it a second time without the build date, so take the longest.
pub fn banner(data: &[u8]) -> Option<(usize, String)> {
    const START: &[u8] = b"Linux version ";
    let mut at = 0;
    let mut best: Option<(usize, String)> = None;
    while let Some(found) = find_from(data, START, at) {
        at = found + START.len();
        let line = &data[found..data.len().min(found + 1024)];
        let Some(end) = line.iter().position(|&byte| byte == b'\n' || byte == 0) else {
            continue;
        };
        let ends_as_string = line[end] == 0 || line.get(end + 1) == Some(&0);
        let text = String::from_utf8_lossy(&line[..end]).into_owned();
        let is_longer = best.as_ref().is_none_or(|(_, old)| old.len() < text.len());
        if ends_as_string && line[START.len()].is_ascii_digit() && text.contains(" (") && is_longer
        {
            best = Some((found, text));
        }
    }
    best
}

pub fn is_kernel(data: &[u8]) -> bool {
    data.len() >= MIN_SIZE && banner(data).is_some()
}

/// "5.10.176" from "Linux version 5.10.176 (user@host) ...".
pub fn version(banner: &str) -> Option<&str> {
    banner.split(' ').nth(2)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    pub arch: &'static str,
    pub bits: u8,
    pub endian: &'static str,
    pub evidence: String,
}

fn elf_machine(header: &[u8]) -> Option<(&'static str, u8, &'static str)> {
    if !header.starts_with(b"\x7fELF") || header.len() < 64 || header[6] != 1 {
        return None;
    }
    let bits = match header[4] {
        1 => 32,
        2 => 64,
        _ => return None,
    };
    let number = [header[18], header[19]];
    let (endian, number) = match header[5] {
        1 => ("little", u16::from_le_bytes(number)),
        2 => ("big", u16::from_be_bytes(number)),
        _ => return None,
    };
    let arch = match number {
        3 | 62 => "x86",
        4 => "m68k",
        8 => "mips",
        20 | 21 => "powerpc",
        40 => "arm",
        42 => "sh",
        45 | 93 | 195 => "arc",
        94 => "xtensa",
        183 => "arm64",
        243 => "riscv",
        258 => "loongarch",
        _ => return None,
    };
    Some((arch, bits, endian))
}

/// Whether a header at the start says that this is a program or an arm64 kernel.
pub fn has_header(data: &[u8]) -> bool {
    elf_machine(data).is_some() || data.get(0x38..0x3c) == Some(b"ARM\x64")
}

/// Architecture, word size and byte order, from the code itself and not from
/// what a header around it claims.
pub fn machine(data: &[u8]) -> Option<Machine> {
    let result = |(arch, bits, endian), evidence: &str| {
        Some(Machine {
            arch,
            bits,
            endian,
            evidence: evidence.into(),
        })
    };
    if let Some(found) = elf_machine(data) {
        return result(found, "ELF header of the kernel");
    }
    if data.get(0x38..0x3c) == Some(b"ARM\x64") {
        let endian = if data[0x30] & 1 == 0 { "little" } else { "big" };
        return result(("arm64", 64, endian), "arm64 image header");
    }

    // A kernel carries the vDSO of each word size it can run, so the widest is
    // its own.
    let mut embedded = Vec::new();
    let mut at = 0;
    while let Some(found) = find_from(data, b"\x7fELF", at) {
        embedded.extend(elf_machine(&data[found..data.len().min(found + 64)]));
        at = found + 4;
    }
    if let Some(&found) = embedded.iter().max_by_key(|(_, bits, _)| *bits) {
        return result(found, "ELF file inside the kernel, such as the vDSO");
    }

    // Function returns are frequent and look like nothing else.
    const RETURNS: &[(u32, &str)] = &[
        (0x03e0_0008, "mips"),
        (0xe12f_ff1e, "arm"),
        (0xe1a0_f00e, "arm"),
        (0x4e80_0020, "powerpc"),
        (0xd65f_03c0, "arm64"),
    ];
    let mut counts = [(0usize, "", ""); 8];
    let archs = ["mips", "arm", "powerpc", "arm64"];
    for (i, arch) in archs.iter().enumerate() {
        counts[2 * i] = (0, arch, "little");
        counts[2 * i + 1] = (0, arch, "big");
    }
    let mut wide_moves = [0usize; 2];
    for word in data.chunks_exact(4) {
        let word: [u8; 4] = word.try_into().unwrap();
        for (big, value) in [u32::from_le_bytes(word), u32::from_be_bytes(word)]
            .into_iter()
            .enumerate()
        {
            if let Some((_, arch)) = RETURNS.iter().find(|(code, _)| *code == value) {
                counts[2 * archs.iter().position(|a| a == arch).unwrap() + big].0 += 1;
            }
            // "daddiu sp, sp, N", which only a 64-bit MIPS has
            wide_moves[big] += usize::from(value >> 16 == 0x67bd);
        }
    }
    counts.sort_by_key(|(count, ..)| std::cmp::Reverse(*count));
    let (count, arch, endian) = counts[0];
    if count < 200 || count < 10 * counts[1].0 {
        return arc_by_returns(data).or_else(|| by_config(data));
    }
    let wide =
        arch == "arm64" || arch == "mips" && wide_moves[usize::from(endian == "big")] > count / 2;
    Some(Machine {
        arch,
        bits: if wide { 64 } else { 32 },
        endian,
        evidence: format!("{count} function return instructions"),
    })
}

/// ARC has 16-bit instructions, so its "j_s [blink]" also turns up by chance: once in
/// 65536 half words. A kernel has a function return far more often than that.
fn arc_by_returns(data: &[u8]) -> Option<Machine> {
    let count = |code: [u8; 2]| data.chunks_exact(2).filter(|&half| half == code).count();
    let (little, big) = (count([0xe0, 0x7e]), count([0x7e, 0xe0]));
    let (count, endian) = if little > big {
        (little, "little")
    } else {
        (big, "big")
    };
    let by_chance = data.len() / 2 / 65536;
    (count > 1000 && count > 20 * by_chance && count > 10 * little.min(big)).then(|| Machine {
        arch: "arc",
        bits: 32,
        endian,
        evidence: format!("{count} function return instructions"),
    })
}

/// What the kernel was configured for, if it has its build configuration.
fn by_config(data: &[u8]) -> Option<Machine> {
    let config = config(data)?;
    let config = String::from_utf8_lossy(&config);
    let is_set = |option: &str| {
        config
            .lines()
            .any(|line| line.strip_suffix("=y") == Some(option))
    };
    let arch = [
        ("CONFIG_ARC", "arc"),
        ("CONFIG_ARM", "arm"),
        ("CONFIG_ARM64", "arm64"),
        ("CONFIG_LOONGARCH", "loongarch"),
        ("CONFIG_M68K", "m68k"),
        ("CONFIG_MIPS", "mips"),
        ("CONFIG_PPC", "powerpc"),
        ("CONFIG_RISCV", "riscv"),
        ("CONFIG_SUPERH", "sh"),
        ("CONFIG_X86", "x86"),
        ("CONFIG_XTENSA", "xtensa"),
    ];
    let (_, arch) = arch.into_iter().find(|(option, _)| is_set(option))?;
    let big = is_set("CONFIG_CPU_BIG_ENDIAN")
        || matches!(arch, "m68k") // has no option for it
        || arch == "powerpc" && !is_set("CONFIG_CPU_LITTLE_ENDIAN");
    Some(Machine {
        arch,
        bits: if is_set("CONFIG_64BIT") { 64 } else { 32 },
        endian: if big { "big" } else { "little" },
        evidence: "the build configuration inside the kernel".into(),
    })
}

/// Load address and entry point of a kernel that is an ELF file.
pub fn elf_addresses(data: &[u8]) -> Option<(u64, u64)> {
    let (_, bits, endian) = elf_machine(data)?;
    let number = |at: usize, size: usize| -> Option<u64> {
        let bytes = data.get(at..at.checked_add(size)?)?;
        let add = |n, &byte| n << 8 | u64::from(byte);
        Some(if endian == "big" {
            bytes.iter().fold(0, add)
        } else {
            bytes.iter().rev().fold(0, add)
        })
    };
    let word = usize::from(bits / 8);
    let (entry, table) = (number(24, word)?, number(24 + word, word)?);
    let (entry_size, count) = match bits {
        64 => (number(54, 2)?, number(56, 2)?),
        _ => (number(42, 2)?, number(44, 2)?),
    };
    let load = (0..count.min(64))
        .filter_map(|i| {
            let header = usize::try_from(table.checked_add(i * entry_size)?).ok()?;
            let loaded = number(header, 4)? == 1;
            // p_paddr
            loaded.then(|| number(header.checked_add(3 * word)?, word))?
        })
        .min()?;
    Some((load, entry))
}

/// Whether the symbol table that kallsyms compresses into the kernel is there.
/// It has a table of 256 strings, the ten digits among them, and right behind
/// that the offset of each string.
pub fn has_kallsyms(data: &[u8]) -> bool {
    const DIGITS: &[u8] = b"0\x001\x002\x003\x004\x005\x006\x007\x008\x009\x00";
    let mut at = 0;
    'candidates: while let Some(digits) = find_from(data, DIGITS, at) {
        at = digits + 1;
        let mut last = digits;
        let mut end = digits;
        for _ in usize::from(b'0')..256 {
            last = end;
            let Some(length) = data[end..].iter().take(256).position(|&byte| byte == 0) else {
                // A keyboard map or the like.
                continue 'candidates;
            };
            end += length + 1;
        }
        // Aligned, to 256 bytes at the most.
        for index in end..end + 256 {
            let Some(index) = data.get(index..index + 512) else {
                break;
            };
            for read in [u16::from_le_bytes, u16::from_be_bytes] {
                let offset = |i: usize| usize::from(read([index[2 * i], index[2 * i + 1]]));
                let start = digits.checked_sub(offset(usize::from(b'0')));
                if offset(0) == 0
                    && offset(1) > 0
                    && offset(usize::from(b'9')) == offset(usize::from(b'0')) + 18
                    && start.is_some_and(|start| start + offset(255) == last)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// The build configuration, if the kernel was built with it (IKCONFIG).
pub fn config(data: &[u8]) -> Option<Vec<u8>> {
    let start = find(data, b"IKCFG_ST\x1f\x8b\x08")? + 8;
    let config = unpack(Format::Gzip, &data[start..]);
    (config.complete == Some(true) && find(&config.data, b"CONFIG_").is_some())
        .then_some(config.data)
}

/// The value of a string option in a build configuration.
pub fn config_string(config: &[u8], option: &str) -> Option<String> {
    let prefix = format!("{option}=\"");
    String::from_utf8_lossy(config)
        .lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)?
                .strip_suffix('"')
                .map(String::from)
        })
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
pub mod tests {
    use super::super::unpack::tests::pack;
    use super::*;

    pub const BANNER: &str =
        "Linux version 5.10.176 (builder@host) (gcc 11.2.0) #0 SMP Thu Apr 27 20:28:15 2023";

    /// Something that passes for a big-endian MIPS kernel.
    pub fn fake_kernel(version: &str) -> Vec<u8> {
        let mut data: Vec<u8> = (0..150_000u32)
            .flat_map(|n| if n % 50 == 0 { 0x03e0_0008 } else { n }.to_be_bytes())
            .collect();
        data.extend(BANNER.replace("5.10.176", version).as_bytes());
        data.extend(b"\n\0");
        data.extend(format!("{version} SMP mod_unload MIPS32_R2 32BIT \0").as_bytes());
        data.resize(data.len().next_multiple_of(4), 0);
        data
    }

    #[test]
    fn a_kernel_is_told_apart_from_files_that_mention_one() {
        let kernel = fake_kernel("5.10.176");
        let (_, text) = banner(&kernel).unwrap();
        assert_eq!(text, BANNER);
        assert_eq!(version(&text), Some("5.10.176"));
        assert!(is_kernel(&kernel));

        let short = [BANNER.split('#').next().unwrap(), "#\0"].concat();
        let both = [short.as_bytes(), &kernel].concat();
        assert_eq!(banner(&both), Some((short.len() + 600_000, BANNER.into())));

        let mut log = vec![b'x'; MIN_SIZE];
        log.extend(format!("\n[0.0] {BANNER}\n[0.1] next line\n").as_bytes());
        assert!(!is_kernel(&log));
        let mut program = vec![1; MIN_SIZE];
        program.extend(b"Linux version %s\0Linux version 2 or later\0");
        assert!(!is_kernel(&program));
    }

    #[test]
    fn machine_from_code() {
        let found = machine(&fake_kernel("4.4.1")).unwrap();
        assert_eq!((found.arch, found.bits, found.endian), ("mips", 32, "big"));
        assert_eq!(machine(&vec![0; MIN_SIZE]), None);
    }

    #[test]
    fn machine_from_half_words() {
        // Two in 1000 half words of other values.
        let block = [vec![0x21, 0x43].repeat(498), vec![0xe0, 0x7e].repeat(2)].concat();
        let found = machine(&block.repeat(1000)).unwrap();
        assert_eq!(
            (found.arch, found.bits, found.endian),
            ("arc", 32, "little")
        );
        // As few as chance gives.
        let block = [vec![0x21, 0x43].repeat(65535), vec![0xe0, 0x7e]].concat();
        assert_eq!(machine(&block.repeat(50)), None);
    }

    #[test]
    fn machine_from_the_configuration() {
        let config = b"CONFIG_ARM=y\nCONFIG_CPU_BIG_ENDIAN=y\n# CONFIG_64BIT is not set\n";
        let packed = pack("gzip", &["-c"], config).unwrap();
        let kernel = [b"kernel IKCFG_ST".as_slice(), &packed].concat();
        let found = machine(&kernel).unwrap();
        assert_eq!((found.arch, found.bits, found.endian), ("arm", 32, "big"));
    }

    #[test]
    fn machine_from_the_widest_embedded_elf() {
        let mut data = vec![0; 4096];
        for (at, class, number) in [(256, 1, 40), (1024, 2, 183), (2048, 1, 40)] {
            data[at..at + 7].copy_from_slice(&[0x7f, b'E', b'L', b'F', class, 1, 1]);
            data[at + 18] = number;
        }
        let found = machine(&data).unwrap();
        assert_eq!(
            (found.arch, found.bits, found.endian),
            ("arm64", 64, "little")
        );
    }

    #[test]
    fn kallsyms_needs_its_index_and_not_just_digits() {
        let digits: Vec<u8> = (b'0'..=b'9').flat_map(|digit| [digit, 0]).collect();
        let keyboard_map = [digits.clone(), vec![1; 300]].concat();
        let mut data = [keyboard_map, digits, b"x\0".repeat(400)].concat();
        assert!(!has_kallsyms(&data));

        data.truncate(320);
        let mut offsets = Vec::new();
        for token in 0..=255u8 {
            offsets.extend((data.len() as u16 - 320).to_be_bytes());
            data.extend(match token {
                b'0'..=b'9' => vec![token, 0],
                _ => b"tok\0".to_vec(),
            });
        }
        data.resize(data.len().next_multiple_of(8), 0);
        data.extend(offsets);
        assert!(has_kallsyms(&data));
    }

    #[test]
    fn short_inputs_do_not_panic() {
        for size in 0..80 {
            let data = [b"\x7fELF\x02\x01\x01".as_slice(), &[0xff; 80]].concat();
            let data = &data[..size];
            let _ = (banner(data), machine(data), config(data));
            let _ = (has_kallsyms(data), elf_addresses(data));
        }
    }
}

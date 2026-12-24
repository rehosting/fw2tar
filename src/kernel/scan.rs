//! Looks for kernels, device trees and boot loader settings at any offset of a
//! buffer, and unpacks what it meets on the way.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::fdt::{self, Node};
use super::identify::{self, find_from};
use super::unpack::{crc32, unpack, Format, MAX_OUTPUT};

const MAX_DEPTH: usize = 8;
const MAX_KERNELS: usize = 32;
const MAX_TREES: usize = 512;
const MAX_ENVS: usize = 8;
/// Streams unpacked in one run. Most of them turn out to be no such thing.
const MAX_STREAMS: usize = 5000;
/// Bytes unpacked in one run.
const MAX_TOTAL_OUTPUT: usize = 4 << 30;
const MAX_TIME: Duration = Duration::from_secs(120);
/// Unpacked data smaller than this cannot hold a kernel.
const MIN_UNPACKED: usize = 32 << 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootArgs {
    pub args: String,
    pub source: &'static str,
}

/// How a buffer was reached, and what the headers on the way said about it.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub place: String,
    pub wrapping: Vec<String>,
    /// Where the buffer starts in the firmware file, if it is part of it as is.
    pub base: Option<u64>,
    /// Where the outermost wrapper starts in the firmware file.
    flash_offset: Option<u64>,
    load: Option<u64>,
    entry: Option<u64>,
    name: Option<String>,
    claimed_arch: Option<String>,
    bootargs: Vec<BootArgs>,
    complete: Option<bool>,
    /// The start of the buffer is the start of a file or of unpacked data, so a
    /// kernel in it begins there too.
    exact_start: bool,
    original: Option<Vec<u8>>,
    /// Trees that belong to whatever this buffer holds, and why.
    trees: Vec<(Vec<u8>, String)>,
    selected: Option<(Vec<u8>, String)>,
    depth: usize,
}

impl Context {
    pub fn file(place: String, base: Option<u64>) -> Self {
        Context {
            place,
            exact_start: true,
            base,
            ..Context::default()
        }
    }

    /// The context for something in this buffer at `at`. Addresses do not carry
    /// over: they are those of the wrapper, not of what is inside.
    fn inside(&self, at: usize, wrapper: &str) -> Context {
        let mut wrapping = self.wrapping.clone();
        wrapping.push(wrapper.into());
        let offset = self.base.map(|base| base + at as u64);
        Context {
            place: format!("{}@{at:#x}/{wrapper}", self.place),
            wrapping,
            base: None,
            flash_offset: self.flash_offset.or(offset),
            load: None,
            entry: None,
            name: self.name.clone(),
            claimed_arch: self.claimed_arch.clone(),
            bootargs: self.bootargs.clone(),
            complete: self.complete,
            exact_start: true,
            original: self.original.clone(),
            trees: self.trees.clone(),
            selected: self.selected.clone(),
            depth: self.depth + 1,
        }
    }
}

/// Why a tree was selected, unless others came with the kernel.
pub const ONLY_BUILT_IN: &str = "the only tree inside the kernel";

/// A kernel as found, before it is compared with the others.
#[derive(Debug, Clone)]
pub struct FoundKernel {
    pub data: Vec<u8>,
    pub original: Option<Vec<u8>>,
    pub found_in: Vec<String>,
    pub wrapping: Vec<String>,
    pub flash_offset: Option<u64>,
    pub load: Option<u64>,
    pub entry: Option<u64>,
    pub name: Option<String>,
    pub claimed_arch: Option<String>,
    pub bootargs: Vec<BootArgs>,
    pub complete: Option<bool>,
    /// Trees that came with it, and how.
    pub trees: Vec<(Vec<u8>, String)>,
    /// The one its boot loader or the kernel itself uses.
    pub selected: Option<(Vec<u8>, String)>,
}

#[derive(Debug, Clone)]
pub struct FoundTree {
    pub data: Vec<u8>,
    pub found_in: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FoundEnv {
    pub data: Vec<u8>,
    pub found_in: String,
    pub crc_ok: Option<bool>,
}

pub struct Scanner {
    pub kernels: Vec<FoundKernel>,
    pub trees: Vec<FoundTree>,
    pub envs: Vec<FoundEnv>,
    seen: HashSet<[u8; 20]>,
    /// The kernels in each stream that was unpacked whole, by its first bytes.
    unpacked: HashMap<[u8; 20], Vec<usize>>,
    streams: usize,
    output: usize,
    deadline: Instant,
    pub gave_up: bool,
}

impl Default for Scanner {
    fn default() -> Self {
        Scanner {
            kernels: Vec::new(),
            trees: Vec::new(),
            envs: Vec::new(),
            seen: HashSet::new(),
            unpacked: HashMap::new(),
            streams: 0,
            output: 0,
            deadline: Instant::now() + MAX_TIME,
            gave_up: false,
        }
    }
}

fn le32(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().unwrap()) as usize)
}

fn be32(data: &[u8], at: usize) -> Option<usize> {
    le32(data, at).map(|n| (n as u32).swap_bytes() as usize)
}

fn text(field: &[u8]) -> Option<String> {
    let end = field
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(field.len());
    let text = String::from_utf8_lossy(&field[..end]).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Whether `at` is the magic number that `wrapper` was recognised by, so that
/// its contents are not taken for another one.
fn just_opened(ctx: &Context, wrapper: &str, at: usize, magic_at: usize) -> bool {
    at == magic_at && ctx.wrapping.last().is_some_and(|last| last == wrapper)
}

impl Scanner {
    fn exhausted(&mut self) -> bool {
        if self.streams >= MAX_STREAMS
            || self.output >= MAX_TOTAL_OUTPUT
            || Instant::now() >= self.deadline
        {
            self.gave_up = true;
        }
        self.gave_up
    }

    /// Returns whether the buffer as a whole is a kernel.
    pub fn scan(&mut self, data: &[u8], ctx: Context) -> bool {
        if ctx.depth > MAX_DEPTH || self.exhausted() {
            return false;
        }
        // Firmware can have an unpacked kernel somewhere in the middle. Without a
        // header at its start, the file as a whole is not that kernel.
        let exact_start = ctx.exact_start && (ctx.base.is_none() || identify::has_header(data));
        if exact_start && !is_disk_or_filesystem(data) && identify::is_kernel(data) {
            self.add_kernel(data, ctx);
            return true;
        }
        // The same data without anything known about it has nothing to add.
        if !self.seen.insert(sha1(data)) && ctx.wrapping.is_empty() {
            return false;
        }

        self.find_env(data, &ctx);
        let mut at = 0;
        while at < data.len() {
            if at % (1 << 20) == 0 && self.exhausted() {
                break;
            }
            let end = match data[at] {
                0x27 => self.uimage(data, at, &ctx),
                0xd0 => self.tree(data, at, &ctx),
                0x18 | 0x01 => self.zimage(data, at, &ctx),
                b'H' => self.bzimage(data, at, &ctx),
                b'A' => self
                    .android(data, at, &ctx)
                    .or_else(|| self.arm64(data, at, &ctx)),
                b'h' | b's' => squashfs(data, at),
                0x1f | 0xfd | b'B' | 0x02 | 0x04 | 0x28 | 0x89 | 0x5d | 0x6d => {
                    self.stream(data, at, &ctx)
                }
                _ => None,
            };
            at = end.unwrap_or(0).max(at + 1);
        }
        false
    }

    fn add_kernel(&mut self, data: &[u8], ctx: Context) {
        let mut trees = ctx.trees;
        let mut built_in = Vec::new();
        let mut at = 0;
        while let Some(found) = find_from(data, &fdt::MAGIC, at) {
            at = found + 4;
            if let Some((root, size)) = fdt::parse(&data[found..]) {
                if is_board(&root) {
                    let blob = data[found..found + size].to_vec();
                    self.add_tree(&blob, format!("{}@{found:#x}", ctx.place));
                    built_in.push(blob);
                }
                at = found + size;
            }
        }
        let mut selected = ctx.selected;
        if let (None, [only]) = (&selected, built_in.as_slice()) {
            selected = Some((only.clone(), ONLY_BUILT_IN.into()));
        }
        trees.extend(
            built_in
                .into_iter()
                .map(|blob| (blob, "inside the kernel".into())),
        );

        let kernel = FoundKernel {
            data: data.to_vec(),
            original: ctx.original.filter(|original| original != data),
            found_in: vec![ctx.place],
            wrapping: ctx.wrapping,
            flash_offset: ctx.flash_offset,
            load: ctx.load,
            entry: ctx.entry,
            name: ctx.name,
            claimed_arch: ctx.claimed_arch,
            bootargs: ctx.bootargs,
            complete: ctx.complete,
            trees,
            selected,
        };
        self.merge_kernel(kernel);
    }

    /// Add a kernel, or what is new about one that is there already.
    fn merge_kernel(&mut self, new: FoundKernel) {
        if let Some(old) = self.kernels.iter_mut().find(|old| old.data == new.data) {
            old.found_in.extend(new.found_in);
            if old.wrapping.len() < new.wrapping.len() {
                old.wrapping = new.wrapping;
                old.original = new.original.or(old.original.take());
            }
            old.flash_offset = old.flash_offset.or(new.flash_offset);
            old.load = old.load.or(new.load);
            old.entry = old.entry.or(new.entry);
            old.name = old.name.take().or(new.name);
            old.claimed_arch = old.claimed_arch.take().or(new.claimed_arch);
            old.selected = old.selected.take().or(new.selected);
            if new.complete == Some(true) || old.complete.is_none() {
                old.complete = new.complete;
            }
            for args in new.bootargs {
                if !old.bootargs.contains(&args) {
                    old.bootargs.push(args);
                }
            }
            for tree in new.trees {
                if !old.trees.iter().any(|(data, _)| *data == tree.0) {
                    old.trees.push(tree);
                }
            }
        } else if self.kernels.len() < MAX_KERNELS {
            self.kernels.push(new);
        } else {
            self.gave_up = true;
        }
    }

    pub fn add_tree(&mut self, data: &[u8], place: String) {
        if let Some(tree) = self.trees.iter_mut().find(|tree| tree.data == data) {
            tree.found_in.push(place);
        } else if self.trees.len() < MAX_TREES {
            self.trees.push(FoundTree {
                data: data.to_vec(),
                found_in: vec![place],
            });
        } else {
            self.gave_up = true;
        }
    }

    /// Unpack `data` if a compressed stream starts it, and scan the result.
    /// Returns `None` if it was no such stream.
    fn open_stream(&mut self, data: &[u8], mut ctx: Context) -> Option<()> {
        let format = Format::detect(data)?;
        if self.exhausted() {
            return None;
        }
        // Every extractor makes its own copies. Unpack one again only if more is
        // known about it than before.
        let key = sha1(&data[..data.len().min(1 << 16)]);
        let news = ctx.load.is_some() || !ctx.trees.is_empty() || !ctx.bootargs.is_empty();
        if let (Some(kernels), false) = (self.unpacked.get(&key), news) {
            for &kernel in kernels {
                let place = format!("{}/{}", ctx.place, format.name());
                self.kernels[kernel].found_in.push(place);
            }
            return Some(());
        }
        self.streams += 1;
        let unpacked = unpack(format, data);
        self.output += unpacked.data.len();
        let is_tree = unpacked.data.starts_with(&fdt::MAGIC);
        if unpacked.data.len() < MIN_UNPACKED && !is_tree {
            return None;
        }
        ctx.wrapping.push(format.name().into());
        ctx.place = format!("{}/{}", ctx.place, format.name());
        ctx.complete = match (ctx.complete, unpacked.complete) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (_, complete) => complete,
        };
        ctx.exact_start = true;
        ctx.depth += 1;
        let places: Vec<usize> = self.kernels.iter().map(|k| k.found_in.len()).collect();
        let whole = ctx.complete != Some(false);
        self.scan(&unpacked.data, ctx);
        if whole {
            let found = (0..self.kernels.len())
                .filter(|&i| self.kernels[i].found_in.len() > *places.get(i).unwrap_or(&0))
                .collect();
            self.unpacked.insert(key, found);
        }
        Some(())
    }

    fn stream(&mut self, data: &[u8], at: usize, ctx: &Context) -> Option<usize> {
        let format = Format::detect(&data[at..])?;
        let mut inner = ctx.inside(at, format.name());
        // open_stream names the format itself
        inner.wrapping.pop();
        inner.place = format!("{}@{at:#x}", ctx.place);
        // Where the stream ends is not known, so go on right behind its start.
        self.open_stream(&data[at..], inner).map(|_| at + 14)
    }

    /// Scan what a header describes: `body` is the kernel, packed as `packed`
    /// says or not at all, and `load` and `entry` are where it goes unpacked.
    fn payload(&mut self, body: &[u8], mut ctx: Context, load: u64, entry: u64, packed: bool) {
        if Format::detect(body).is_some() == packed {
            // If this is a loader, the addresses get dropped with the next layer.
            ctx.load = Some(load);
            ctx.entry = Some(entry);
        }
        if packed && self.open_stream(body, ctx.clone()).is_some() {
            return;
        }
        self.scan(body, ctx);
    }

    fn uimage(&mut self, data: &[u8], at: usize, ctx: &Context) -> Option<usize> {
        let header = data.get(at..at + 64)?;
        if be32(header, 0)? != 0x2705_1956 {
            return None;
        }
        let zeroed = [&header[..4], &[0; 4], &header[8..]].concat();
        if crc32(&zeroed) as usize != be32(header, 4)? {
            return None;
        }
        let end = at + 64 + be32(header, 12)?;
        let body = &data[at + 64..end.min(data.len())];
        let (load, entry) = (be32(header, 16)? as u64, be32(header, 20)? as u64);
        let (arch, kind, compression) = (header[29], header[30], header[31]);

        let mut inner = ctx.inside(at, "uImage");
        inner.name = text(&header[32..]);
        inner.claimed_arch = uimage_arch(arch).map(String::from);
        inner.original = Some(data[at..end.min(data.len())].to_vec());
        if end > data.len() {
            inner.complete = Some(false);
        }
        // An image of several files starts with their sizes.
        let multi = kind == 4;
        if multi {
            self.scan(body, inner);
        } else {
            self.payload(body, inner, load, entry, compression != 0);
        }
        Some(end)
    }

    fn tree(&mut self, data: &[u8], at: usize, ctx: &Context) -> Option<usize> {
        let (root, size) = fdt::parse(&data[at..])?;
        if root.child("images").is_some() {
            return Some(self.fit(data, at, &root, size, ctx));
        }
        if is_board(&root) {
            self.add_tree(&data[at..at + size], format!("{}@{at:#x}", ctx.place));
        }
        Some(at + size)
    }

    fn fit(&mut self, data: &[u8], at: usize, root: &Node, size: usize, ctx: &Context) -> usize {
        let images = &root.child("images").unwrap().children;
        let mut end = at + size;
        let mut bodies = Vec::new();
        for image in images {
            let external = || {
                let start = match (image.number("data-position"), image.number("data-offset")) {
                    (Some(position), _) => at.checked_add(position as usize)?,
                    (_, Some(offset)) => at
                        .checked_add(size.next_multiple_of(4))?
                        .checked_add(offset as usize)?,
                    _ => return None,
                };
                let end = start.checked_add(image.number("data-size")? as usize)?;
                Some((data.get(start..end)?, end))
            };
            if let Some(body) = image.prop("data") {
                bodies.push((image, body));
            } else if let Some((body, body_end)) = external() {
                end = end.max(body_end);
                bodies.push((image, body));
            }
        }

        let none = Vec::new();
        let configurations = root.child("configurations");
        let choices = configurations.map_or(&none, |node| &node.children);
        let default = configurations.and_then(|node| node.string("default"));
        let default = match (&default, choices.as_slice()) {
            (Some(name), _) => choices.iter().find(|choice| choice.name == *name),
            (None, [only]) => Some(only),
            _ => None,
        };
        let tree_named = |name: &str| {
            let (_, body) = bodies.iter().find(|(image, _)| image.name == name)?;
            // Trees may be packed too.
            let body = match Format::detect(body) {
                Some(format) => unpack(format, body).data,
                None => body.to_vec(),
            };
            let (root, size) = fdt::parse(&body)?;
            is_board(&root).then(|| body[..size].to_vec())
        };

        for (image, _) in &bodies {
            if image.string("type").as_deref() == Some("flat_dt") {
                if let Some(blob) = tree_named(&image.name) {
                    self.add_tree(&blob, format!("{}@{at:#x}/FIT:{}", ctx.place, image.name));
                }
            }
        }
        for (image, body) in &bodies {
            let kind = image.string("type").unwrap_or_default();
            if !matches!(
                kind.as_str(),
                "kernel" | "kernel_noload" | "multi" | "standalone"
            ) {
                continue;
            }
            let mut inner = ctx.inside(at, "FIT");
            inner.place = format!("{}:{}", inner.place, image.name);
            inner.name = image.string("description").or(root.string("description"));
            inner.claimed_arch = image.string("arch");
            if end - at <= MAX_OUTPUT {
                inner.original = Some(data[at..end].to_vec());
            }
            for choice in choices {
                if choice.string("kernel").as_ref() != Some(&image.name) {
                    continue;
                }
                let Some(blob) = choice.string("fdt").and_then(|name| tree_named(&name)) else {
                    continue;
                };
                let why = format!("FIT configuration {}", choice.name);
                if default.is_some_and(|default| std::ptr::eq(default, choice)) {
                    inner.selected = Some((blob.clone(), format!("default {why}")));
                }
                if !inner.trees.iter().any(|(data, _)| *data == blob) {
                    inner.trees.push((blob, why));
                }
            }
            let packed = image
                .string("compression")
                .is_some_and(|name| name != "none");
            match (image.number("load"), image.number("entry")) {
                (Some(load), entry) if kind != "kernel_noload" => {
                    self.payload(body, inner, load, entry.unwrap_or(load), packed)
                }
                _ if packed && self.open_stream(body, inner.clone()).is_some() => {}
                _ => {
                    self.scan(body, inner);
                }
            }
        }
        end
    }

    /// The self-extracting image of 32-bit ARM, and a tree right behind it.
    fn zimage(&mut self, data: &[u8], at: usize, ctx: &Context) -> Option<usize> {
        let number = match data.get(at..at + 4)? {
            [0x18, 0x28, 0x6f, 0x01] => le32,
            [0x01, 0x6f, 0x28, 0x18] => be32,
            _ => return None,
        };
        if just_opened(ctx, "zImage", at, 0x24) {
            return None;
        }
        let start = at.checked_sub(0x24)?;
        let size = number(data, at + 8)?.checked_sub(number(data, at + 4)?)?;
        if size < MIN_UNPACKED {
            return None;
        }
        let end = start.checked_add(size)?;
        let mut inner = ctx.inside(start, "zImage");
        if let Some((root, tree_size)) = data.get(end..).and_then(fdt::parse) {
            if is_board(&root) {
                let blob = data[end..end + tree_size].to_vec();
                inner.selected = Some((blob.clone(), "appended to the zImage".into()));
                inner.trees.push((blob, "appended to the zImage".into()));
            }
        }
        if end > data.len() {
            inner.complete = Some(false);
        }
        let body = &data[start..end.min(data.len())];
        inner.original.get_or_insert_with(|| body.to_vec());
        self.scan(body, inner);
        Some(end)
    }

    /// The self-extracting image of x86.
    fn bzimage(&mut self, data: &[u8], at: usize, ctx: &Context) -> Option<usize> {
        if data.get(at..at + 4)? != b"HdrS" || just_opened(ctx, "bzImage", at, 0x202) {
            return None;
        }
        let start = at.checked_sub(0x202)?;
        let setup = match data[start + 0x1f1] {
            0 => 4,
            sectors => usize::from(sectors),
        };
        let size = (setup + 1) * 512 + le32(data, start + 0x1f4)?.checked_mul(16)?;
        if data.get(start + 0x1fe..start + 0x200)? != [0x55, 0xaa] || size < MIN_UNPACKED {
            return None;
        }
        let end = start.checked_add(size)?;
        let mut inner = ctx.inside(start, "bzImage");
        if end > data.len() {
            inner.complete = Some(false);
        }
        let body = &data[start..end.min(data.len())];
        inner.original.get_or_insert_with(|| body.to_vec());
        self.scan(body, inner);
        Some(end)
    }

    fn android(&mut self, data: &[u8], at: usize, ctx: &Context) -> Option<usize> {
        let header = &data[at..];
        if !header.starts_with(b"ANDROID!") {
            return None;
        }
        let kernel_size = le32(header, 8)?;
        let old = le32(header, 40)? < 3 || le32(header, 40)? > 16;
        let page = if old { le32(header, 36)? } else { 4096 };
        if !page.is_power_of_two() || !(512..=1 << 17).contains(&page) {
            return None;
        }
        let body = header.get(page..page.checked_add(kernel_size)?)?;
        let args = if old {
            let parts = [header.get(64..576)?, header.get(608..1632)?];
            let parts: Vec<_> = parts.into_iter().filter_map(text).collect();
            parts.join("")
        } else {
            text(header.get(44..1580)?).unwrap_or_default()
        };

        let mut inner = ctx.inside(at, "Android boot image");
        inner.original = Some(header[..page + kernel_size].to_vec());
        if !args.is_empty() {
            inner.bootargs.push(BootArgs {
                args,
                source: "Android boot image",
            });
        }
        if old {
            let load = le32(header, 12)? as u64;
            self.payload(body, inner, load, load, false);
        } else {
            self.scan(body, inner);
        }
        // Whatever follows, such as a tree, is found on its own.
        Some(at + page + kernel_size)
    }

    /// An unpacked arm64 kernel in the middle of something else.
    fn arm64(&mut self, data: &[u8], at: usize, ctx: &Context) -> Option<usize> {
        if data.get(at..at + 4)? != b"ARM\x64" || just_opened(ctx, "Image", at, 0x38) {
            return None;
        }
        let start = at.checked_sub(0x38)?;
        // The size in memory. In the file, the end is missing since it is all zero.
        let size = u64::from_le_bytes(data.get(start + 16..start + 24)?.try_into().unwrap());
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        if size == 0 || size > MAX_OUTPUT as u64 {
            return None;
        }
        let mut inner = ctx.inside(start, "Image");
        // Where it ends in the file is not recorded.
        inner.complete = None;
        self.scan(&data[start..end.min(data.len())], inner);
        Some(start + 0x40)
    }

    /// U-Boot settings: NUL-separated `name=value`, behind a checksum if they
    /// come from flash and without one if they are built into the boot loader.
    fn find_env(&mut self, data: &[u8], ctx: &Context) {
        const SIZES: std::ops::RangeInclusive<u32> = 9..=20;
        let mut at = 0;
        while let Some(found) = find_from(data, b"bootcmd=", at) {
            at = found + 8;
            if found == 0 || self.envs.len() >= MAX_ENVS {
                continue;
            }
            let is_text = |byte: u8| byte == 0 || byte == b'\n' || (0x20..0x7f).contains(&byte);
            let floor = found.saturating_sub(1 << 16);
            let mut start = found;
            while start > floor
                && is_text(data[start - 1])
                && !(data[start - 1] == 0 && start >= 2 && data[start - 2] == 0)
            {
                start -= 1;
            }
            let ceiling = data.len().min(found + (1 << 16));
            let end = (found..ceiling.saturating_sub(1))
                .find(|&i| data[i] == 0 && data[i + 1] == 0)
                .unwrap_or(ceiling);

            // A checksum may look like text, so try each start around the first one.
            let checked = (start.saturating_sub(1)..=(start + 5).min(found)).find_map(|first| {
                // A flag byte sits between them if there are two copies.
                [4, 5].into_iter().find_map(|header| {
                    let stored = data.get(first.checked_sub(header)?..first)?;
                    let little = u32::from_le_bytes(stored[..4].try_into().unwrap());
                    SIZES.into_iter().find_map(|bits| {
                        let size = (1usize << bits).checked_sub(header)?;
                        let body = data.get(first..first.checked_add(size)?)?;
                        let sum = crc32(body);
                        (sum == little || sum == little.swap_bytes()).then_some((first, body))
                    })
                })
            });
            let (place, body, crc_ok) = match checked {
                Some((first, body)) => (first, body.to_vec(), Some(true)),
                None => {
                    let body = &data[start..end];
                    let settings = body
                        .split(|&byte| byte == 0)
                        .filter(|line| line.contains(&b'='))
                        .count();
                    // Scripts mention the name too, but are not lists of settings.
                    if settings < 4 || body.contains(&b'\n') {
                        continue;
                    }
                    (start, body.to_vec(), None)
                }
            };
            at = at.max(place + body.len());
            if !self.envs.iter().any(|env| env.data == body) {
                self.envs.push(FoundEnv {
                    data: body,
                    found_in: format!("{}@{place:#x}", ctx.place),
                    crc_ok,
                });
            }
        }
    }
}

/// The tree of a board, not an overlay or a list of something.
fn is_board(root: &Node) -> bool {
    let overlay = |node: &Node| node.child("__overlay__").is_some();
    !root.strings("compatible").is_empty()
        && !root.children.iter().any(overlay)
        && !root.children.is_empty()
}

/// Containers that may hold a kernel but are not one, whatever text is in them.
fn is_disk_or_filesystem(data: &[u8]) -> bool {
    let at = |offset: usize, magic: &[u8]| data.get(offset..).is_some_and(|d| d.starts_with(magic));
    let boot_sector = at(0x1fe, &[0x55, 0xaa]);
    at(0, b"hsqs")
        || at(0, b"sqsh")
        || at(0, b"UBI")
        || at(0, &[0x31, 0x18, 0x10, 0x06])
        || at(0, b"-rom1fs-")
        || at(0, &[0x45, 0x3d, 0xcd, 0x28])
        || at(0, &[0x85, 0x19])
        || at(0, &[0x19, 0x85])
        || at(0, b"070701")
        || at(0, b"070702")
        || at(257, b"ustar")
        || at(0x438, &[0x53, 0xef])
        || boot_sector
}

/// Skip a squashfs, which is full of compressed streams.
fn squashfs(data: &[u8], at: usize) -> Option<usize> {
    let size = data.get(at + 40..at + 48)?;
    let size = match data.get(at..at + 4)? {
        b"hsqs" => u64::from_le_bytes(size.try_into().unwrap()),
        b"sqsh" => u64::from_be_bytes(size.try_into().unwrap()),
        _ => return None,
    };
    at.checked_add(usize::try_from(size).ok()?)
        .filter(|&end| size > 96 && end <= data.len())
}

fn uimage_arch(number: u8) -> Option<&'static str> {
    Some(match number {
        2 => "arm",
        3 | 24 => "x86",
        5 => "mips",
        6 => "mips64",
        7 => "powerpc",
        9 => "sh",
        12 => "m68k",
        22 => "arm64",
        23 | 28 => "arc",
        26 => "riscv",
        _ => return None,
    })
}

fn sha1(data: &[u8]) -> [u8; 20] {
    use sha1::{Digest, Sha1};
    Sha1::digest(data).into()
}

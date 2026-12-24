use clap::Parser;
use std::path::PathBuf;

/// Convert firmware images into compressed tar archives
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    pub firmware: PathBuf,

    /// Scratch directory (optional). Default /tmp
    #[arg(long, alias("scratch_dir"))]
    pub scratch_dir: Option<PathBuf>,

    /// Output file base (optional). Default is firmware without extension. Final output will have .rootfs.tar.gz appended.
    #[arg(long)]
    pub output: Option<PathBuf>,

    /// Comma-separated list of extractors. Supported values are binwalk, binwalkv3, unblob
    #[arg(long)]
    pub extractors: Option<String>,

    /// Enable loud (verbose) output
    #[arg(long)]
    pub loud: bool,

    /// Maximum number of root-like filesystems to extract.
    #[arg(long, default_value_t = 1, alias("primary_limit"))]
    pub primary_limit: usize,

    /// Also look for the kernel and its device trees, and write what is found to <output>.kernel.tar.gz
    #[arg(long)]
    pub kernel: bool,

    /// Also write every filesystem in the image, and a list with suggested mount points, to
    /// <output>.filesystems/. Give that directory instead of the firmware to use --layout
    #[arg(long)]
    pub filesystems: bool,

    /// Build the root filesystem from the filesystems that this JSON file names, at the places it gives
    #[arg(long)]
    pub layout: Option<PathBuf>,

    /// With --layout, only print as JSON what it would do
    #[arg(long, requires("layout"))]
    pub check: bool,

    /// Overwrite existing output file
    #[arg(long)]
    pub force: bool,

    /// Show help message for the wrapper script
    #[arg(long)]
    pub wrapper_help: bool,

    /// Time limit for the binwalk extractor, in seconds. The other extractors have none.
    #[arg(long, default_value_t = 20)]
    pub timeout: u64,
}

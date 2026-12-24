use std::io;
use std::path::PathBuf;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum Fw2tarError {
    #[error("Invalid extractor {0:?} (valid options: binwalk, binwalkv3, unblob)")]
    InvalidExtractor(String),

    #[error("Provided firmware ({0:?}) is not a file.")]
    FirmwareNotAFile(PathBuf),

    #[error("Provided firmware path ({0:?}) does not exist.")]
    FirmwareDoesNotExist(PathBuf),

    #[error("Output file ({0:?}) already exists. Use --force to overwrite.")]
    OutputExists(PathBuf),

    #[error("Failed to remove old output file ({0:?}): {1}")]
    OutputRemove(PathBuf, io::Error),

    #[error("Cannot use the layout: {0}")]
    Layout(#[from] crate::filesystems::layout::LayoutError),

    #[error("{0:?} is a directory. To build from its filesystems, also give --layout")]
    LayoutMissing(PathBuf),

    #[error("--check needs the directory that --filesystems wrote, not a firmware image")]
    CheckNeedsList,

    #[error("Failed to write output archive ({0:?}): {1}")]
    OutputWrite(PathBuf, io::Error),
}

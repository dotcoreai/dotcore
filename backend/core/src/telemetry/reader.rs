//! Reads telemetry day files line by line, holding one line at a time, for the record line reader.
//!
//! An unterminated final line, left by a writer that was interrupted, is skipped silently; any
//! other unreadable line is reported with its file and line number instead of aborting the read.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use super::RECORD_FILE_EXTENSION;

/// Calls `line` with each complete line of a file and its number from one, holding one line at a
/// time. A final line without its newline is a write still in progress and is skipped.
pub(super) fn for_each_line(
    path: &Path,
    mut line: impl FnMut(usize, &[u8]),
) -> Result<(), TelemetryReadError> {
    let io_error = |source| TelemetryReadError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut reader = io::BufReader::new(fs::File::open(path).map_err(io_error)?);
    let mut buffer = Vec::new();
    for number in 1.. {
        buffer.clear();
        io::BufRead::read_until(&mut reader, b'\n', &mut buffer).map_err(io_error)?;
        let Some(complete) = buffer.strip_suffix(b"\n") else {
            break;
        };
        line(number, complete);
    }
    Ok(())
}

/// One telemetry line that could not be decoded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MalformedTelemetryLine {
    pub path: PathBuf,
    pub line: usize,
    pub message: String,
}

/// Failure to read a telemetry directory.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryReadError {
    #[error("telemetry directory {0} does not exist")]
    MissingDirectory(PathBuf),

    #[error("telemetry path {path} could not be read")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

pub(super) fn record_files(directory: &Path) -> Result<Vec<PathBuf>, TelemetryReadError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(TelemetryReadError::Io {
                path: directory.to_path_buf(),
                source,
            });
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|source| TelemetryReadError::Io {
                path: directory.to_path_buf(),
                source,
            })?
            .path();
        if path.extension().and_then(|value| value.to_str()) == Some(RECORD_FILE_EXTENSION) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

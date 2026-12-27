use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fmv_core::copy::{self, CopyOutcome};
use fmv_core::fsops::{self, RenameOutcome};
use fmv_core::types::{Preserve, SparseMode};

use crate::cli::ReflinkMode;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(destination: &Path) -> io::Result<PathBuf> {
    let parent = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".fmv-tmp-{}-{id}", std::process::id())))
}

fn try_reflink(
    source: &Path,
    destination: &Path,
    no_clobber: bool,
    preserve: Preserve,
) -> io::Result<Option<CopyOutcome>> {
    let source_file = File::open(source)?;
    let meta = source_file.metadata()?;
    if !meta.is_file() {
        return Ok(None);
    }
    let parent = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent_meta = fs::metadata(parent)?;
    if parent_meta.dev() != meta.dev() {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }

    let create_mode = if preserve.mode { 0o600 } else { 0o666 };
    let (target_path, target_file, is_temp) = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(create_mode)
        .open(destination)
    {
        Ok(file) => (destination.to_path_buf(), file, false),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if no_clobber {
                return Ok(Some(CopyOutcome::Skipped));
            }
            let (path, file) = loop {
                let candidate = temp_path(destination)?;
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&candidate)
                {
                    Ok(file) => break (candidate, file),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            };
            (path, file, true)
        }
        Err(error) => return Err(error),
    };

    let cloned = unsafe {
        libc::ioctl(
            target_file.as_raw_fd(),
            libc::FICLONE as _,
            source_file.as_raw_fd(),
        )
    };
    if cloned != 0 {
        let error = io::Error::last_os_error();
        drop(target_file);
        let _ = fs::remove_file(&target_path);
        return Err(error);
    }

    if let Err(error) = fsops::apply_fd_meta(&target_file, &source_file, &meta, preserve) {
        drop(target_file);
        let _ = fs::remove_file(&target_path);
        return Err(error);
    }
    if !preserve.mode
        && let Err(error) = fsops::set_default_fd_mode(&target_file)
    {
        drop(target_file);
        let _ = fs::remove_file(&target_path);
        return Err(error);
    }
    drop(target_file);

    if !is_temp {
        return Ok(Some(CopyOutcome::Copied));
    }

    match fsops::rename_entry(&target_path, destination, no_clobber) {
        Ok(RenameOutcome::Renamed) => Ok(Some(CopyOutcome::Copied)),
        Ok(RenameOutcome::Skipped) => {
            let _ = fs::remove_file(&target_path);
            Ok(Some(CopyOutcome::Skipped))
        }
        Err(error) => {
            let _ = fs::remove_file(&target_path);
            Err(error)
        }
    }
}

pub fn copy_file(
    source: &Path,
    destination: &Path,
    no_clobber: bool,
    chunk_threads: usize,
    preserve: Preserve,
    mode: ReflinkMode,
    sparse: SparseMode,
) -> io::Result<CopyOutcome> {
    let regular_copy = || {
        copy::copy_file_with_sparse(
            source,
            destination,
            no_clobber,
            chunk_threads,
            preserve,
            sparse,
        )
    };
    match mode {
        ReflinkMode::Never => regular_copy(),
        ReflinkMode::Auto if sparse != SparseMode::Auto => regular_copy(),
        ReflinkMode::Auto => match try_reflink(source, destination, no_clobber, preserve) {
            Ok(Some(outcome)) => Ok(outcome),
            Ok(None) | Err(_) => regular_copy(),
        },
        ReflinkMode::Always => match try_reflink(source, destination, no_clobber, preserve)? {
            Some(outcome) => Ok(outcome),
            None => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "reflink is not supported for this file",
            )),
        },
    }
}

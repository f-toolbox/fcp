use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{Scope, ScopedJoinHandle};

use serde_json::json;

use fmv_core::backup::create_backup;
use fmv_core::copy::{self, CopyOutcome};
use fmv_core::fsops;

use crate::cli::{Options, Overwrite};
use crate::reflink;

struct CopyItem {
    source: PathBuf,
    destination: PathBuf,
}

struct DirJob {
    source: PathBuf,
    destination: PathBuf,
    meta: Metadata,
    top: usize,
}

struct FileJob {
    source: PathBuf,
    destination: PathBuf,
    symlink: bool,
    hardlink_to: Option<PathBuf>,
    top: usize,
}

#[derive(Default)]
struct Stats {
    copied: usize,
    skipped: usize,
    declined: usize,
}

pub fn run(options: &Options) -> ExitCode {
    let (errors, stats) = execute(options);

    if options.json {
        for error in &errors {
            println!("{}", json!({ "event": "error", "message": error }));
        }
        println!(
            "{}",
            json!({
                "event": "summary",
                "copied": stats.copied,
                "skipped": stats.skipped,
                "declined": stats.declined,
                "failed": errors.len() + stats.declined,
                "dry_run": options.dry_run,
            })
        );
    } else {
        for error in &errors {
            eprintln!("fcp: {error}");
        }
    }

    if errors.is_empty() && stats.declined == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn execute(options: &Options) -> (Vec<String>, Stats) {
    if options.dry_run {
        return execute_dry_run(options);
    }

    let (items, mut errors) = resolve_items(options);
    if items.is_empty() {
        return (errors, Stats::default());
    }

    let mut walker = Walker::new(options, items.len());
    let copy =
        |job: &FileJob, chunk_threads: usize| match copy_file_job(job, options, chunk_threads) {
            Ok((_, true)) => None,
            Ok((top, false)) => Some(JobReport::Skipped(top)),
            Err((top, error)) => Some(JobReport::Failed(top, error)),
        };
    let ((), reports) = run_pipeline(options.threads, &copy, |pipeline| {
        let mut walked_roots = OperandRoots::default();
        for (top, item) in items.iter().enumerate() {
            if walker.stopped {
                break;
            }
            if walked_roots.overlaps(&item.destination) {
                if !pipeline.drain() {
                    walker.stopped = true;
                    break;
                }
                walked_roots = OperandRoots::default();
            }
            walked_roots.insert(&item.destination);

            let result = validate_item(item, options)
                .and_then(|()| walker.entry(pipeline, &item.source, &item.destination, top));
            if let Err(error) = result {
                walker.fail(top, error);
            }
        }
        let chunk_threads = if walker.jobs == 1 { options.threads } else { 1 };
        ((), chunk_threads)
    });

    errors.append(&mut walker.errors);

    for (_, report) in reports {
        match report {
            JobReport::Skipped(top) => walker.mark_skip(top, "exists"),
            JobReport::Failed(top, error) => {
                walker.failed[top] = true;
                errors.push(error);
            }
        }
    }

    for job in &walker.deferred {
        match hardlink_file_job(job, options) {
            Ok(top) => walker.copied[top] = true,
            Err((top, error)) => {
                walker.failed[top] = true;
                errors.push(error);
            }
        }
    }

    for job in walker.dirs.iter().rev() {
        if let Err(error) =
            fsops::apply_dir_meta(&job.source, &job.destination, &job.meta, options.preserve)
        {
            walker.failed[job.top] = true;
            errors.push(format!(
                "cannot set attributes on '{}': {}",
                job.destination.display(),
                error
            ));
        }
    }

    let mut stats = Stats::default();
    for (top, item) in items.iter().enumerate() {
        if walker.failed[top] {
            continue;
        }
        if walker.declined[top] > 0 {
            stats.declined += walker.declined[top];
            report_skipped(options, item, &mut stats, false, "declined");
            continue;
        }
        if let Some(reason) = walker.skip_reasons[top]
            && !walker.copied[top]
        {
            report_skipped(options, item, &mut stats, false, reason);
            continue;
        }
        report_copied(options, item, &mut stats, false);
    }

    (errors, stats)
}

#[derive(Default)]
struct OperandRoots<'a> {
    roots: HashSet<&'a Path>,
    ancestors: HashSet<&'a Path>,
}

impl<'a> OperandRoots<'a> {
    fn overlaps(&self, destination: &Path) -> bool {
        self.ancestors.contains(destination)
            || destination
                .ancestors()
                .any(|ancestor| self.roots.contains(ancestor))
    }

    fn insert(&mut self, destination: &'a Path) {
        self.roots.insert(destination);
        self.ancestors.extend(destination.ancestors().skip(1));
    }
}

fn execute_dry_run(options: &Options) -> (Vec<String>, Stats) {
    let (items, mut errors) = resolve_items(options);
    let mut stats = Stats::default();

    for item in &items {
        let source_meta = match fs::symlink_metadata(&item.source) {
            Ok(meta) => meta,
            Err(error) => {
                errors.push(format!(
                    "cannot stat '{}': {}",
                    item.source.display(),
                    error
                ));
                continue;
            }
        };

        if source_meta.is_dir() && !options.recursive {
            errors.push(format!(
                "-r not specified; omitting directory '{}'",
                item.source.display()
            ));
            continue;
        }

        if let Ok(destination_meta) = fs::symlink_metadata(&item.destination) {
            if source_meta.dev() == destination_meta.dev()
                && source_meta.ino() == destination_meta.ino()
            {
                errors.push(format!(
                    "'{}' and '{}' are the same file",
                    item.source.display(),
                    item.destination.display()
                ));
                continue;
            }
            if destination_meta.is_dir() && !source_meta.is_dir() {
                errors.push(format!(
                    "cannot overwrite directory '{}' with non-directory '{}'",
                    item.destination.display(),
                    item.source.display()
                ));
                continue;
            }
            if !destination_meta.is_dir() && source_meta.is_dir() {
                errors.push(format!(
                    "cannot overwrite non-directory '{}' with directory '{}'",
                    item.destination.display(),
                    item.source.display()
                ));
                continue;
            }
            if source_meta.is_dir() && destination_inside_source(&source_meta, &item.destination) {
                errors.push(format!(
                    "cannot copy a directory, '{}', into itself, '{}'",
                    item.source.display(),
                    item.destination.display()
                ));
                continue;
            }
            if options.overwrite == Overwrite::NoClobber {
                report_skipped(options, item, &mut stats, true, "exists");
                continue;
            }
            if options.update && update_says_skip(&source_meta, &destination_meta) {
                report_skipped(options, item, &mut stats, true, "not newer");
                continue;
            }
        } else {
            if source_meta.is_dir() && destination_inside_source(&source_meta, &item.destination) {
                errors.push(format!(
                    "cannot copy a directory, '{}', into itself, '{}'",
                    item.source.display(),
                    item.destination.display()
                ));
                continue;
            }
            if let Some(parent) = item.destination.parent()
                && !parent.as_os_str().is_empty()
                && !parent.is_dir()
            {
                errors.push(format!(
                    "cannot copy '{}' to '{}': destination directory does not exist",
                    item.source.display(),
                    item.destination.display()
                ));
                continue;
            }
        }

        report_copied(options, item, &mut stats, true);
    }

    (errors, stats)
}

fn report_copied(options: &Options, item: &CopyItem, stats: &mut Stats, dry_run: bool) {
    stats.copied += 1;
    let event = if dry_run { "would_copy" } else { "copied" };

    if options.json {
        println!(
            "{}",
            json!({
                "event": event,
                "source": item.source.to_string_lossy(),
                "destination": item.destination.to_string_lossy(),
            })
        );
    } else if dry_run {
        println!(
            "would copy '{}' -> '{}'",
            item.source.display(),
            item.destination.display()
        );
    } else if options.verbose {
        println!(
            "copied '{}' -> '{}'",
            item.source.display(),
            item.destination.display()
        );
    }
}

fn report_skipped(
    options: &Options,
    item: &CopyItem,
    stats: &mut Stats,
    dry_run: bool,
    reason: &str,
) {
    stats.skipped += 1;
    let event = if dry_run { "would_skip" } else { "skipped" };

    if options.json {
        println!(
            "{}",
            json!({
                "event": event,
                "source": item.source.to_string_lossy(),
                "destination": item.destination.to_string_lossy(),
                "reason": reason,
            })
        );
    } else if dry_run {
        println!(
            "would skip '{}' -> '{}' ({reason})",
            item.source.display(),
            item.destination.display()
        );
    }
}

fn update_says_skip(source_meta: &Metadata, destination_meta: &Metadata) -> bool {
    if source_meta.is_dir() || destination_meta.is_dir() {
        return false;
    }
    let source_time = (source_meta.mtime(), source_meta.mtime_nsec());
    let destination_time = (destination_meta.mtime(), destination_meta.mtime_nsec());
    source_time <= destination_time
}

fn confirm_overwrite(destination: &Path) -> bool {
    eprint!("fcp: overwrite '{}'? ", destination.display());
    let _ = io::stderr().flush();

    let mut answer = String::new();
    match io::stdin().read_line(&mut answer) {
        Ok(0) | Err(_) => false,
        Ok(_) => answer.trim_start().starts_with(['y', 'Y']),
    }
}

fn resolve_items(options: &Options) -> (Vec<CopyItem>, Vec<String>) {
    let mut errors = Vec::new();
    let mut items = Vec::new();

    let (root, exact) = if let Some(target) = &options.target_dir {
        match fs::metadata(target) {
            Ok(meta) if meta.is_dir() => (Some(target.clone()), None),
            Ok(_) => {
                return (
                    items,
                    vec![format!("target '{}' is not a directory", target.display())],
                );
            }
            Err(error) => {
                return (
                    items,
                    vec![format!(
                        "cannot access target '{}': {}",
                        target.display(),
                        error
                    )],
                );
            }
        }
    } else {
        let Some(destination) = &options.dest else {
            return (items, vec!["missing destination file operand".to_string()]);
        };
        let destination_is_dir = !options.no_target_dir
            && fs::metadata(destination)
                .map(|meta| meta.is_dir())
                .unwrap_or(false);
        if destination_is_dir {
            (Some(destination.clone()), None)
        } else {
            (None, Some(destination.clone()))
        }
    };

    if let Some(exact) = &exact
        && options.sources.len() > 1
    {
        return (
            items,
            vec![format!("target '{}' is not a directory", exact.display())],
        );
    }

    for source in &options.sources {
        let destination = if let Some(root) = &root {
            let Some(name) = source.file_name() else {
                errors.push(format!(
                    "cannot copy '{}': it has no file name",
                    source.display()
                ));
                continue;
            };
            root.join(name)
        } else {
            exact.as_ref().unwrap().clone()
        };

        let item = CopyItem {
            source: source.clone(),
            destination,
        };

        if item.source == item.destination {
            errors.push(format!(
                "'{}' and '{}' are the same file",
                item.source.display(),
                item.destination.display()
            ));
            continue;
        }

        items.push(item);
    }

    (items, errors)
}

fn validate_item(item: &CopyItem, options: &Options) -> Result<(), String> {
    let source_meta = fs::symlink_metadata(&item.source)
        .map_err(|error| format!("cannot stat '{}': {}", item.source.display(), error))?;
    let destination_meta = fs::symlink_metadata(&item.destination).ok();

    if let Some(destination_meta) = &destination_meta
        && source_meta.dev() == destination_meta.dev()
        && source_meta.ino() == destination_meta.ino()
    {
        return Err(format!(
            "'{}' and '{}' are the same file",
            item.source.display(),
            item.destination.display()
        ));
    }

    if source_meta.is_dir() {
        if !options.recursive {
            return Err(format!(
                "-r not specified; omitting directory '{}'",
                item.source.display()
            ));
        }
        if let Some(destination_meta) = &destination_meta {
            if !destination_meta.is_dir() {
                return Err(format!(
                    "cannot overwrite non-directory '{}' with directory '{}'",
                    item.destination.display(),
                    item.source.display()
                ));
            }
        } else if let Some(parent) = item.destination.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            return Err(format!(
                "cannot copy '{}' to '{}': destination directory does not exist",
                item.source.display(),
                item.destination.display()
            ));
        }
        if destination_inside_source(&source_meta, &item.destination) {
            return Err(format!(
                "cannot copy a directory, '{}', into itself, '{}'",
                item.source.display(),
                item.destination.display()
            ));
        }
    } else if let Some(destination_meta) = &destination_meta {
        if destination_meta.is_dir() {
            return Err(format!(
                "cannot overwrite directory '{}' with non-directory '{}'",
                item.destination.display(),
                item.source.display()
            ));
        }
    } else if let Some(parent) = item.destination.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        return Err(format!(
            "cannot copy '{}' to '{}': destination directory does not exist",
            item.source.display(),
            item.destination.display()
        ));
    }

    Ok(())
}

fn canonical_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    };
    loop {
        if let Ok(canonical) = fs::canonicalize(&current) {
            return Some(canonical);
        }
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent.to_path_buf(),
            Some(_) if current != Path::new(".") => current = PathBuf::from("."),
            _ => return None,
        }
    }
}

fn destination_inside_source(source_meta: &Metadata, destination: &Path) -> bool {
    let Some(parent) = destination.parent() else {
        return false;
    };
    let Some(mut current) = canonical_existing_ancestor(parent) else {
        return false;
    };

    loop {
        if let Ok(meta) = fs::metadata(&current) {
            if meta.dev() == source_meta.dev() && meta.ino() == source_meta.ino() {
                return true;
            }
        } else {
            return false;
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => return false,
        }
    }
}

fn copy_file_job(
    job: &FileJob,
    options: &Options,
    chunk_threads: usize,
) -> Result<(usize, bool), (usize, String)> {
    if let Some(backup) = &options.backup
        && fs::symlink_metadata(&job.destination).is_ok()
        && let Err(error) = create_backup(&job.destination, backup)
    {
        return Err((
            job.top,
            format!("cannot back up '{}': {}", job.destination.display(), error),
        ));
    }

    let outcome = if job.symlink {
        copy::copy_symlink(
            &job.source,
            &job.destination,
            options.overwrite == Overwrite::NoClobber,
            options.preserve,
        )
    } else {
        reflink::copy_file(
            &job.source,
            &job.destination,
            options.overwrite == Overwrite::NoClobber,
            chunk_threads,
            options.preserve,
            options.reflink,
            options.sparse,
        )
    };

    match outcome {
        Ok(CopyOutcome::Copied) => Ok((job.top, true)),
        Ok(CopyOutcome::Skipped) => Ok((job.top, false)),
        Err(error) => Err((
            job.top,
            format!(
                "cannot copy '{}' to '{}': {}",
                job.source.display(),
                job.destination.display(),
                error
            ),
        )),
    }
}

fn hardlink_file_job(job: &FileJob, options: &Options) -> Result<usize, (usize, String)> {
    let Some(first) = &job.hardlink_to else {
        return Err((job.top, "missing hard-link target".to_string()));
    };

    if let Ok(meta) = fs::symlink_metadata(&job.destination) {
        if let Some(backup) = &options.backup {
            if let Err(error) = create_backup(&job.destination, backup) {
                return Err((
                    job.top,
                    format!("cannot back up '{}': {}", job.destination.display(), error),
                ));
            }
        } else if meta.is_dir() {
            return Err((
                job.top,
                format!(
                    "cannot overwrite directory '{}' with non-directory '{}'",
                    job.destination.display(),
                    job.source.display()
                ),
            ));
        } else if let Err(error) = fs::remove_file(&job.destination) {
            return Err((
                job.top,
                format!("cannot remove '{}': {}", job.destination.display(), error),
            ));
        }
    }

    match fs::hard_link(first, &job.destination) {
        Ok(()) => Ok(job.top),
        Err(error) => Err((
            job.top,
            format!(
                "cannot link '{}' to '{}': {}",
                first.display(),
                job.destination.display(),
                error
            ),
        )),
    }
}

struct FileIdentity {
    key: (u64, u64),
    nlink: u64,
}

impl FileIdentity {
    fn of(meta: &Metadata) -> Self {
        Self {
            key: (meta.dev(), meta.ino()),
            nlink: meta.nlink(),
        }
    }
}

enum Child {
    Dir {
        source: PathBuf,
        destination: PathBuf,
        meta: Metadata,
    },
    File {
        source: PathBuf,
        destination: PathBuf,
        identity: FileIdentity,
    },
    Symlink {
        source: PathBuf,
        destination: PathBuf,
    },
    Failed(String),
}

enum JobReport {
    Skipped(usize),
    Failed(usize, String),
}

struct Walker<'a> {
    options: &'a Options,
    hardlinks: HashMap<(u64, u64), PathBuf>,
    dirs: Vec<DirJob>,
    deferred: Vec<FileJob>,
    errors: Vec<String>,
    failed: Vec<bool>,
    copied: Vec<bool>,
    skip_reasons: Vec<Option<&'static str>>,
    declined: Vec<usize>,
    jobs: usize,
    stopped: bool,
}

type CopyPipeline<'scope, 'env> = Pipeline<'scope, 'env, FileJob, JobReport>;

impl<'a> Walker<'a> {
    fn new(options: &'a Options, tops: usize) -> Self {
        Self {
            options,
            hardlinks: HashMap::new(),
            dirs: Vec::new(),
            deferred: Vec::new(),
            errors: Vec::new(),
            failed: vec![false; tops],
            copied: vec![false; tops],
            skip_reasons: vec![None; tops],
            declined: vec![0; tops],
            jobs: 0,
            stopped: false,
        }
    }

    fn fail(&mut self, top: usize, error: String) {
        self.failed[top] = true;
        self.errors.push(error);
    }

    fn mark_skip(&mut self, top: usize, reason: &'static str) {
        self.skip_reasons[top].get_or_insert(reason);
    }

    fn entry(
        &mut self,
        pipeline: &mut CopyPipeline<'_, '_>,
        source: &Path,
        destination: &Path,
        top: usize,
    ) -> Result<(), String> {
        let meta = fs::symlink_metadata(source)
            .map_err(|error| format!("cannot stat '{}': {}", source.display(), error))?;

        if meta.is_symlink() {
            return self.file(pipeline, source, destination, top, None);
        }
        if meta.is_file() {
            let identity = FileIdentity::of(&meta);
            return self.file(pipeline, source, destination, top, Some(identity));
        }
        if !meta.is_dir() {
            return Err(format!(
                "cannot copy '{}': unsupported file type",
                source.display()
            ));
        }

        self.directory(pipeline, source, destination, meta, top)
    }

    fn file(
        &mut self,
        pipeline: &mut CopyPipeline<'_, '_>,
        source: &Path,
        destination: &Path,
        top: usize,
        identity: Option<FileIdentity>,
    ) -> Result<(), String> {
        if let Ok(destination_meta) = fs::symlink_metadata(destination) {
            if destination_meta.is_dir() {
                return Err(format!(
                    "cannot overwrite directory '{}' with non-directory '{}'",
                    destination.display(),
                    source.display()
                ));
            }
            let source_meta = fs::symlink_metadata(source)
                .map_err(|error| format!("cannot stat '{}': {}", source.display(), error))?;
            if source_meta.dev() == destination_meta.dev()
                && source_meta.ino() == destination_meta.ino()
            {
                return Err(format!(
                    "'{}' and '{}' are the same file",
                    source.display(),
                    destination.display()
                ));
            }
            if self.options.overwrite == Overwrite::NoClobber {
                self.mark_skip(top, "exists");
                return Ok(());
            }
            if self.options.update && update_says_skip(&source_meta, &destination_meta) {
                self.mark_skip(top, "not newer");
                return Ok(());
            }
            if self.options.overwrite == Overwrite::Interactive && !confirm_overwrite(destination) {
                self.declined[top] += 1;
                return Ok(());
            }
        } else if let Some(parent) = destination.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            return Err(format!(
                "cannot copy '{}' to '{}': destination directory does not exist",
                source.display(),
                destination.display()
            ));
        }

        self.queue_file(pipeline, source, destination, top, identity);
        self.copied[top] = true;
        Ok(())
    }

    fn queue_file(
        &mut self,
        pipeline: &mut CopyPipeline<'_, '_>,
        source: &Path,
        destination: &Path,
        top: usize,
        identity: Option<FileIdentity>,
    ) {
        let symlink = identity.is_none();
        let hardlink_to = identity
            .filter(|identity| identity.nlink > 1)
            .and_then(|identity| match self.hardlinks.get(&identity.key) {
                Some(first) if first == destination => None,
                Some(first) => Some(first.clone()),
                None => {
                    self.hardlinks
                        .insert(identity.key, destination.to_path_buf());
                    None
                }
            });

        let deferred = hardlink_to.is_some()
            && self.options.preserve.links
            && self.options.overwrite == Overwrite::Force
            && !self.options.update;
        let job = FileJob {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            symlink,
            hardlink_to,
            top,
        };
        let sequence = self.jobs;
        self.jobs += 1;

        if deferred {
            self.deferred.push(job);
        } else if !pipeline.submit(sequence, job) {
            self.stopped = true;
        }
    }

    fn directory(
        &mut self,
        pipeline: &mut CopyPipeline<'_, '_>,
        source: &Path,
        destination: &Path,
        meta: Metadata,
        top: usize,
    ) -> Result<(), String> {
        let created = match fs::symlink_metadata(destination) {
            Ok(existing) => {
                if !existing.is_dir() {
                    return Err(format!(
                        "cannot overwrite non-directory '{}' with directory '{}'",
                        destination.display(),
                        source.display()
                    ));
                }
                if existing.dev() == meta.dev() && existing.ino() == meta.ino() {
                    return Err(format!(
                        "'{}' and '{}' are the same file",
                        source.display(),
                        destination.display()
                    ));
                }
                false
            }
            Err(_) => {
                if let Some(parent) = destination.parent()
                    && !parent.as_os_str().is_empty()
                    && !parent.is_dir()
                {
                    return Err(format!(
                        "cannot copy '{}' to '{}': destination directory does not exist",
                        source.display(),
                        destination.display()
                    ));
                }
                let mode = self.options.preserve.mode.then_some(meta.mode());
                fsops::create_dir(destination, mode).map_err(|error| {
                    format!(
                        "cannot create directory '{}': {}",
                        destination.display(),
                        error
                    )
                })?
            }
        };

        if created {
            self.dirs.push(DirJob {
                source: source.to_path_buf(),
                destination: destination.to_path_buf(),
                meta,
                top,
            });
            self.copied[top] = true;
        }

        let children = read_children(source, destination)?;
        for child in children {
            if self.stopped {
                break;
            }
            let result = match child {
                Child::Dir {
                    source,
                    destination,
                    meta,
                } => self.directory(pipeline, &source, &destination, meta, top),
                Child::File {
                    source,
                    destination,
                    identity,
                } => self.file(pipeline, &source, &destination, top, Some(identity)),
                Child::Symlink {
                    source,
                    destination,
                } => self.file(pipeline, &source, &destination, top, None),
                Child::Failed(error) => Err(error),
            };
            if let Err(error) = result {
                self.fail(top, error);
            }
        }

        Ok(())
    }
}

fn read_children(source: &Path, destination: &Path) -> Result<Vec<Child>, String> {
    let entries = fs::read_dir(source)
        .map_err(|error| format!("cannot read directory '{}': {}", source.display(), error))?;

    let mut children = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                children.push(Child::Failed(format!(
                    "cannot read directory '{}': {}",
                    source.display(),
                    error
                )));
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                children.push(Child::Failed(format!(
                    "cannot stat '{}': {}",
                    entry.path().display(),
                    error
                )));
                continue;
            }
        };
        let child_source = entry.path();
        let child_destination = destination.join(entry.file_name());

        let child = if file_type.is_dir() || file_type.is_file() {
            match entry.metadata() {
                Ok(meta) if file_type.is_dir() => Child::Dir {
                    source: child_source,
                    destination: child_destination,
                    meta,
                },
                Ok(meta) => Child::File {
                    source: child_source,
                    destination: child_destination,
                    identity: FileIdentity::of(&meta),
                },
                Err(error) => Child::Failed(format!(
                    "cannot stat '{}': {}",
                    child_source.display(),
                    error
                )),
            }
        } else if file_type.is_symlink() {
            Child::Symlink {
                source: child_source,
                destination: child_destination,
            }
        } else {
            Child::Failed(format!(
                "cannot copy '{}': unsupported file type",
                child_source.display()
            ))
        };
        children.push(child);
    }

    Ok(children)
}

const BATCH_SIZE: usize = 32;

struct Batch<T> {
    chunk_threads: usize,
    jobs: Vec<(usize, T)>,
}

#[derive(Default)]
struct ProgressState {
    outstanding: usize,
    aborted: bool,
}

#[derive(Default)]
struct Progress {
    state: Mutex<ProgressState>,
    idle: Condvar,
}

impl Progress {
    fn state(&self) -> MutexGuard<'_, ProgressState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin(&self, count: usize) {
        self.state().outstanding += count;
    }

    fn complete(&self, count: usize) {
        let mut state = self.state();
        state.outstanding = state.outstanding.saturating_sub(count);
        if state.outstanding == 0 {
            self.idle.notify_all();
        }
    }

    fn abort(&self) {
        self.state().aborted = true;
        self.idle.notify_all();
    }

    fn aborted(&self) -> bool {
        self.state().aborted
    }

    fn wait_idle(&self) -> bool {
        let mut state = self.state();
        while state.outstanding > 0 && !state.aborted {
            state = self
                .idle
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        !state.aborted
    }
}

struct JobQueue<T> {
    receiver: Mutex<Option<Receiver<Batch<T>>>>,
    progress: Progress,
}

impl<T> JobQueue<T> {
    fn next(&self) -> Option<Batch<T>> {
        let receiver = self.receiver.lock().unwrap_or_else(PoisonError::into_inner);
        receiver.as_ref()?.recv().ok()
    }

    fn close(&self) {
        self.progress.abort();
        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(receiver);
    }
}

struct CloseOnPanic<'a, T>(&'a JobQueue<T>);

impl<T> Drop for CloseOnPanic<'_, T> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.close();
        }
    }
}

type JobHandler<'env, T, R> = &'env (dyn Fn(&T, usize) -> Option<R> + Sync);

struct Pipeline<'scope, 'env, T, R> {
    scope: &'scope Scope<'scope, 'env>,
    queue: &'env JobQueue<T>,
    handler: JobHandler<'env, T, R>,
    sender: SyncSender<Batch<T>>,
    pending: Vec<(usize, T)>,
    workers: Vec<ScopedJoinHandle<'scope, Vec<(usize, R)>>>,
    threads: usize,
}

impl<'scope, 'env, T: Send + 'env, R: Send + 'env> Pipeline<'scope, 'env, T, R> {
    fn submit(&mut self, sequence: usize, job: T) -> bool {
        self.pending.push((sequence, job));
        if self.pending.len() >= BATCH_SIZE {
            self.flush(1)
        } else {
            !self.queue.progress.aborted()
        }
    }

    fn drain(&mut self) -> bool {
        self.flush(1) && self.queue.progress.wait_idle()
    }

    fn flush(&mut self, chunk_threads: usize) -> bool {
        if self.queue.progress.aborted() {
            self.pending.clear();
            return false;
        }
        if self.pending.is_empty() {
            return true;
        }
        let jobs = std::mem::replace(&mut self.pending, Vec::with_capacity(BATCH_SIZE));
        let count = jobs.len();
        if self.workers.len() < self.threads {
            let queue = self.queue;
            let handler = self.handler;
            self.workers
                .push(self.scope.spawn(move || run_worker(queue, handler)));
        }
        self.queue.progress.begin(count);
        if self
            .sender
            .send(Batch {
                chunk_threads,
                jobs,
            })
            .is_err()
        {
            self.queue.progress.abort();
            return false;
        }
        true
    }

    fn finish(mut self, chunk_threads: usize) -> Vec<(usize, R)> {
        self.flush(chunk_threads);
        let Self {
            sender, workers, ..
        } = self;
        drop(sender);

        let mut reports = Vec::new();
        let mut panic = None;
        for worker in workers {
            match worker.join() {
                Ok(found) => reports.extend(found),
                Err(payload) => {
                    panic.get_or_insert(payload);
                }
            }
        }
        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
        reports.sort_by_key(|(sequence, _)| *sequence);
        reports
    }
}

fn run_worker<T, R>(queue: &JobQueue<T>, handler: JobHandler<'_, T, R>) -> Vec<(usize, R)> {
    let _close = CloseOnPanic(queue);
    let mut reports = Vec::new();
    while let Some(batch) = queue.next() {
        for (sequence, job) in &batch.jobs {
            if let Some(report) = handler(job, batch.chunk_threads) {
                reports.push((*sequence, report));
            }
        }
        queue.progress.complete(batch.jobs.len());
    }
    reports
}

fn run_pipeline<T, R, O, W>(
    threads: usize,
    handler: &(dyn Fn(&T, usize) -> Option<R> + Sync),
    walk: W,
) -> (O, Vec<(usize, R)>)
where
    T: Send,
    R: Send,
    W: FnOnce(&mut Pipeline<'_, '_, T, R>) -> (O, usize),
{
    let threads = threads.max(1);
    let (sender, receiver) = mpsc::sync_channel(2 * threads);
    let queue = JobQueue {
        receiver: Mutex::new(Some(receiver)),
        progress: Progress::default(),
    };

    std::thread::scope(|scope| {
        let mut pipeline = Pipeline {
            scope,
            queue: &queue,
            handler,
            sender,
            pending: Vec::with_capacity(BATCH_SIZE),
            workers: Vec::new(),
            threads,
        };
        let (output, chunk_threads) = walk(&mut pipeline);
        (output, pipeline.finish(chunk_threads))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(sources: Vec<PathBuf>, dest: Option<PathBuf>) -> Options {
        Options {
            overwrite: Overwrite::Force,
            update: false,
            recursive: false,
            backup: None,
            preserve: fmv_core::types::Preserve::all(),
            reflink: crate::cli::ReflinkMode::Auto,
            sparse: crate::cli::SparseMode::Auto,
            verbose: false,
            json: false,
            dry_run: false,
            no_target_dir: false,
            target_dir: None,
            threads: 4,
            sources,
            dest,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("fcp_ops_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn copies_multiple_sources_into_directory() {
        let dir = temp_dir("multi");
        let destination = dir.join("dest");
        fs::create_dir(&destination).unwrap();
        let first = dir.join("a");
        let second = dir.join("b");
        fs::write(&first, b"1").unwrap();
        fs::write(&second, b"2").unwrap();

        let options = options(
            vec![first.clone(), second.clone()],
            Some(destination.clone()),
        );
        assert!(execute(&options).0.is_empty());
        assert_eq!(fs::read(destination.join("a")).unwrap(), b"1");
        assert_eq!(fs::read(destination.join("b")).unwrap(), b"2");
        assert!(first.exists());
        assert!(second.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_directory_without_recursive() {
        let dir = temp_dir("no_recursive");
        let source = dir.join("tree");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("f"), b"x").unwrap();
        let destination = dir.join("dest");

        let options = options(vec![source.clone()], Some(destination.clone()));
        let (errors, stats) = execute(&options);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("-r not specified"))
        );
        assert_eq!(stats.copied, 0);
        assert!(!destination.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_copying_directory_into_itself() {
        let dir = temp_dir("self");
        let source = dir.join("tree");
        fs::create_dir_all(source.join("nested")).unwrap();
        let item = CopyItem {
            source: source.clone(),
            destination: source.join("nested"),
        };
        let mut options = options(vec![source], None);
        options.recursive = true;
        let error = validate_item(&item, &options).unwrap_err();
        assert!(error.contains("into itself"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dry_run_reports_without_changing_files() {
        let dir = temp_dir("dry");
        let source = dir.join("a");
        let destination = dir.join("b");
        fs::write(&source, b"payload").unwrap();
        let mut options = options(vec![source.clone()], Some(destination.clone()));
        options.dry_run = true;
        let (errors, stats) = execute(&options);
        assert!(errors.is_empty());
        assert_eq!(stats.copied, 1);
        assert!(!destination.exists());
        assert_eq!(fs::read(&source).unwrap(), b"payload");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recursive_copy_merges_existing_destination_directory() {
        let dir = temp_dir("merge");
        let source = dir.join("tree");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(source.join("a"), b"a").unwrap();
        fs::write(source.join("sub/b"), b"b").unwrap();
        let destination = dir.join("dest");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep"), b"keep").unwrap();

        let mut options = options(vec![source], Some(destination.clone()));
        options.recursive = true;
        options.no_target_dir = true;
        let (errors, _) = execute(&options);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(fs::read(destination.join("a")).unwrap(), b"a");
        assert_eq!(fs::read(destination.join("sub/b")).unwrap(), b"b");
        assert_eq!(fs::read(destination.join("keep")).unwrap(), b"keep");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overlapping_roots_include_equal_nested_and_containing_paths() {
        let mut roots = OperandRoots::default();
        roots.insert(Path::new("d/x"));
        roots.insert(Path::new("e/y/z"));
        assert!(roots.overlaps(Path::new("d/x")));
        assert!(roots.overlaps(Path::new("d//x/")));
        assert!(roots.overlaps(Path::new("d/x/y")));
        assert!(roots.overlaps(Path::new("e/y")));
        assert!(!roots.overlaps(Path::new("d/xy")));
        assert!(!roots.overlaps(Path::new("d/y")));
        assert!(!roots.overlaps(Path::new("e/z")));
    }

    #[test]
    fn pipeline_runs_every_job_and_sorts_reports() {
        let done = std::sync::atomic::AtomicUsize::new(0);
        let handler = |job: &usize, _chunk_threads: usize| {
            done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            job.is_multiple_of(7).then_some(*job)
        };
        let (drained, reports) = run_pipeline(4, &handler, |pipeline| {
            for job in 0..5_000 {
                assert!(pipeline.submit(job, job));
            }
            assert!(pipeline.drain());
            let drained = done.load(std::sync::atomic::Ordering::SeqCst);
            for job in 5_000..10_000 {
                assert!(pipeline.submit(job, job));
            }
            (drained, 1)
        });
        assert_eq!(drained, 5_000);
        assert_eq!(done.into_inner(), 10_000);
        let reported: Vec<usize> = reports.iter().map(|(_, job)| *job).collect();
        let expected: Vec<usize> = (0..10_000usize)
            .filter(|job| job.is_multiple_of(7))
            .collect();
        assert_eq!(reported, expected);
    }

    #[test]
    fn pipeline_passes_final_chunk_threads() {
        let seen = Mutex::new(Vec::new());
        let handler = |_job: &usize, chunk_threads: usize| {
            seen.lock().unwrap().push(chunk_threads);
            None::<()>
        };
        run_pipeline(4, &handler, |pipeline| {
            pipeline.submit(0, 0);
            ((), 4)
        });
        assert_eq!(seen.into_inner().unwrap(), vec![4]);
    }

    #[test]
    fn pipeline_propagates_worker_panic_without_hanging() {
        for threads in [1, 2, 8] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let handler = |job: &usize, _chunk_threads: usize| {
                    assert_ne!(*job, 40, "worker failure");
                    None::<()>
                };
                run_pipeline(threads, &handler, |pipeline| {
                    for job in 0..1_000_000 {
                        if !pipeline.submit(job, job) {
                            break;
                        }
                        if job % 1_000 == 999 && !pipeline.drain() {
                            break;
                        }
                    }
                    ((), 1)
                })
            }));
            assert!(
                result.is_err(),
                "panic was swallowed with {threads} threads"
            );
        }
    }

    #[test]
    fn pipeline_without_jobs_spawns_nothing() {
        let handler = |_job: &usize, _chunk_threads: usize| Some(());
        let (output, reports) = run_pipeline(8, &handler, |_pipeline| (7, 1));
        assert_eq!(output, 7);
        assert!(reports.is_empty());
    }
}

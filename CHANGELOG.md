# Changelog

All notable changes to `fcp` are documented here.

## [0.3.1] - 2026-12-27

### Changed

- Recursive copies stream file jobs to the worker pool through a bounded queue
  while the tree is walked, instead of planning the whole tree first.
  Destination directories are created before their children are queued, each
  directory is read and closed before descending, and `-n`/`-u`/`-i` decisions
  and prompts stay in the walking thread. Directory metadata is applied after
  all files are copied, and errors keep walk order at every `-j` value.
- Operands are processed in order like GNU `cp`: when a later operand targets
  the same destination path as an earlier one (`fcp -r a/x b/x dest/`), the
  earlier copy finishes before the later operand is walked, so `-u` compares
  against and `-i` prompts for files the earlier operand wrote. Previously
  `-u` and `-i` saw only what existed before `fcp` started and overwrote those
  files without comparing or prompting.
- Peak memory for a 100,000-file tree (1000 dirs x 100 files, `-a`, tmpfs to
  btrfs) dropped from 64 MiB to 4.1 MiB. Wall time there is bound by the
  destination and varies widely between runs (median of 20 runs: 3.71 s before,
  3.27 s after); CPU time rose from 4.3 s to 4.7 s, mostly in the kernel. On
  the default benchmark, both binaries measured in both orders with 15 runs,
  the 100 dirs x 20 files tree went from 26.7-27.1 ms to 18.4-18.5 ms across
  filesystems and from 14.8-14.9 ms to 8.5-8.6 ms on one filesystem; 1000 small
  files went from 17.2-17.6 ms to 15.8-16.1 ms; the 256 MiB file is unchanged
  within noise. On a 30,000-file tree (300 dirs x 100 files, `-a`, 30
  interleaved runs per binary) the median wall time went from 860 ms to 782 ms,
  while kernel CPU time rose from 1193 ms to 1306 ms.
- `bench/bench-copy.sh` has an opt-in `LARGE_TREE_DIRS`/`LARGE_TREE_FILES`
  scenario; `scripts/stress-copy.sh` adds a `DEPTH` chain (default 300) copied
  under its 256-descriptor limit.

### Fixed

- Copying a directory tree deeper than the open file limit failed with
  `Too many open files`; the walk no longer keeps one directory handle open per
  level.
- A 100,000-file tree copy aborted with a failed allocation under the stress
  script's 256 MiB virtual memory limit.
- With `-a`, two file operands that are hard links of each other and share a
  basename (`fcp -a a/f b/f dest/`) removed the destination and failed to link
  it to itself; the second operand is now copied over the first.

## [0.3.0] - 2026-12-27

### Added

- `--sparse=WHEN` (`auto`, `always`, `never`) controls sparse destinations:
  `auto` keeps source holes as before, `always` also turns long runs of zero
  bytes into holes, and `never` writes fully allocated files. With
  `--reflink=auto`, a mode other than `auto` skips the clone attempt;
  `--reflink=always` combined with `--sparse=always` or `--sparse=never` is
  rejected, as in GNU `cp`.

### Changed

- Requires `fmv-core` 0.1.2.

### Fixed

- README compatibility notes no longer list `--reflink` and `--sparse` as
  missing.

## [0.2.2] - 2026-12-19

### Added

- `cargo binstall` metadata for prebuilt GNU and musl x86_64 Linux archives.
- Unified `SHA256SUMS` release manifest; the release job verifies every
  per-archive checksum before uploading.

### Changed

- Tightened dependency requirements to current stable releases.

## [0.2.1] - 2026-12-16

### Changed

- Updated dependencies (`fmv-core` 0.1.1) and repository metadata for the
  `f-toolbox` organization.

## [0.2.0] - 2026-12-16

### Added

- `--reflink[=auto|always|never]` clones same-filesystem copies with the Linux
  `FICLONE` ioctl when supported, with automatic fallback to the regular copy
  engine. Atomic overwrites and metadata preservation still apply to cloned
  files.

### Changed

- Moved `fcp` into its own repository (`f-toolbox/fcp`); it depends on the
  published `fmv-core` crate from crates.io.

## [0.1.0] - 2026-12-16

### Added

- Initial release of `fcp`, a fast multi-threaded recursive copier for Linux
  built on the shared `fmv-core` engine.
- Recursive copies (`-r`/`-R`), archive mode (`-a`), and selective metadata
  preservation (`-p`/`--preserve[=ATTR_LIST]`).
- GNU-compatible backup naming (`-b`/`--backup`, `-S`/`--suffix`,
  `VERSION_CONTROL`, `SIMPLE_BACKUP_SUFFIX`).
- `-f`, `-i`, `-n`, `-u`, `-v`, `-t`, `-T`, `-j/--threads`, `--json`,
  `--dry-run`, shell completions, and a man page.
- Differential tests against GNU `cp` on same-filesystem and cross-filesystem
  copies, plus integration tests for JSON, backups, xattrs, ACLs, and
  hard-link control.

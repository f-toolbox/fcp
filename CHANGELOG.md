# Changelog

All notable changes to `fcp` are documented here.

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

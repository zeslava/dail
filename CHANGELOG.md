# Changelog

## [Unreleased]

## [0.1.3] - 2026-12-06

### Added
- Whole-filesystem ZFS build generations with atomic publication, compatibility metadata, interruption recovery, and clone/hold-aware retention.
- `dail run --recreate` for a full replacement build and cache refresh.
- `dail cache list --build`, `prune --build`, and `clean --build`; unflagged `cache clean` still clears only pkg downloads and repository metadata.
- Build preflight checks and serialized lifecycle/cache operations.

### Changed
- Ordinary `run` starts existing stopped jails and reports running jails without rebuilding.
- `run --rebuild` replaces the working jail from the last compatible full build, skips `RUN`, replays `COPY`, and updates service/runtime configuration. Missing/incompatible cache and directory storage fall back to full builds. Both replacement flags delete the working root; changes to `RUN`, removed copied files, dependencies, and cached service account identity require `--recreate`.
- Full `build` publishes a clean snapshot before application startup; `rm` preserves build cache.

### Fixed
- Allow up to 120 seconds for removed jails to release kernel references, with progress logs; a ten-second timeout was insufficient after package installation and TCP TIME_WAIT.
- Wait for dying jails and transiently busy ZFS roots before publishing build cache; unmount before `rename -u` so failed publication leaves a busy working root in place.
- Thick ZFS roots and thin/thick snapshots/clones now target the actual child root dataset with explicit mountpoints.
- Repeated service generation replaces managed rc.d, rc.conf, and environment entries; service user setup is idempotent and UID/GID changes are rejected before fast replacement.
- Register cloned jail roots without creating a second filesystem over the clone.
- Refuse directory removal after failed unmounts and verify kernel jail removal before destroying a working root.

## [0.1.2] - 2026-03-30

### Added
- Publish pre-built `dail-freebsd-amd64` binary to GitHub Releases on every `v*` tag push
- Separate `build.yml` workflow for CI checks on pushes to `main`

## [0.1.1] - 2026-03-30

### Added
- FreeBSD release build workflow using vmactions ([#1](https://github.com/zeslava/dail/pull/1))

### Fixed
- Install `curl` via `pkg` in the FreeBSD VM before running the Rust installer ([#2](https://github.com/zeslava/dail/pull/2))

## [0.1.0] - Initial release

- Initial project structure and CLI commands

# Introduce caps.lock.cirru, SemVer-aware --strict, and enhanced upgrade --all/--lock

Implements `calcit-lang/caps#23` (tracked under `calcit-lang/calcit#3774`):

- Upgraded `cirru_edn` dependency to `0.8.3`.
- Added `src/lockfile.rs` implementing deterministic Cirru EDN `caps.lock.cirru`
  (Schema v1) recording `:schema-version` and each module's `:repository`,
  `:reference`, `:ref-kind`, 40-char immutable `:commit` SHA, and `:dependencies`.
- Preserved full backward compatibility for projects without `caps.lock.cirru`,
  while normal installs (when `--override` and `--locked` are inactive) write or
  idempotently update `caps.lock.cirru`.
- Added offline cache fast-path in `materialize_module` to reuse already-cached
  immutable `<commit>` store entries without redundant `git ls-remote` calls,
  and anti-tampering integrity verification when remote ref commits diverge from
  `caps.lock.cirru` (guiding users to `caps upgrade <pkg>` or `caps upgrade --lock`).
- Added `--locked` to enforce that `caps.lock.cirru` exists and matches the
  resolved graph without implicit modification.
- Updated `--strict` to use standard SemVer compatibility (`>=1.0.0` same major,
  `0.y.z (y > 0)` same `0.y`, and `0.0.z` exact unless approved by root
  `deps.cirru` or committed `caps.lock.cirru`), emitting clear resolution notes
  while still rejecting breaking splits, branches, and non-SemVer refs; added
  `--strict-exact` for legacy zero-promotion strict checks.
- Enhanced `caps upgrade --all` to always refresh direct/dev dependencies,
  `:calcit-version`, `@calcit/procs` (when `package.json` is present), transitive
  lockfile entries, and `.calcit/modules/` in one command; added `caps upgrade --lock`
  to refresh transitive lockfile revisions without modifying `deps.cirru`.

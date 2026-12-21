# Support isolated local candidates for consumer checks

Implements `calcit-lang/caps#15`: adds the repeatable top-level option
`--override <owner/repo>=<local-path>` for `install`, `tree`, `why`, `status`,
`verify`, and `reset` so library maintainers can validate unreleased local
candidates against real consumers without mutating `~/.config/calcit/module-caches/`
or the consumer's `deps.cirru`.

Key behavior:
- Resolves and validates each `<owner/repo>=<local-path>` (canonical path,
  directory check, duplicate rejection, and cache-boundary guard).
- Preserves full transitive dependency resolution and conflict checking so
  incomparable ref conflicts are never masked by an overlay.
- Reports honest provenance (`replaces <declared-ref>`, canonical local path,
  Git HEAD commit, and `clean`/`dirty` status) in warnings, `tree`, `why`,
  `status`, `verify`, and `.calcit/caps-state.cirru` (`:source-kind :local-candidate`,
  `:local-candidates`).
- Keeps native realizations for local candidates under `<project>/.calcit/local-realizations/`
  and never writes local candidates into the shared immutable store or forges
  immutable store receipts.
- Rejects `--override` in `--strict` mode, in mutating/global commands (`add`,
  `remove`, `outdated`, `upgrade`, `version`, `download`, `clean`, and
  `tree --workspace`), and rejects candidate views when `status`/`verify` is run
  without `--override`; `caps reset` cleanly restores the published view.

# Preserve top-level manifest metadata in `write_deps_file`

Fixes `calcit-lang/caps#3`: rewriting `deps.cirru` during `upgrade`, `outdated`,
`add`, and `remove` previously constructed a fresh EDN map containing only
`:version`, `:calcit-version`, `:dependencies`, and `:dev-dependencies`,
dropping existing top-level fields such as `:package` and `:targets`.

Updated `write_deps_file` to load and mutate the existing top-level EDN map
when the file already exists (matching `write_package_version`), remove
`:dev-dependencies` when emptied, and reject malformed/non-map files without
overwriting them. Added unit and CLI contract regression tests.

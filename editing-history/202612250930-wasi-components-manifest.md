# Add `:wasi-components` manifest parsing, conflict detection, and verification

- Added optional `:wasi-components` map parsing to `PackageDeps` in `src/main.rs`
  with full backwards compatibility for `deps.cirru` files that omit the field:
  - Validates WIT interface identifiers (`<ns>:<pkg>/<iface>` with optional `@<semver>`).
  - Validates required `:component` and optional `:wit` relative paths, rejecting
    absolute paths and `..` parent traversal.
  - Validates optional 64-character hex `:sha256` digests and optional
    `:capabilities` tag sets (`#{} :pure`).
- Added cross-module `:wasi-components` interface provider conflict detection in
  `resolve_graph` (`check_wasi_component_conflicts`), failing with a clear error
  naming the conflicting providers and interface.
- Added `verify_wasi_components` to `caps verify` (`src/caps_graph.rs` and
  `src/main.rs`) to verify file/path existence, the 8-byte WebAssembly Component
  binary header (`\0asm\x0d\x00\x01\x00`) with explicit rejection of raw core
  `.wasm` module headers (`\0asm\x01\x00\x00\x00`), and SHA-256 integrity via
  `sha2`.
- Added unit tests and CLI contract tests covering valid manifests, path
  traversal rejection, core-module-vs-component header rejection, SHA-256
  mismatch, and cross-module interface provider conflict.

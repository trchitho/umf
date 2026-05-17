# UMF — Universal Machine Format

A Dockerfile-inspired DSL for building universal bootable artifacts — VM disk images, bootc images, unikernels, and OCI containers — through a single declarative spec.

**Status**: Draft spec v0.1; implementation at scaffolding stage.

This repository holds both the UMF **specification** (MkDocs site under `docs/`, published at <https://umf.imagilux.org/>) and the **reference implementation** (Rust workspace — `umf` CLI in `src/`, libraries in `crates/`).

## Reference implementation

A Cargo workspace in hybrid layout:

- `src/main.rs` — the `umf` CLI (clap).
- `crates/umf-core` — shared types, errors, AST, OCI label namespace.
- `crates/umf-parser` — UMF source → AST.
- `crates/umf-builder` — AST → OCI artifacts (containers, VMs, bootc, unikernels).

```bash
cargo build --release    # produces target/release/umf
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets
```

Edition 2024, stable toolchain pinned in `rust-toolchain.toml`.

## Spec — local preview

```bash
uv sync
uv run mkdocs serve
```

Then open <http://127.0.0.1:8000>.

## Spec — static build

```bash
uv run mkdocs build
```

Output lands in `site/`.

## Adding dependencies

```bash
uv add <package>     # Python (MkDocs site) — updates pyproject.toml + uv.lock
cargo add <crate>    # Rust (run from inside a crate dir, or use -p <name>)
```

## Author

Gaël THEROND / Imagilux

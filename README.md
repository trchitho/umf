# UMF — Universal Machine Format

[![Rust CI](https://github.com/imagilux/umf/actions/workflows/rust.yml/badge.svg?branch=main)](https://github.com/imagilux/umf/actions/workflows/rust.yml)
[![Docs](https://github.com/imagilux/umf/actions/workflows/deploy-docs.yml/badge.svg)](https://github.com/imagilux/umf/actions/workflows/deploy-docs.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

A Dockerfile-inspired DSL for building universal bootable artifacts — VM disk images, bootc images, unikernels, and OCI containers — through a single declarative spec.

**Status**: Spec v0.2 (draft); reference implementation under active development.

This repository holds both the UMF **specification** (MkDocs site under `docs/`, published at <https://umf.imagilux.org/>) and the **reference implementation** (Rust workspace — `umf` CLI in `src/`, libraries in `crates/`).

## Reference implementation

A Cargo workspace in hybrid layout:

- `src/main.rs` — the `umf` CLI (clap).
- `crates/umf-core` — shared types, errors, AST, OCI label namespace.
- `crates/umf-parser` — UMF source → AST.
- `crates/umf-oci` — OCI primitives — manifest / config / layer emission, registry client, on-disk layout cache, build staging.
- `crates/umf-engine` — in-process container build engine — youki/`libcontainer`-backed RUN execution + overlayfs management. No `docker build` shell-out; container target runs entirely in-process.
- `crates/umf-builder` — AST → artifacts (containers, VMs, bootc, unikernels) — target lowering, FROM resolution, sparse disk emission. Consumes umf-engine for the container target.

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

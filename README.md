# UMF — Universal Machine Format

[![Rust CI](https://github.com/imagilux/umf/actions/workflows/rust.yml/badge.svg?branch=main)](https://github.com/imagilux/umf/actions/workflows/rust.yml)
[![Docs](https://github.com/imagilux/umf/actions/workflows/deploy-docs.yml/badge.svg)](https://github.com/imagilux/umf/actions/workflows/deploy-docs.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

A Dockerfile-inspired DSL that uses OCI image mechanics — layered, content-addressable, registry-distributed — to build **bootable** artifacts: VM disk images, bootc images, unikernels, and OCI containers as the degenerate case. One declarative recipe; the target is inferred from the directives.

📖 **Docs & specification**: <https://umf.imagilux.org/>

**Status** — spec **v0.3.1** (draft) · reference implementation **v1.1.0**. The container target is feature-complete (build + run + registry + OCI archives, all in-process); the VM target emits bootable disk images and boots them via QEMU / Cloud Hypervisor; bootc and unikernel targets are in progress. The spec and the binary version independently and ship from the same git history.

This repository holds both the **specification** (MkDocs site under `docs/`) and the **reference implementation** (Rust workspace — `umf` CLI in `src/`, libraries in `crates/`).

## What it does

```dockerfile
# hello.umf — no FIRMWARE ⇒ container target
FROM scratch
ROOTFS alpine:3.21
RUN apk add --no-cache nginx
ENTRYPOINT ["/usr/sbin/nginx", "-g", "daemon off;"]
```

```bash
umf build --tag local/hello:1.0 ./hello.umf   # in-process — no docker daemon
umf run local/hello:1.0                        # linked-in libcontainer runtime
umf images                                     # inspect the local OCI layout
```

Add `FIRMWARE` plus a kernel artifact via `FROM`, and the same tool emits a bootable VM disk image. See the [Quickstart](docs/quickstart.md) and [CLI Reference](docs/cli.md).

## Reference implementation

A Cargo workspace (edition 2024, stable toolchain pinned in `rust-toolchain.toml`):

- `umf` (`src/`) — the CLI (clap).
- `crates/umf-core` — shared types, errors, AST, the `org.imagilux.umf.*` label namespace.
- `crates/umf-parser` — UMF source → AST.
- `crates/umf-oci` — OCI primitives: manifest / config / layer emission, registry client, on-disk layout cache, archive import/export.
- `crates/umf-engine` — in-process container build + run (youki `libcontainer` + overlayfs). No `docker build`, no host container daemon.
- `crates/umf-vmm` — VMM control layer: a `VmRuntime` trait with QEMU (QMP) and Cloud Hypervisor (REST) backends.
- `crates/umf-builder` — AST → artifacts: target lowering, FROM resolution, sparse disk emission.

See [Architecture](docs/architecture.md) for how they fit together.

```bash
cargo build --release                                  # → target/release/umf
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
```

## Spec site — local preview

```bash
uv sync
uv run mkdocs serve      # http://127.0.0.1:8000
```

## License

Apache-2.0 — see [`LICENSE`](LICENSE). © 2026 Gaël THEROND / Imagilux.

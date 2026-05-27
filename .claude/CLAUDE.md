# UMF — Universal Machine Format

Dockerfile-inspired DSL that uses OCI image mechanics (layered, content-addressable, registry-distributed) to produce bootable artifacts — VM and bare-metal disk images, classic-boot or UKI-packaged — and OCI containers as the degenerate case.

This repository hosts two things, tightly coupled:

1. The **UMF specification** — normative source under `docs/`, published via MkDocs Material at <https://umf.imagilux.org/>.
2. The **UMF reference implementation** — Rust Cargo workspace: the `umf` CLI at the root (`src/main.rs`) and the library crates under `crates/` (`umf-core`, `umf-parser`, `umf-oci`, `umf-engine`, `umf-vmm`, `umf-builder`).

The spec is normative; the implementation is canonical. Both live in the same git history so that spec changes and the implementation that matches them ship together. They version independently: the spec is at v0.3.1, the binary at v1.1.0.

- **Status**: spec v0.3.1 (draft); reference implementation v1.1.0 — container target feature-complete (build / run / registry / OCI archives, all in-process); the unified **bootable** target emits and boots VM + bare-metal disk images (classic boot or UKI), with init-system or appliance (binary-`ENTRYPOINT`) PID 1. The former separate *bootc* and *unikernel* targets are folded into this one bootable path; real-kernel boot validation is the remaining gap.
- **Author**: Gaël THEROND / Imagilux

## Naming

UMF — *Universal* Machine Format. Matches the repo directory name `umf/` and is the canonical name throughout the spec. The label namespace is `org.imagilux.umf.*` — Imagilux is the operational entity that owns the spec and reference artifacts. Migrate any legacy `org.umf.*` (unscoped) or `org.vmf.*` / VMF reference encountered to `org.imagilux.umf.*` / UMF.

## Design pillars

1. **One DSL, two shapes — container and bootable** — inferred from the directive combination, never declared. A *bootable* build (any `FIRMWARE`) is shaped by three orthogonal axes: **`FIRMWARE`** (`none` = bare metal / hardware firmware, `uefi`/`uefi-secure` = VM via OVMF), **`BOOTLOADER`** (`systemd-boot`/`grub` = classic, `none` = UKI), and **`ENTRYPOINT`** (init system ⇒ `/sbin/init` + initramfs, binary path ⇒ *appliance* via `init=`). Container is the degenerate case: no `FIRMWARE`, no boot chain.
2. **OCI-native** — every component, including kernels, bootloaders, and build environments, ships as an OCI artifact in a standard registry. A kernel artifact is itself a UMF build that `FROM`'s a kernel-build-env (which is itself a UMF build); the system self-hosts at every level.
3. **Sovereignty-first** — any artifact is buildable from source on an air-gapped node. Registries and caches accelerate but are never required.
4. **Composable supply chain** — components are independently versioned; the same `registry → local cache → source build` resolution applies to every OCI reference: `FROM`, `BOOTLOADER`, `ROOTFS`.

## Build order (strict, boot-driven — not author-driven)

```
L0  FIRMWARE + BOOTLOADER     boot partition (GPT/ESP, UEFI; classic bootloader, or UKI when BOOTLOADER none)
L1  ROOTFS                    distro-specific base userland on root partition
L2  kernel install from FROM  FROM artifact (kernel OCI image) supplies vmlinuz + modules, installed onto L1
L3  initramfs (implicit)      generated when ENTRYPOINT is systemd/openrc; skipped for binary-path ENTRYPOINT (appliance)
L4+ RUN / ADD / ENV / ...     user-space, Docker-equivalent caching semantics
```

## Directive groups

- **Boot chain**: FIRMWARE, BOOTLOADER, ROOTFS. The kernel comes from `FROM` (polymorphic — see L0 introspection); the initramfs is generated implicitly from `ENTRYPOINT` and ROOTFS — there are no separate KERNEL or INITRD directives. Presence of FIRMWARE is what marks a bootable build (its value picks bare metal vs VM) and makes FROM mean "kernel artifact".
- **Metadata**: FROM, LABEL, ENV, ARG
- **Build steps**: SHELL, USER, WORKDIR, RUN, ADD
- **Runtime config**: ENTRYPOINT, EXPOSE, ENABLE/DISABLE, HOSTNAME, LOCALE, TIMEZONE

## Storage model

Flat layout: a single ROOTFS partition for the system. Data volumes are mounted at runtime, never declared in the DSL. This preserves a clean SYS / DATA segregation and pushes any disk shaping (resize, additional volumes, encryption) to runtime tooling — cloud-init, ignition, or whatever the operator runs. LVM/RAID-era complexity is intentionally rejected; modern filesystems plus runtime provisioning cover the legitimate cases.

Build output is always a sparse image. There is no build-time disk-size declaration — consumers (hypervisors, Redfish endpoints) provision according to runtime configuration, not an in-image hint.

## Don't import Docker assumptions

These directives diverge from Docker semantics — relying on Docker intuition will mislead:

- **EXPOSE** emits actual nftables rules with **default-deny**. Not metadata. Only explicitly-exposed ports are reachable.
- **ENTRYPOINT** is polymorphic: `systemd` / `openrc` selects an init system (bootable build — VM or bare metal) and triggers implicit L3 initramfs generation; a binary path (`/myapp` or exec form `["/usr/sbin/nginx", "-g", "daemon off;"]`) runs the executable directly as PID 1 (appliance when FIRMWARE present — `init=<path>`, no initramfs; container otherwise); `none` skips PID 1 entirely (container target where the runtime supplies init). Bare-string keywords without a leading `/` are reserved for the init-system values.
- **FROM** is polymorphic and structurally introspected. The builder reads `org.imagilux.umf.type` (or infers from manifest structure) on the resolved artifact and cross-checks it with the companion directives: with `FIRMWARE` present, FROM must resolve to a kernel artifact (`type=kernel`) and its vmlinuz + modules are installed at L2; without `FIRMWARE`, FROM is a regular container base (or `scratch`) and RUN executes in a container. Mismatches are rejected. Bootable artifacts (`type=vm`) are never valid as FROM — they are outputs, not starting points. There is no per-directive "mode" — every polymorphism lives on FROM.
- **RUN** execution depends on companion-directive context: container build (no FIRMWARE) → container, bootable build (FIRMWARE present) → micro-VM booted from the current layer state. Not a per-target switch — derived from FROM + FIRMWARE.

## Adopted Docker conventions (no surprises here)

These are intentionally Docker-shaped — reach for Docker intuition first.

- **Multi-stage**: `FROM <image> AS <name>` + `ADD --from=<name> <src> <dst>`. Each stage is an independent OCI image; the final stage's FROM + `FIRMWARE` shape selects target.
- **Cross-architecture**: `--platform=linux/<arch>` runtime flag (Buildx convention), not a DSL directive. Drives FROM / BOOTLOADER resolution (the kernel artifact pulled via FROM must match the target arch); `binfmt_misc` + qemu-user-static handle RUN steps in container mode.
- **Build secrets**: `RUN --mount=type=secret,id=<id>,target=<path> ...` for sensitive material (Secure Boot signing keys, pull credentials, etc.). Never via ARG. Secret is scoped to a single RUN, never enters a layer, never contaminates the cache key.

## Reference implementation (v1.1.0)

The `umf` CLI is daemonless and OCI-native end to end. Subcommands, grouped:

- **Authoring / build**: `parse`, `build` — target inferred (`FIRMWARE` ⇒ bootable disk image via `--disk-out`, else container OCI image via `--tag`; `--push`, `--secret`, `--metrics`).
- **Run**: `run` — container via linked-in libcontainer (`-i`, `-e`, `--entrypoint`, CMD override); VM via `--vmm=qemu|ch --disk <img>`.
- **Layout / distribution**: `images` (list / `--remove` / `--prune` — `rmi` was folded in here), `push`, `pull`, `save`, `load` (OCI Image Layout archives, skopeo/`docker save`-compatible).
- **Introspection / ops**: `inspect`, `ps` (process registry under `$XDG_STATE_HOME/umf/processes/`), `doctor` (host-runtime check).
- **Dev tooling**: `debug build` (directive-by-directive step-through), `bench` (cold + N warm, cache-determinism flags).

Global flags on every subcommand: `--layout-dir` (OCI layout cache, default `$XDG_CACHE_HOME/umf/oci-layout`) and `--trace-format` / `--trace-output` / `--trace-level` (structured tracing, sugar over `RUST_LOG`). Container builds and runs are fully in-process — no host `docker` / `podman`. Full reference in `docs/cli.md`; internals in `docs/architecture.md`.

## Repo layout

```
umf/
├── docs/                        # MkDocs source — spec + reference-implementation docs
│   ├── index.md                 # overview / pitch + impl status
│   ├── quickstart.md            # install → build → run (operator getting-started)
│   ├── compatibility.md         # per-target directive matrix
│   ├── specification.md         # normative reference — build order, resolution, directives
│   ├── examples.md              # workflow recipes
│   ├── cli.md                   # CLI reference — every umf command + flag
│   ├── architecture.md          # reference-implementation internals (crate tree, pipelines)
│   ├── assets/
│   │   ├── logo-light.svg
│   │   └── logo-dark.svg
│   └── stylesheets/
│       └── imagilux.css         # IDS overlay for mkdocs-material
├── overrides/
│   └── partials/
│       └── logo.html            # mkdocs-material partial override
├── mkdocs.yml                   # MkDocs Material config
├── pyproject.toml               # Python deps (uv-managed, MkDocs only)
├── uv.lock
├── src/                         # Rust — `umf` CLI binary
│   ├── main.rs                  # thin entrypoint → cli::run
│   ├── cli/                     # clap parsing + per-subcommand dispatch
│   └── render.rs                # `umf parse` table renderer
├── crates/                      # Rust — library crates (umf- prefix: avoids std::core shadow + ready for crates.io publication)
│   ├── umf-core/                # shared types, errors, AST, OCI label namespace
│   │   ├── Cargo.toml
│   │   └── src/
│   ├── umf-parser/              # UMF source → AST
│   │   ├── Cargo.toml
│   │   └── src/
│   ├── umf-oci/                 # OCI primitives — manifest/config/layer emission, registry client, layout cache, staging, archive import
│   │   ├── Cargo.toml
│   │   └── src/
│   ├── umf-engine/              # container build engine — libcontainer RUN executor, OCI bundle prep, overlayfs lower/upper capture; also powers umf run (container target)
│   │   ├── Cargo.toml
│   │   └── src/
│   ├── umf-vmm/                 # VMM control layer — VmRuntime trait + QEMU/QMP & Cloud Hypervisor/REST backends; powers umf run (VM) + per-RUN micro-VMs
│   │   ├── Cargo.toml
│   │   └── src/
│   └── umf-builder/             # AST → artifacts — target lowering, FROM resolution, RUN backends, bootable (VM / bare-metal / UKI) disk emission
│       ├── Cargo.toml
│       └── src/
├── Cargo.toml                   # workspace manifest + root binary package
├── Cargo.lock                   # committed (this repo ships a binary)
├── rust-toolchain.toml          # pins stable + rustfmt + clippy
├── rustfmt.toml
├── README.md
├── .gitignore
├── .github/
│   └── workflows/
│       └── deploy-docs.yml      # tag-triggered MkDocs publish
└── .claude/
    └── CLAUDE.md                # this file
```

Edit `docs/specification.md` for normative spec revisions; `docs/index.md` for pitch/overview changes; `docs/compatibility.md` for matrix or per-target notes; `docs/examples.md` for workflow recipes; `docs/quickstart.md` / `docs/cli.md` / `docs/architecture.md` for the reference-implementation (tool) docs. The `crates/` libraries and `src/` hold the reference implementation — touch those for behavior, not spec wording.

## Python tooling — uv-native (for the spec site)

The MkDocs site uses **`uv`** for all Python work. Never reach for `pip`, `python -m venv`, `pip-tools`, `requirements.txt`, or `apt install python3-*` — uv covers venv creation, dependency resolution, locking, and command execution in one tool.

```bash
uv sync                # creates .venv if missing, installs from pyproject.toml + uv.lock
uv run mkdocs serve    # live preview at http://127.0.0.1:8000
uv run mkdocs build    # static site → site/
uv add <package>       # adds to pyproject.toml, updates uv.lock and .venv
uv remove <package>    # inverse of uv add
```

`pyproject.toml` is the single source of truth for declared Python dependencies. `uv.lock` is the resolved lockfile and **is committed**. `.venv/` and `site/` are gitignored.

Don't pre-emptively check for system Python packages — assume Python and uv are present on the host.

## Release notes — reno

Binary-release notes are managed with **[`reno`](https://docs.openstack.org/reno/)**, a `uv`-managed dev dependency. Each change worth a line in the next release adds one YAML note under `releasenotes/notes/`; reno aggregates them by git tag.

```bash
uv run reno new <slug>     # create releasenotes/notes/<slug>-<hash>.yaml
uv run reno report         # render accumulated notes, grouped by tag
```

A note is RST-bodied YAML using reno's standard sections (`prelude`, `security`, `features`, `fixes`, `upgrade`, `deprecations`, `other`). Notes committed after the last `vX.Y.Z` tag belong to the next release; tagging freezes them into that version. Add a note **with** the change that warrants it rather than batching at release time.

## Rust tooling — cargo-native (for the reference implementation)

The implementation is a **Cargo workspace** in hybrid layout: the `umf` CLI sits at the repo root (`src/main.rs`) and the library crates live under `crates/` as `umf-core`, `umf-parser`, `umf-oci`, `umf-engine`, `umf-vmm`, and `umf-builder`. Each library has its own dependency footprint and is consumed by the CLI through workspace deps.

```bash
cargo check --workspace                                     # quick type-check across all crates
cargo build --workspace                                     # debug build
cargo build --release                                       # optimized binary at target/release/umf
cargo test --workspace                                      # all tests
cargo fmt --all                                             # format
cargo clippy --workspace --all-targets -- -D warnings       # lint (deny warnings)
cargo run -- <args>                                         # run the CLI
```

**Edition**: 2024. **Toolchain**: `stable` pinned via `rust-toolchain.toml` with `rustfmt` and `clippy` — rustup auto-installs on first invocation. **License**: Apache-2.0 (single license; the full text lives in `LICENSE` at the repo root with the standard appendix and a `Copyright 2026 Gaël THEROND / Imagilux` notice). **Cargo.lock**: committed (this is a binary, not a published library — reproducibility wins).

**Shared dependency policy**: declare common deps once under `[workspace.dependencies]` in the root `Cargo.toml`, then opt-in per crate via `dep = { workspace = true }`. Same for `[workspace.lints]` — lint policy is workspace-wide. Don't pin a dep in two places.

**Library boundaries** (the dependency graph is a strict tree — no cycles):

- `umf-core` — shared types, errors, AST node definitions, the `org.imagilux.umf.*` label namespace constants. No external IO. Depended on by everything else; depends on nothing.
- `umf-parser` — `&str` → AST. Lexer + grammar + diagnostics. Depends only on `umf-core`. Future LSP / linting tools depend on this without pulling in builder dependencies.
- `umf-oci` — OCI primitives. Image emission (manifest / config / layer blobs into a layout), on-disk image-layout cache, registry client (pull/push, distribution protocol), build staging directory, OCI Image Layout archive import/export. Depends only on `umf-core`.
- `umf-engine` — UMF-native container build + run engine. youki/`libcontainer`-backed RUN executor, OCI bundle preparation from a pulled image, overlayfs setup with stackable lowers + captured upper-dir. Powers both container builds and `umf run`'s container path. Depends on `umf-core` + `umf-oci`. Runs in-process — no `docker build`, no host docker/podman dependency.
- `umf-vmm` — VMM control layer. The `VmRuntime` trait plus QEMU (QMP) and Cloud Hypervisor (REST) backends. Powers both `umf run`'s VM boot path and the builder's per-RUN micro-VMs (VM target). A pure control surface — no internal umf deps.
- `umf-builder` — AST → artifacts. L0 introspection, FROM resolution, container-target lowering through `umf-engine`, micro-VM execution through `umf-vmm` (VM target), sparse disk image emission, nftables rule generation, secrets handling. Depends on `umf-core` + `umf-oci` + `umf-engine` + `umf-vmm`; deliberately does **not** depend on `umf-parser`.
- `umf` (binary, in `src/`) — CLI wiring. Depends on `umf-core`, `umf-parser`, `umf-oci`, `umf-engine`, `umf-vmm`, `umf-builder`.

The AST lives in `umf-core`, not in `umf-parser`, deliberately: it keeps `umf-builder` / `umf-oci` / `umf-engine` / `umf-vmm` free of any parser dependency and lets the layers evolve independently.

**Naming**: workspace crates use the **`umf-`** prefix (`umf-core`, `umf-parser`, `umf-oci`, `umf-engine`, `umf-vmm`, `umf-builder`). The prefix avoids shadowing `std::core` in clap's derive macro and is a precondition for publishing the libraries independently under the `imagilux` umbrella on crates.io.

## Versioned docs — mike

Versions are managed by **mike** and surfaced in the header via mkdocs-material's built-in version selector (`extra.version.provider: mike` in `mkdocs.yml`). Each published version lives in its own subdirectory of the `gh-pages` branch (`gh-pages/0.3/`, `gh-pages/latest/`, …), so they are independently browsable and frozen at publish time.

```bash
uv run mike serve                                      # local preview WITH version switcher
uv run mike deploy --push --update-aliases 0.3 latest  # publish v0.3, alias /latest/ to it
uv run mike set-default --push latest                  # make /latest/ the root redirect
uv run mike list                                       # show published versions
uv run mike delete 0.3                                 # remove a published version
```

**Live site**: https://umf.imagilux.org/ (GitHub Pages, custom domain, HTTPS-enforced; serves the `gh-pages` branch of `imagilux/umf`).

**CI-driven publish (tag-triggered)**: `.github/workflows/deploy-docs.yml` deploys on git-tag push matching `vX.Y` or `vX.Y.Z`. The tag name (minus the leading `v`) becomes the mike version slot and `latest` is repointed to it. `main` is a continuous development branch — pushes to main do *not* publish; cut a tag to release. Manual override (re-publish, backport, off-schedule) is available via the *Run workflow* button with explicit version/alias inputs. Prefer CI over local `mike deploy` to keep `gh-pages` linear.

**Cutting a release**:

```bash
# from main, after the spec content is ready
git tag v0.3 && git push origin v0.3     # publishes 0.3 + repoints latest
git tag v0.3.1 && git push origin v0.3.1 # patch release
```

**Convention**: tag spec revisions with the spec version (`0.1`, `0.2`, `0.3`, `1.0`) plus the `latest` alias on whichever is current. Pre-release work-in-progress goes under `dev`. Once a version is published, treat it as immutable; corrections go into the next version, not amendments to a published one.

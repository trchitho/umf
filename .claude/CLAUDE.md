# UMF — Universal Machine Format

Dockerfile-inspired DSL that uses OCI image mechanics (layered, content-addressable, registry-distributed) to produce bootable artifacts: VM disk images, bootc images, unikernels — and OCI containers as the degenerate case.

This repository hosts two things, tightly coupled:

1. The **UMF specification** — normative source under `docs/`, published via MkDocs Material at <https://umf.imagilux.org/>.
2. The **UMF reference implementation** — Rust Cargo workspace: the `umf` CLI at the root (`src/main.rs`) and three library crates under `crates/` (`umf-core`, `umf-parser`, `umf-builder`).

The spec is normative; the implementation is canonical. Both live in the same git history so that spec changes and the implementation that matches them ship together.

- **Status**: spec v0.3 (draft); reference implementation under active development.
- **Author**: Gaël THEROND / Imagilux

## Naming

UMF — *Universal* Machine Format. Matches the repo directory name `umf/` and is the canonical name throughout the spec. The label namespace is `org.imagilux.umf.*` — Imagilux is the operational entity that owns the spec and reference artifacts.

**Historical notes**:

- The project was originally framed as VMF (*Virtual* Machine Format) before the broader "Universal" framing took over. References to VMF or `org.vmf.*` predate the rename and should be migrated wherever encountered (old discussions, external mentions, downstream tooling).
- The label namespace was briefly `org.umf.*` (unscoped) before settling on `org.imagilux.umf.*` once the operational org was confirmed (Bitswalk is the holding parent; Imagilux is the operational entity for product work). Migrate any `org.umf.*` reference encountered to `org.imagilux.umf.*`.

## Design pillars

1. **One DSL, four targets** (VM / bootc / unikernel / container) — target is inferred from the combination of directives, not declared explicitly.
2. **OCI-native** — every component, including kernels, bootloaders, and build environments, ships as an OCI artifact in a standard registry. A kernel artifact is itself a UMF build that `FROM`'s a kernel-build-env (which is itself a UMF build); the system self-hosts at every level.
3. **Sovereignty-first** — any artifact is buildable from source on an air-gapped node. Registries and caches accelerate but are never required.
4. **Composable supply chain** — components are independently versioned; the same `registry → local cache → source build` resolution applies to every OCI reference: `FROM`, `BOOTLOADER`, `ROOTFS`.

## Build order (strict, boot-driven — not author-driven)

```
L0  FIRMWARE + BOOTLOADER     boot partition (GPT/ESP)
L1  ROOTFS                    distro-specific base userland on root partition
L2  kernel install from FROM  FROM artifact (kernel OCI image) supplies vmlinuz + modules, installed onto L1
L3  initramfs (implicit)      generated when ENTRYPOINT is systemd/openrc; skipped for binary-path ENTRYPOINT (unikernel)
L4+ RUN / ADD / ENV / ...     user-space, Docker-equivalent caching semantics
```

## Directive groups

- **Boot chain**: FIRMWARE, BOOTLOADER, ROOTFS. The kernel comes from `FROM` (polymorphic — see L0 introspection); the initramfs is generated implicitly from `ENTRYPOINT` and ROOTFS — there are no separate KERNEL or INITRD directives. Presence of FIRMWARE is what marks a VM build and makes FROM mean "kernel artifact".
- **Metadata**: FROM, LABEL, ENV, ARG
- **Build steps**: SHELL, USER, WORKDIR, RUN, ADD
- **Runtime config**: ENTRYPOINT, EXPOSE, ENABLE/DISABLE, HOSTNAME, LOCALE, TIMEZONE

## Storage model

Flat layout: a single ROOTFS partition for the system. Data volumes are mounted at runtime, never declared in the DSL. This preserves a clean SYS / DATA segregation and pushes any disk shaping (resize, additional volumes, encryption) to runtime tooling — cloud-init, ignition, or whatever the operator runs. LVM/RAID-era complexity is intentionally rejected; modern filesystems plus runtime provisioning cover the legitimate cases.

Build output is always a sparse image. There is no build-time disk-size declaration — consumers (hypervisors, Redfish endpoints) provision according to runtime configuration, not an in-image hint.

## Don't import Docker assumptions

These directives diverge from Docker semantics — relying on Docker intuition will mislead:

- **EXPOSE** emits actual nftables rules with **default-deny**. Not metadata. Only explicitly-exposed ports are reachable.
- **ENTRYPOINT** is polymorphic: `systemd` / `openrc` selects an init system (VM, bootc) and triggers implicit L3 initramfs generation; a binary path (`/myapp` or exec form `["/usr/sbin/nginx", "-g", "daemon off;"]`) runs the executable directly as PID 1 (unikernel when FIRMWARE present, container otherwise — no initramfs); `none` skips PID 1 entirely (container target where the runtime supplies init). Bare-string keywords without a leading `/` are reserved for the init-system values.
- **FROM** is polymorphic and structurally introspected. The builder reads `org.imagilux.umf.type` (or infers from manifest structure) on the resolved artifact and cross-checks it with the companion directives: with `FIRMWARE` present, FROM must resolve to a kernel artifact (`type=kernel`) and its vmlinuz + modules are installed at L2; without `FIRMWARE`, FROM is a regular container base (or `scratch`) and RUN executes in a container. Mismatches are rejected. Bootable artifacts (`type=vm` / `bootc`) are never valid as FROM — they are outputs, not starting points. There is no per-directive "mode" — every polymorphism lives on FROM.
- **RUN** execution depends on companion-directive context: container build (no FIRMWARE) → container, VM build (FIRMWARE present) → micro-VM booted from the current layer state. Not a per-target switch — derived from FROM + FIRMWARE.

## Adopted Docker conventions (no surprises here)

These are intentionally Docker-shaped — reach for Docker intuition first.

- **Multi-stage**: `FROM <image> AS <name>` + `ADD --from=<name> <src> <dst>`. Each stage is an independent OCI image; the final stage's FROM + `FIRMWARE` shape selects target.
- **Cross-architecture**: `--platform=linux/<arch>` runtime flag (Buildx convention), not a DSL directive. Drives FROM / BOOTLOADER resolution (the kernel artifact pulled via FROM must match the target arch); `binfmt_misc` + qemu-user-static handle RUN steps in container mode.
- **Build secrets**: `RUN --mount=type=secret,id=<id>,target=<path> ...` for sensitive material (Secure Boot signing keys, pull credentials, etc.). Never via ARG. Secret is scoped to a single RUN, never enters a layer, never contaminates the cache key.

## Resolved design decisions

The spec's original "Open Questions" section was resolved and removed from the spec — resolutions below are authoritative. They don't alter any directive's semantics. (The v0.1 → v0.2 bump was driven separately by the addition of the L0 Introspection section.) Future spec revisions should not re-introduce these as open.

- **No DISK directive.** Builds emit sparse images; runtime tooling handles disk-side shaping. No build-time size declaration, no LABEL hint either.
- **No PARTITION directive.** Flat ROOTFS for the system, additional volumes mounted at runtime for data. LVM and similar are intentionally out of scope — operators who need them get them via runtime provisioning, not the DSL.
- **Multi-stage builds**: Docker model verbatim (`FROM ... AS <name>` + `ADD --from=<name>`).
- **Cross-architecture**: runtime `--platform` flag, not a directive.
- **Cloud-init / Ignition**: no directive. Documented pattern using existing primitives — `ADD ./user-data /var/lib/cloud/seed/nocloud/user-data` + `ENABLE cloud-init.service`. Same shape for ignition. DSL stays agnostic of first-boot tooling.
- **Secure Boot key delivery**: BuildKit-style mounted secrets (see "Adopted Docker conventions" above). Documentation must cover both the sovereign air-gapped flow (operator-supplied local file) and the CI flow (secret manager mount).
- **UEFI-only.** BIOS / MBR is dropped. `FIRMWARE` accepts `uefi` and `uefi-secure` only; the boot partition is always GPT/ESP. Future spec revisions should not re-introduce a `bios` value.
- **FROM is polymorphic and structurally introspected.** Legal directive set, RUN execution environment, and the semantic role of FROM (base image vs kernel artifact) all derive from the FROM artifact's `org.imagilux.umf.type` label plus the companion directives (notably `FIRMWARE` for VM intent) — not from a per-directive exclusion table. This makes UMF recursive: a kernel build's build env is itself a UMF container artifact, the same rules apply at every level. Future spec revisions should not re-introduce hard-coded FROM exclusion lists, and should not re-introduce per-directive mode toggles.
- **No KERNEL directive.** The kernel is sourced from `FROM` in bootable builds — when `FIRMWARE` is present, FROM must resolve to a kernel artifact (`org.imagilux.umf.type=kernel`) and its `boot/vmlinuz-*` + `lib/modules/*` payload is installed at L2. Kernel production is an ordinary container build that writes those binaries and labels itself accordingly. The two-mode KERNEL (producer/consumer) from earlier drafts was removed in v0.3 because FROM polymorphism covers both cases with simpler, single-sourced rules. Future spec revisions should not re-introduce a KERNEL directive or per-directive mode selection.
- **No INITRD directive.** The initramfs is generated implicitly at L3 from `ENTRYPOINT` + ROOTFS context: init-system ENTRYPOINTs (`systemd`, `openrc`) trigger generation; binary-path ENTRYPOINTs (unikernel shape) skip it; the builder picks the generator (dracut, mkinitramfs, mkinitfs, …) based on the rootfs distribution. INITRD was removed in v0.3 because the directive carried no information the builder couldn't derive from ENTRYPOINT + ROOTFS. Future spec revisions should not re-introduce a standalone INITRD directive.
- **ENTRYPOINT is polymorphic.** Values are interpreted by shape: bare keyword (`systemd` / `openrc` / `none`) selects an init system mode; a leading-`/` path (or exec form `["...", ...]`) means direct binary execution as PID 1. The leading-`/` rule disambiguates paths from keywords without escape syntax. Combined with `FIRMWARE`, this also discriminates VM (FIRMWARE + init keyword), unikernel (FIRMWARE + path), and container (no FIRMWARE + path or none). Future spec revisions should not re-introduce a `binary` keyword or other special-string forms — the bare leading-`/` convention is the contract.
- **Kernel builds are ordinary container builds.** A kernel artifact is produced by a container build that writes `boot/vmlinuz-<release>` + `lib/modules/<release>/` and labels itself `org.imagilux.umf.type=kernel`. The build typically `FROM`s a published `kernel-build-env` (which carries gcc/make/the kernel's required libs), but `FROM scratch` with inline toolchain steps is equally valid. There is no special build mode — the kernel is just one more binary that a container build emits. The env is published, signable, swappable — the LLVM/clang/Rust-in-kernel escape hatch is "publish a different env and `FROM` it", no new directives. Future spec revisions should not introduce builder-supplied implicit toolchains.

## Repo layout

```
umf/
├── docs/                        # MkDocs source — normative spec
│   ├── index.md                 # overview / pitch
│   ├── compatibility.md         # per-target directive matrix
│   ├── specification.md         # normative reference — build order, resolution, directives
│   ├── examples.md              # workflow recipes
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
│   └── main.rs                  # clap entrypoint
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
│   └── umf-builder/             # AST → artifacts — target lowering, FROM resolution, RUN backends, VM/bootc/unikernel disk emission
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

Edit `docs/specification.md` for normative spec revisions; `docs/index.md` for pitch/explanation changes; `docs/compatibility.md` for matrix or per-target notes; `docs/examples.md` for workflow recipes. The `crates/` libraries and `src/main.rs` hold the reference implementation — touch those for behavior, not spec wording.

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

A note is RST-bodied YAML using reno's standard sections (`prelude`, `security`, `features`, `fixes`, `upgrade`, `deprecations`, `other`). Notes committed after the last `vX.Y.Z` tag belong to the next release; tagging freezes them into that version. Prefer adding a note **with** the change that warrants it rather than batching at release time — this bootstrap release (1.0.1) is the exception.

## Rust tooling — cargo-native (for the reference implementation)

The implementation is a **Cargo workspace** in hybrid layout: the `umf` CLI sits at the repo root (`src/main.rs`) and the three library crates live under `crates/` as `umf-core`, `umf-parser`, `umf-builder`. Each library has its own dependency footprint and is consumed by the CLI through workspace deps.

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
- `umf-oci` — OCI primitives. Image emission (manifest / config / layer blobs into a layout), on-disk image-layout cache, registry client (pull/push, distribution protocol), build staging directory. Depends only on `umf-core`.
- `umf-engine` — UMF-native container build engine. youki/`libcontainer`-backed RUN executor, OCI bundle preparation from a pulled image, overlayfs setup with stackable lowers + captured upper-dir. Depends on `umf-core` + `umf-oci`. Container builds run in-process — no `docker build`, no host docker/podman dependency.
- `umf-builder` — AST → artifacts. L0 introspection, FROM resolution, container-target lowering through `umf-engine`, micro-VM execution (VM target), sparse disk image emission, nftables rule generation, secrets handling. Depends on `umf-core` + `umf-oci` + `umf-engine`; deliberately does **not** depend on `umf-parser`.
- `umf` (binary, in `src/main.rs`) — CLI wiring. Depends on `umf-core`, `umf-parser`, `umf-oci`, `umf-builder`.

The AST lives in `umf-core`, not in `umf-parser`, deliberately: it keeps `umf-builder` / `umf-oci` / `umf-engine` free of any parser dependency and lets the layers evolve independently.

**Naming**: workspace crates use the **`umf-`** prefix (`umf-core`, `umf-parser`, `umf-oci`, `umf-engine`, `umf-builder`). We initially tried unprefixed `core` / `parser` / `builder` — clap's `#[derive(Parser)]` broke on the first `cargo check` because the local `core` crate shadowed `std::core` in the macro's `core::env::*` paths. Beyond fixing that, the prefix is a precondition for publishing libraries independently under the `imagilux` umbrella on crates.io.

## Versioned docs — mike

Versions are managed by **mike** and surfaced in the header via mkdocs-material's built-in version selector (`extra.version.provider: mike` in `mkdocs.yml`). Each published version lives in its own subdirectory of the `gh-pages` branch (`gh-pages/0.2/`, `gh-pages/latest/`, …), so they are independently browsable and frozen at publish time.

```bash
uv run mike serve                                    # local preview WITH version switcher
uv run mike deploy --push --update-aliases 0.2 latest  # publish v0.2, alias /latest/ to it
uv run mike set-default --push latest                # make /latest/ the root redirect
uv run mike list                                     # show published versions
uv run mike delete 0.2                               # remove a published version
```

**Live site**: https://umf.imagilux.org/ (GitHub Pages, custom domain, HTTPS-enforced; serves the `gh-pages` branch of `imagilux/umf`).

**CI-driven publish (tag-triggered)**: `.github/workflows/deploy-docs.yml` deploys on git-tag push matching `vX.Y` or `vX.Y.Z`. The tag name (minus the leading `v`) becomes the mike version slot and `latest` is repointed to it. `main` is a continuous development branch — pushes to main do *not* publish; cut a tag to release. Manual override (re-publish, backport, off-schedule) is available via the *Run workflow* button with explicit version/alias inputs. Prefer CI over local `mike deploy` to keep `gh-pages` linear.

**Cutting a release**:

```bash
# from main, after the spec content is ready
git tag v0.2 && git push origin v0.2     # publishes 0.2 + repoints latest
git tag v0.2.1 && git push origin v0.2.1 # patch release
```

**Convention**: tag major spec revisions with the spec version (`0.1`, `0.2`, `1.0`) plus the `latest` alias on whichever is current. Pre-release work-in-progress goes under `dev`. Once a version is published, treat it as immutable; corrections go into the next version, not amendments to a published one.

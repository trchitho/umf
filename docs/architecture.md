# Architecture

How the UMF reference implementation (**v1.1.0**) is built — for contributors, and for operators who want to know what runs where. The [Specification](specification.md) defines the DSL itself and versions independently from the binary; this page tracks the implementation.

## Workspace

A single `umf` binary on a strict, acyclic tree of library crates (the `umf-` prefix keeps them independently publishable and avoids shadowing `std::core` in clap's derive macro):

```text
umf-core            shared types, errors, AST, org.imagilux.umf.* label constants — no IO
 ├─ umf-parser      &str → AST: lexer, grammar, diagnostics (depends only on core)
 ├─ umf-oci         OCI primitives: manifest/config/layer emission, registry client
 │   │              (pull/push), on-disk layout cache, build staging, archive import/export
 │   └─ umf-engine  in-process container build + run: libcontainer RUN executor,
 │                  OCI bundle prep, overlayfs lower/upper capture
 ├─ umf-vmm         VMM control layer: VmRuntime trait + QEMU (QMP) & Cloud Hypervisor
 │                  (REST) backends — pure control surface, no internal umf deps
 └─ umf-builder     AST → artifacts: L0 introspection, FROM resolution, container
                    lowering (via umf-engine), micro-VM RUN + disk emission (via
                    umf-vmm), nftables rules, secrets
umf (src/)          CLI: clap parsing + per-subcommand dispatch + output renderers
```

Two deliberate choices keep the tree clean:

- **The AST lives in `umf-core`, not `umf-parser`.** So `umf-builder`, `umf-oci`, and `umf-engine` carry no parser dependency, and `umf-builder` consumes an already-parsed AST handed to it by the CLI.
- **`umf-vmm` has no internal UMF dependencies.** It's a pure VMM control surface — callers feed it a spec and drive the resulting handle through the `VmRuntime` trait. Both the build path (per-RUN micro-VMs) and the run path (booting a finished image) reuse it instead of scattering `qemu-system-*` invocations.

## Two pipelines, one DSL

The target is inferred from the recipe — presence of `FIRMWARE` is the switch — and `umf-builder` lowers the AST down one of two paths.

**Container target** (no `FIRMWARE`): `FROM <image>` / `scratch` supplies the starting filesystem; RUN / ADD / ENV / … stack user-space layers on top. Everything runs in-process through `umf-engine`.

**Bootable target** (`FIRMWARE` present — `none` = bare metal, `uefi` = VM): the boot-driven build order applies —

```text
L0  FIRMWARE + BOOTLOADER     GPT/ESP boot partition (UEFI-only)
L1  ROOTFS                    distro base userland on the root partition
L2  kernel install from FROM  FROM resolves to a kernel artifact; its
                              boot/vmlinuz-* + lib/modules/* land on L1
L3  initramfs (implicit)      generated when ENTRYPOINT is systemd/openrc;
                              skipped for a binary-path ENTRYPOINT (init=, appliance)
L4+ RUN / ADD / ENV / …       user-space; RUN runs in a micro-VM booted from
                              the current layer state
```

Each filesystem-modifying directive becomes one content-addressed layer; re-builds reuse layers whose input hash (directive text + input context) is unchanged — Docker-equivalent caching semantics.

## The container engine (in-process)

`umf-engine` is what lets container builds and runs need **no host container CLI** — no `docker`, no `podman`, no daemon. It embeds youki's `libcontainer`:

- **Bundle prep** turns a pulled OCI image into a runnable bundle (rootfs directory + `config.json`).
- **overlayfs** stacks the image layers as lowers and captures a RUN step's writes in an upper-dir, which `umf-builder` packs into the next layer.
- **`LibcontainerRuntime`** executes the step — rootless by default, with uid/gid mapping derived from the caller. A `NoopRuntime` backs dry-runs and tests.

`umf run` reuses the same engine: it translates an image's ENTRYPOINT + CMD (plus CLI overrides) into a run spec and drives libcontainer end-to-end.

## The VMM layer (dual backend)

`umf-vmm` exposes one `VmRuntime` trait with two backends behind it:

- **QEMU** — `qemu-system-<arch>`, controlled post-spawn over [QMP](https://qemu.readthedocs.io/en/latest/interop/qmp-intro.html) via the typed `qapi` crate (boot-ready detection, status queries, graceful shutdown).
- **Cloud Hypervisor** — controlled over its OpenAPI REST socket via the generated `cloud-hypervisor-client`. Rust-native, faster boot; needs an explicit firmware path.

`umf run --vmm=qemu|ch --disk <img>` boots a built disk image; the same crate backs the builder's per-RUN micro-VMs for VM-target RUN steps.

## OCI everywhere

Every component — base images, kernels, kernel-build-envs, rootfs, bootloaders — is an ordinary OCI artifact, and every reference (`FROM`, `ROOTFS`, `BOOTLOADER`) resolves through one chain:

```text
registry  →  local layout cache  →  build from source
```

`umf-oci` owns this: a v2 registry client (pull / push), an on-disk **image-layout cache** (default `$XDG_CACHE_HOME/umf/oci-layout`, overridable with `--layout-dir`), and OCI Image Layout archive import/export (`umf save` / `load`, round-tripping with skopeo and `docker save`). When the cache already holds a digest, the resolver short-circuits the pull — which is what lets a pre-warmed, air-gapped node build with no network at all (see [Examples → Air-gapped operation](examples.md#air-gapped-operation)).

Artifacts self-describe via the `org.imagilux.umf.type` label (`container` / `kernel` / `rootfs` / `bootloader` / `vm`); the builder reads it during **L0 introspection** to validate `FROM` against the companion directives (see [L0 Introspection](specification.md#l0-introspection)).

## Daemonless, with a process registry

There is no UMF daemon. Each `umf build` / `umf run` does its work in-process and writes a record under `$XDG_STATE_HOME/umf/processes/`. `umf ps` reads that registry, so finished builds and runs stay visible as history — `docker ps -a` ergonomics without a background service. `umf ps --prune` trims finished records.

## Observability

- **Tracing** — structured spans across the whole pipeline (`--trace-format text|json|pretty`, `--trace-level`, sugar over `RUST_LOG`). `json` is pipeable to `jq` / Loki / Honeycomb.
- **Per-build metrics** — `umf build --metrics text|json` reports timings, layer count, and total bytes; `json` is CI-friendly.
- **Benchmarking** — `umf bench` runs a recipe cold + N warm and reports median / p99 / min / max plus cache-determinism invariants.

## Spec vs. implementation versioning

The **spec** (this site's normative pages) and the **binary** version independently: the spec is at `v0.3.1`, the reference implementation at `v1.1.0`. The docs site is mike-versioned by spec version; binary releases are tagged separately and carry their own reno-managed release notes. Both ship from the same git history, so a spec change and the implementation that matches it land together.

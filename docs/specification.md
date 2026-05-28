# Specification

The normative reference for UMF directive behavior, build order, and artifact resolution.

For the project pitch, design rationale, and target matrix, see [Overview](index.md). For end-to-end workflows (building a kernel, rootfs, composing a VM), see [Examples](examples.md).

---

## Build Order

The build pipeline processes directives in a strict dependency order; each phase contributes to the OCI image. For bootable builds the kernel binaries come from the artifact referenced by `FROM` — there is no separate `KERNEL` directive.

```
ROOTFS (L1) → kernel install from FROM (L2) → initramfs (L3, init-system builds only) → RUN/ADD/... (L4+)
        └─ umf build emits a plain OCI image (type=bootable);  L0 (boot partition) is laid down later by umf compile
```

- **L1** — Root filesystem: distro-specific base rootfs unpacked onto the build's staging tree.
- **L2** — Kernel: the `FROM` artifact (a kernel OCI image) is pulled and its `boot/vmlinuz-*` and `lib/modules/*` payload is installed onto L1.
- **L3** — Initramfs: generated implicitly from L2's modules and L1's filesystem context when `ENTRYPOINT` is an init system (`systemd` or `openrc`), and shipped inside the image rootfs. Skipped when `ENTRYPOINT` is a binary path (appliance shape) — the kernel jumps straight to the binary via `init=`. There is no separate INITRD directive; the builder picks the generator (dracut, mkinitramfs, mkinitfs, …) based on `ENTRYPOINT` and ROOTFS.
- **L4+** — User-space layers: RUN, ADD, ENV, etc. Each directive that produces a filesystem diff becomes one content-addressed layer; subsequent builds reuse layers whose input hash (the directive text plus the input context) matches a previously-emitted blob.

`umf build` emits all of the above as a **plain OCI image** (`org.imagilux.umf.type=bootable`) carrying a [boot manifest](#boot-manifest-labels). **L0 — the boot partition** (GPT/ESP, plus a classic bootloader entry or a UKI) is *not* a build layer: it is laid down by `umf compile`, which projects the image into a disk on demand. Firmware (OVMF for a VM, the hardware's own on bare metal) is supplied at run/deploy time, never built in. UMF is UEFI-only (GPT/ESP, FAT32); BIOS / MBR is not supported.

Container builds skip L1–L3 (and L0) entirely: `FROM <image>` (or `FROM scratch`) supplies the starting filesystem, then user-space layers stack on top.

## Artifact Resolution

Every reference to an OCI artifact — `FROM`, `BOOTLOADER`, `ROOTFS` — follows the same resolution chain:

```
Registry lookup → Local cache → Build from source
```

This means any UMF file can bootstrap on a fully air-gapped, single-node setup — you pay the build-time penalty once, then artifacts are cached locally. Stand up a local registry and other nodes pull from it. Federate registries across sites for a full supply chain. Entry at any point in the chain works.

## L0 Introspection

Every UMF artifact self-describes its target type via the `org.imagilux.umf.type` label set at build time. When a downstream build's `FROM` resolves to an OCI artifact, the builder reads that label — and, when absent, infers from manifest structure (presence of boot-chain layers, ENTRYPOINT value) — to determine the legal directive set and the RUN execution environment.

`FROM` is polymorphic, and **what it resolves to** is the single source of truth for the build's shape: a base image (or `scratch`) makes it a container build; a kernel artifact makes it a bootable build. The builder reads the resolved artifact's label and shapes the build accordingly — there is no `FIRMWARE` directive to declare intent separately. Mismatches (a directive that doesn't fit the resolved shape) are rejected at build start.

The rule is single-sourced from the FROM type, rather than per-directive exclusion tables:

- **`FROM scratch`** — blank starting point. A container build: user-space layers (RUN, ADD, ENV, …) stack on top to construct the artifact from nothing. It has no kernel, so it is never bootable.
- **`FROM` resolves to a container-shaped artifact** (no boot chain — `org.imagilux.umf.type=container` or label absent) — a container build. RUN executes in a container; user-space directives layer on top.
- **`FROM` resolves to a kernel artifact** (`org.imagilux.umf.type=kernel`) — a bootable build: using a kernel as the base is exactly what makes the build bootable. Its `boot/vmlinuz-*` and `lib/modules/*` are installed at L2 (see [Build Order](#build-order)), `BOOTLOADER` / `ROOTFS` are unlocked, and RUN executes in a micro-VM. The result is `type=bootable`.
- **`FROM` resolves to a bootable image** (`org.imagilux.umf.type=bootable`) — **valid**: a bootable image is a regular OCI image, so it can be extended like any base, and the result stays bootable. (It can also be projected straight to a disk with `umf compile`.) The old `type=vm` no longer exists — a projected disk is never an OCI artifact.

Kernel and rootfs publishing are themselves ordinary container builds. A kernel build `FROM`s either `scratch` (and fetches, compiles, and installs the kernel through RUN steps) or a pre-built kernel-build-env (and runs a build script over the supplied `.config`). Either way, it writes `boot/vmlinuz-<release>` and `lib/modules/<release>/` to its filesystem and labels itself `org.imagilux.umf.type=kernel`. The output is a regular OCI image — what makes it a "kernel artifact" is the label plus the file layout, not a special build mode. Downstream bootable builds reference it via `FROM` exactly like any other OCI image. The same shape applies to rootfs and bootloader publishing.

This is what makes UMF recursive. A kernel build `FROM`s a container-shaped kernel-build-env. That env was itself built `FROM debian:bookworm`, also container-shaped. Walking the chain requires no special cases — the same introspection rule applies at every level.

## Boot-manifest labels

A **bootable OS image** — one built `FROM` a `type=kernel` artifact — carries a small set of `org.imagilux.umf.*` labels (alongside `type`) that make it *self-describing for projection*. The projection step (`umf compile`) reads them to assemble a bootable disk from the image **alone** — no recipe, no out-of-band parameters. They are emitted by the builder, not authored directly.

| Label | Meaning | Values |
|-------|---------|--------|
| `org.imagilux.umf.entrypoint` | PID-1 mode | `systemd` / `openrc` (init system + generated initramfs) · `appliance` (binary as PID 1 via `init=`, no initramfs) · `none` |
| `org.imagilux.umf.kernel.release` | Embedded kernel release | e.g. `7.0.0`; modules at `/usr/lib/modules/<release>/` |
| `org.imagilux.umf.kernel.vmlinuz` | Path to the kernel image within the rootfs | e.g. `/boot/vmlinuz-7.0.0` |
| `org.imagilux.umf.kernel.cmdline` | Extra kernel cmdline appended at projection | the appliance `init=<path> [-- args]` fragment; empty for init systems |
| `org.imagilux.umf.initramfs` | Path to the generated initramfs within the rootfs | absent ⇒ appliance (no initramfs) |
| `org.imagilux.umf.rootfs.fs` | Root-partition filesystem the projector formats | `squashfs` · `erofs` · `ext4` |
| `org.imagilux.umf.bootloader` | Kernel packaging the projector applies | `systemd-boot` / `grub` (classic) · `none` (UKI) |

The `root=` / `rootfstype=` / console portions of the kernel command line are derived by the projector from the partition layout and `rootfs.fs`; only `kernel.cmdline` is carried on the image. Because the disk is derived entirely from these labels plus the image's ordinary layers, the same OCI image is both a `podman`-runnable container **and** a projectable bootable artifact — "bootable" is additive metadata, not a distinct artifact kind.

## Multi-Stage Builds

A single UMF source file can declare multiple build stages, each with its own `FROM` and its own directive sequence. Stages are named with `FROM <ref> AS <name>` and the final stage determines the build shape (its `FROM` selects container or bootable). Earlier stages produce intermediate artifacts whose files can be copied into the final stage with `ADD --from=<name> <src> <dst>`.

Each stage is an independent OCI image internally; only the final stage's filesystem ends up in the published artifact. Intermediate stages serve as throwaway compile / build environments — toolchains, source trees, and build caches stay out of the shipped image.

#### Example

```dockerfile
FROM rust:1.85 AS build
ADD ./src /src
WORKDIR /src
RUN cargo build --release

FROM scratch
ROOTFS alpine:3.21
ADD --from=build /src/target/release/myapp /usr/local/bin/myapp
ENTRYPOINT ["/usr/local/bin/myapp"]
```

## Cross-Architecture Builds

The target architecture is selected by a CLI flag (`--platform=<os>/<arch>`), not a DSL directive — the same source can produce builds for multiple architectures without duplicating definitions.

```bash
umf build --platform=linux/arm64 -t myapp:1.0 .
umf build --platform=linux/amd64 -t myapp:1.0 .
```

`--platform` drives every component-resolution decision: the kernel artifact pulled via `FROM` must match the target architecture, the bootloader binaries must match, base images for container builds are pulled at the matching arch. RUN steps in container mode use `binfmt_misc` + qemu-user-static for cross-arch execution on the host. The default when `--platform` is omitted is the host's native architecture.

## Build Secrets

Sensitive material (signing keys, registry credentials, private-repo tokens) must never enter a layer — anything written to a `RUN` step's filesystem becomes a content-addressed blob and remains recoverable from the published image. UMF supports BuildKit-style mounted secrets so the secret is available to one specific `RUN` step and never persisted:

```dockerfile
RUN --mount=type=secret,id=signing-key,target=/run/secrets/key sbsign --key /run/secrets/key ...
```

The CLI supplies the secret value at build time, either from a file or from an environment variable:

```bash
umf build --secret id=signing-key,src=./key.pem -t myimage:1.0 .
umf build --secret id=signing-key,env=SIGNING_KEY -t myimage:1.0 .
```

The secret is mounted as a tmpfs file inside the `RUN` step's container or VM, scoped to that step. It does not enter any layer, does not contribute to the cache key (so a rotated key doesn't invalidate downstream caches), and is unavailable to subsequent steps. `RUN --mount=type=secret` is the only sanctioned channel for sensitive build inputs — never pass secrets through `ARG` (which is recorded in the image history) or `ADD` (which writes to a layer).

---

## Directives Reference

### FROM

| Property  | Value |
|-----------|-------|
| Status    | Required (defaults to `scratch` for container builds; must be explicit — a kernel artifact — for bootable builds) |
| Values    | `image_name:release` \| `scratch` |
| Default   | `scratch` (container builds only) |
| Multiple  | One per stage (multi-stage builds use `FROM ... AS <name>`) |
| Semantics | Polymorphic — see [L0 Introspection](#l0-introspection) |

References the starting OCI artifact for the build. What `FROM` resolves to **is** the build's shape:

- **Container build**: `FROM` is a base image; `scratch` means no base — user-space layers stack on top of an empty filesystem.
- **Bootable build**: `FROM` resolves to a kernel artifact (`org.imagilux.umf.type=kernel`) — that is what makes the build bootable. The builder installs `boot/vmlinuz-*` and `lib/modules/*` from the resolved artifact onto L1 as part of the L2 kernel install phase. A `type=bootable` image is itself a valid `FROM` — extend it like any base; the result stays bootable.

Mismatches are rejected at build start: e.g. a boot-chain directive (`BOOTLOADER`, `ROOTFS`) on a `FROM scratch` or a container base (no kernel source).

#### Example

Container build:

```dockerfile
FROM ubuntu:24.04
```

```dockerfile
FROM scratch
```

Bootable build:

```dockerfile
FROM imagilux/kernel-linux:7.0
BOOTLOADER systemd-boot
```

### LABEL

| Property | Value |
|----------|-------|
| Status   | Optional |
| Multiple | Yes |

Key/value metadata written to the OCI manifest. Used for structural information:

- Organization, author, name, release/version
- Description, tags
- Artifact type hints (e.g. `org.imagilux.umf.type=kernel`)
- Arbitrary metadata

Labels are inherited from previous layers when building on top of an existing image.

#### Example

```dockerfile
LABEL <key>=<value>
```

### ENV

| Property | Value |
|----------|-------|
| Status   | Optional |
| Multiple | Yes |

Sets environment variables that are embedded in the image and persist at runtime.

#### Example

```dockerfile
ENV <key>=<value>
```

### ARG

| Property | Value |
|----------|-------|
| Status   | Optional |
| Multiple | Yes |

Build-time only variables. Not kept in the final image.

#### Example

```dockerfile
ARG <name>=<default>
```

### BOOTLOADER

| Property | Value |
|----------|-------|
| Status   | Optional (bootable builds) |
| Values   | `grub` \| `systemd-boot` \| `none` |
| Default  | `systemd-boot` |

Selects how the kernel is loaded:

- `systemd-boot` / `grub` — **classic**: the chosen bootloader is installed on the L0 boot partition and loads the kernel + initramfs via a loader entry.
- `none` — **UKI** (Unified Kernel Image): no bootloader. The kernel, initramfs, and command line are wrapped in a single `systemd-stub` `.efi` placed at the ESP fallback path, which the firmware boots directly. UMF assembles the UKI at **compile** time (via `ukify`), using the kernel from `FROM`, the initramfs (when the ENTRYPOINT is an init system), and the computed command line (`root=…`, plus `init=<binary>` for a binary ENTRYPOINT). Classic-vs-UKI is decided by this value alone — the `FROM` kernel artifact is unchanged either way.

#### Example

```dockerfile
BOOTLOADER systemd-boot   # classic
BOOTLOADER none           # UKI — firmware boots the kernel .efi directly
```

### ROOTFS

| Property | Value |
|----------|-------|
| Status   | Optional |
| Values   | `distribution:release` \| `none` |
| Default  | `none` |

Unpacks a distro-specific root filesystem onto the root partition (L1). This provides the base userland (package manager, libc, core utilities) without a kernel.

#### Example

```dockerfile
ROOTFS <distribution>:<release>
```

### SHELL

| Property | Value |
|----------|-------|
| Status   | Optional |
| Values   | `bash` \| `sh` \| `powershell` \| `none` |
| Default  | `sh` |

Sets which shell is used to execute RUN instructions.

#### Example

```dockerfile
SHELL sh
```

### USER

| Property | Value |
|----------|-------|
| Status   | Optional |
| Default  | `root` |

Switches the execution context to the specified user. Creates the user if it does not exist.

#### Example

```dockerfile
USER <username>
```

### WORKDIR

| Property | Value |
|----------|-------|
| Status   | Optional |
| Default  | `/` |

Sets the working directory for subsequent instructions. Creates the directory if it does not exist.

#### Example

```dockerfile
WORKDIR <path>
```

### RUN

| Property | Value |
|----------|-------|
| Status   | Optional |
| Multiple | Yes |

Executes a command inside the build environment. Each RUN produces a new layer (filesystem diff).

The execution environment depends on the build target: bootable builds (bare metal / VM) run the command in a micro-VM booted from the current layer state, container builds run it in a sealed container assembled from the same layers. The DSL surface is identical either way — only the underlying runner differs.

Supports both shell form and exec form, plus `--mount=type=secret` for sensitive build inputs (see [Build Secrets](#build-secrets)).

#### Example

```dockerfile
RUN <command>
RUN ["<command>", "<arg>"]
RUN --mount=type=secret,id=<id>,target=<path> <command>
```

### ADD

| Property | Value |
|----------|-------|
| Status   | Optional |
| Multiple | Yes |

Single source-to-destination copy primitive. Source may be:

- a local path (file or directory in the build context),
- an HTTP/HTTPS URL — the resource is fetched and, if it's a recognised archive (`.tar`, `.tar.gz`, `.tar.xz`, `.zip`), extracted to the destination,
- a stage-relative path when paired with `--from=<stage>` (see [Multi-Stage Builds](#multi-stage-builds)).

Trailing `/` on the destination forces directory semantics — `ADD foo /target/` always treats `/target` as a directory. Relative destinations are resolved against the current `WORKDIR`.

#### Example

```dockerfile
ADD <source> <destination>
ADD --from=<stage> <source> <destination>
```

### ENTRYPOINT

| Property | Value |
|----------|-------|
| Status   | Required in bootable builds; optional in container (inherits from FROM otherwise) |
| Values   | `systemd` \| `openrc` \| `<path>` \| `["<path>", "<arg>", …]` \| `none` |
| Default  | Inherited from FROM in container builds; must be explicit in bootable builds |

Defines PID 1 for the artifact. The value is interpreted polymorphically:

- `systemd` — full systemd init. Typical for bootable targets; the builder generates a systemd-shaped initramfs at L3 automatically.
- `openrc` — OpenRC init (Alpine and similar). The builder generates an openrc-shaped initramfs at L3 automatically.
- `<path>` (shell form) or `["<path>", "<arg>", …]` (exec form) — direct binary execution as PID 1. In bootable builds, this is the **appliance** shape: the kernel boots straight into the binary via `init=<path>`, no init system and no initramfs (it remains a normal Linux kernel running a single process — not a library-OS unikernel). In container builds, the value is written to the image config's `ENTRYPOINT` field and runs under the consuming runtime's process model.
- `none` — no init declared. Container target only; the consuming runtime supplies PID 1.

The leading `/` (or the JSON-array exec form) disambiguates binary paths from the `systemd` / `openrc` / `none` keywords — bare strings without a leading `/` are reserved for the keyword values.

#### Example

VM with systemd:

```dockerfile
ENTRYPOINT systemd
```

Appliance — binary boots as PID 1 (no init system):

```dockerfile
ENTRYPOINT /myapp
```

Container with explicit command:

```dockerfile
ENTRYPOINT ["/usr/sbin/nginx", "-g", "daemon off;"]
```

Container with runtime-supplied init:

```dockerfile
ENTRYPOINT none
```

### EXPOSE

| Property | Value |
|----------|-------|
| Status   | Optional |
| Multiple | Yes |
| Default  | Block all |

Emits actual nftables firewall rules in the image. EXPOSE has enforcement semantics, not metadata-only intent — a port that isn't EXPOSEd is not reachable.

Default policy is **block all** — only explicitly exposed ports are reachable.

#### Example

```dockerfile
EXPOSE <port>/<protocol>
```

### ENABLE / DISABLE

| Property | Value |
|----------|-------|
| Status   | Optional |
| Multiple | Yes |

Manages init system service units. Works with both systemd and OpenRC depending on the ENTRYPOINT selection.

#### Example

```dockerfile
ENABLE <service>
DISABLE <service>
```

### HOSTNAME

| Property | Value |
|----------|-------|
| Status   | Optional |

Sets the system hostname in the image.

#### Example

```dockerfile
HOSTNAME <hostname>
```

### LOCALE

| Property | Value |
|----------|-------|
| Status   | Optional |
| Default  | `en_US.UTF-8` |

Configures the system locale.

#### Example

```dockerfile
LOCALE <locale>
```

### TIMEZONE

| Property | Value |
|----------|-------|
| Status   | Optional |
| Default  | `UTC` |

Sets the system timezone.

#### Example

```dockerfile
TIMEZONE <timezone>
```

---

*Spec version 0.4.0 (draft). The reference implementation lives in the same repository as this document; spec changes and the implementation that matches them ship together. Directives, defaults, and semantics are still subject to revision until v1.0.*

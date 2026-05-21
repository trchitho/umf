# Specification

The normative reference for UMF directive behavior, build order, and artifact resolution.

For the project pitch, design rationale, and target matrix, see [Overview](index.md). For end-to-end workflows (building a kernel, rootfs, composing a VM), see [Examples](examples.md).

---

## Build Order

The build pipeline processes directives in a strict dependency order. Each major phase produces one or more OCI layers. For VM, bootc, and unikernel targets, the kernel binaries come from the artifact referenced by `FROM` — there is no separate `KERNEL` directive.

```
FIRMWARE (L0) → BOOTLOADER (L0) → ROOTFS (L1) → kernel install from FROM (L2) → initramfs (L3, init-system builds only) → RUN/ADD/... (L4+)
```

- **L0** — Boot partition: FIRMWARE creates the partition layout (GPT/ESP), BOOTLOADER installs into it. Single layer.
- **L1** — Root filesystem: distro-specific base rootfs unpacked onto the root partition.
- **L2** — Kernel: the `FROM` artifact (a kernel OCI image) is pulled and its `boot/vmlinuz-*` and `lib/modules/*` payload is installed onto L1.
- **L3** — Initramfs: generated implicitly from L2's modules and L1's filesystem context when `ENTRYPOINT` is an init system (`systemd` or `openrc`). Skipped when `ENTRYPOINT` is a binary path (unikernel shape) — the kernel jumps straight to the binary, no initramfs needed. There is no separate INITRD directive; the builder picks the generator (dracut, mkinitramfs, mkinitfs, …) based on `ENTRYPOINT` and ROOTFS.
- **L4+** — User-space layers: RUN, ADD, ENV, etc. Standard layer stacking with caching semantics identical to Docker.

Container targets skip L0–L3 entirely: `FROM <image>` (or `FROM scratch`) supplies the starting filesystem, then user-space layers stack on top — Docker semantics.

## Artifact Resolution

Every reference to an OCI artifact — `FROM`, `BOOTLOADER`, `ROOTFS` — follows the same resolution chain:

```
Registry lookup → Local cache → Build from source
```

This means any UMF file can bootstrap on a fully air-gapped, single-node setup — you pay the build-time penalty once, then artifacts are cached locally. Stand up a local registry and other nodes pull from it. Federate registries across sites for a full supply chain. Entry at any point in the chain works.

## L0 Introspection

Every UMF artifact self-describes its target type via the `org.imagilux.umf.type` label set at build time. When a downstream build's `FROM` resolves to an OCI artifact, the builder reads that label — and, when absent, infers from manifest structure (presence of boot-chain layers, ENTRYPOINT value) — to determine the legal directive set and the RUN execution environment.

`FROM` is polymorphic: the artifact it references is either a base image (for container builds) or a kernel artifact (for bootable builds). The companion directives — most importantly the presence or absence of `FIRMWARE` — select which interpretation applies, and the builder cross-checks the FROM artifact's label to confirm. Mismatches are rejected at build start.

The rule is single-sourced from the FROM type plus the companion directive context, rather than per-directive exclusion tables:

- **`FROM scratch`** — blank starting point. Valid only for container builds; combining `FROM scratch` with `FIRMWARE` is rejected (a VM target has no kernel source). User-space layers (RUN, ADD, ENV, …) stack on top to construct the artifact from nothing.
- **`FROM` resolves to a container-shaped artifact** (no boot chain — `org.imagilux.umf.type=container` or label absent) — valid for container builds. RUN executes in a container. User-space directives layer on top. `FIRMWARE` is not permitted in this context.
- **`FROM` resolves to a kernel artifact** (`org.imagilux.umf.type=kernel`) — valid only when `FIRMWARE` is also present. The kernel binaries (`boot/vmlinuz-*` and `lib/modules/*`) from the artifact are installed at L2; see [Build Order](#build-order). Without `FIRMWARE`, the builder rejects — a kernel artifact is not a usable base image for container work.
- **`FROM` resolves to a VM/bootc artifact** — not a valid `FROM` by itself; bootable artifacts are outputs, not starting points. The builder rejects with a clear error.

Kernel and rootfs publishing are themselves ordinary container builds. A kernel build `FROM`s either `scratch` (and fetches, compiles, and installs the kernel through RUN steps) or a pre-built kernel-build-env (and runs a build script over the supplied `.config`). Either way, it writes `boot/vmlinuz-<release>` and `lib/modules/<release>/` to its filesystem and labels itself `org.imagilux.umf.type=kernel`. The output is a regular OCI image — what makes it a "kernel artifact" is the label plus the file layout, not a special build mode. Downstream VM builds reference it via `FROM` exactly like any other OCI image. The same shape applies to rootfs and bootloader publishing.

This is what makes UMF recursive. A kernel build `FROM`s a container-shaped kernel-build-env. That env was itself built `FROM debian:bookworm`, also container-shaped. Walking the chain requires no special cases — the same introspection rule applies at every level.

---

## Directives Reference

### FROM

| Property  | Value |
|-----------|-------|
| Status    | Required (defaults to `scratch` for container builds; must be explicit for VM, bootc, and unikernel) |
| Values    | `image_name:release` \| `scratch` |
| Default   | `scratch` (container builds only) |
| Multiple  | One per stage (multi-stage builds use `FROM ... AS <name>`) |
| Semantics | Polymorphic — see [L0 Introspection](#l0-introspection) |

References the starting OCI artifact for the build. What `FROM` denotes depends on the companion directives:

- **Container build** (no `FIRMWARE`): `FROM` is the base image. `scratch` means no base — user-space layers stack on top of an empty filesystem.
- **VM build** (`FIRMWARE` present): `FROM` must resolve to a kernel artifact (`org.imagilux.umf.type=kernel`). The builder installs `boot/vmlinuz-*` and `lib/modules/*` from the resolved artifact onto L1 as part of the L2 kernel install phase.

Mismatches are rejected at build start: `FROM scratch` with `FIRMWARE` set (no kernel source), `FROM <kernel-artifact>` without `FIRMWARE` (kernel binaries are not a usable base image), or `FROM <VM-artifact>` (bootable artifacts are outputs, not starting points).

#### Example

Container build:

```dockerfile
FROM ubuntu:24.04
```

```dockerfile
FROM scratch
```

VM build:

```dockerfile
FROM imagilux/kernel-linux:7.0
FIRMWARE uefi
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

### FIRMWARE

| Property | Value |
|----------|-------|
| Status   | Required for VM target; not permitted otherwise |
| Values   | `uefi` \| `uefi-secure` |
| Default  | `uefi` (when only the keyword is present, no value) |

Presence of `FIRMWARE` is the marker for VM intent: when set, `FROM` must resolve to a kernel artifact and the rest of the boot chain (BOOTLOADER, ROOTFS) is unlocked. Absent, the build is a container target.

`FIRMWARE` creates L0 (the boot partition) according to the chosen value. UMF is UEFI-only; BIOS / MBR is not supported.

Partition layout:

- Format: GPT
- Flags: ESP, BOOT
- Filesystem: FAT32
- Size: 500MB

#### Example

```dockerfile
FIRMWARE uefi
```

### BOOTLOADER

| Property | Value |
|----------|-------|
| Status   | Optional |
| Values   | `grub` \| `systemd-boot` \| `none` |
| Default  | `systemd-boot` |

Installs the chosen bootloader onto the L0 boot partition.

#### Example

```dockerfile
BOOTLOADER systemd-boot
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

In VM mode, the build environment is a micro-VM booted from the current layer state. In container-target mode, behaves identically to Docker's RUN.

Supports both shell form and exec form (shown below).

#### Example

```dockerfile
RUN <command>
RUN ["<command>", "<arg>"]
```

### ADD

| Property | Value |
|----------|-------|
| Status   | Optional |
| Multiple | Yes |

Copies files and directories from the build context into the image. Merges Docker's COPY and ADD into a single directive. Supports local paths, URLs, and archive auto-extraction.

#### Example

```dockerfile
ADD <source> <destination>
```

### ENTRYPOINT

| Property | Value |
|----------|-------|
| Status   | Required in VM and unikernel builds; optional in container (inherits from FROM otherwise) |
| Values   | `systemd` \| `openrc` \| `<path>` \| `["<path>", "<arg>", …]` \| `none` |
| Default  | Inherited from FROM in container builds; must be explicit in bootable builds |

Defines PID 1 for the artifact. The value is interpreted polymorphically:

- `systemd` — full systemd init. Typical for VM and bootc targets; the builder generates a systemd-shaped initramfs at L3 automatically.
- `openrc` — OpenRC init (Alpine and similar). The builder generates an openrc-shaped initramfs at L3 automatically.
- `<path>` (shell form) or `["<path>", "<arg>", …]` (exec form) — direct binary execution as PID 1. In VM builds (FIRMWARE present), this is the unikernel shape: the kernel boots and jumps straight to the binary; no initramfs is generated. In container builds, behaves identically to Docker's ENTRYPOINT.
- `none` — no init declared. Container target only; the runtime supplies PID 1.

The leading `/` (or the JSON-array exec form) disambiguates binary paths from the `systemd` / `openrc` / `none` keywords — bare strings without a leading `/` are reserved for the keyword values.

#### Example

VM with systemd:

```dockerfile
ENTRYPOINT systemd
```

Unikernel (binary boots as PID 1):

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

Creates actual nftables firewall rules in the image. Unlike Docker's EXPOSE (which is purely metadata), UMF's EXPOSE has enforcement semantics.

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

*This document captures the current state of the UMF design as of initial brainstorming. Directives, defaults, and semantics are subject to revision.*

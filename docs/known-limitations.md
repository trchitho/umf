# Known limitations

The paths the reference implementation (`umf` **v3.0.0-rc.2**) does not yet support, and the cases where the [Specification](specification.md) describes something the implementation currently rejects. Each entry is a real, reachable error (not a hypothetical), so you can recognise it and reach for the documented workaround. The DSL is pre-1.0; see [Stability & versioning](specification.md#stability-versioning).

For the failure messages and fixes, see [Troubleshooting](troubleshooting.md). For host setup, [Prerequisites](prerequisites.md).

## Where the spec advertises more than the implementation accepts

A few of these are gaps between the **normative spec** (which describes the intended DSL) and the **current binary**. They are called out inline below with a *Spec vs. impl* note. The spec is aspirational where marked; the binary is canonical for what runs today.

## Build inputs

### `FROM scratch` on a container build

The container engine cannot yet build from an empty base. `FROM scratch` errors with *FROM scratch is not supported yet*.

- **Spec vs. impl.** The [Specification](specification.md#from) lists `scratch` as a valid container starting point (and the multi-stage example ends on `FROM scratch`). The engine does not implement it yet.
- **Workaround.** Start from a minimal base image (`FROM alpine:3.21`, `FROM debian:bookworm`).

### `ADD <oci-ref>` on a container build

A bare `ADD <oci-ref> /` (an external OCI image as a source) lays down a base userland only in a **bootable** build. On a container build it errors with *ADD … (an OCI image source) is not yet supported on the container target*.

- **Workaround.** Use `FROM <image>` for the base, or `ADD --from=<stage> <src> <dst>` to copy from an earlier build stage.

### `ADD <url>` (remote blob)

`http://` / `https://` ADD sources are not wired: *ADD with a URL source is not yet supported*. The spec's [ADD](specification.md#add) directive documents URL fetch + archive extraction as the intended behavior; the engine rejects it today.

- **Workaround.** Pre-fetch the resource into the build context with a separate tool and `ADD` it as a local path.

### Multi-stage on a bootable build

The bootable (disk) path is single-stage only. A bootable recipe with more than one stage errors with *MultiStageNotSupported*; within the one stage, only `ADD <oci-ref> <dst>` is wired (local-path, URL, and `--from=<stage>` ADD forms are rejected: *only `ADD <oci-ref> <dst>` … is wired into the bootable target*), and `SHELL` / `USER` / `WORKDIR` are not yet wired into the bootable target. Multi-stage works normally for **container** builds.

## Disk projection (`umf compile`)

### ext4 / erofs root partition at compile

`umf compile` writes a **squashfs** root partition only. An image whose boot manifest sets `org.imagilux.umf.rootfs.fs=ext4` or `=erofs` is rejected: *ext4 / erofs are not implemented; rebuild with the default squashfs rootfs*.

- **Spec vs. impl.** The [boot-manifest labels](specification.md#boot-manifest-labels) table lists `squashfs` / `erofs` / `ext4` as the `rootfs.fs` value set; only `squashfs` is implemented by the projector.

### `grub` flavor

`org.imagilux.umf.flavor` accepts `systemd-boot` (classic) and `uki`. `grub` is **reserved**: `umf compile` rejects it (*`grub` is reserved*). An absent flavor defaults to `systemd-boot` with a warning; an unrecognised value is an error. Classic-flavor projection reads the bootloader `.efi` from inside the image rootfs (no host fallback), so a classic image shipping no bootloader is an error: switch to `flavor=uki` or install systemd-boot into the userland.

### Real-kernel boot validation

Real-kernel boot is validated end to end under **QEMU/KVM**: a CI boot-smoke test ([#271](https://github.com/imagilux/umf/issues/271)) builds a minimal kernel + busybox image, `umf compile`s it to a GPT/ESP/squashfs UKI disk, and boots it to a userspace marker on the serial console. Bare-metal-specific hardware is not separately tested in CI; the projected UEFI disk is byte-identical whether it boots under a VMM or on hardware, so the QEMU/KVM validation exercises the same boot contract.

## VM runtime (`umf run`)

### Cloud Hypervisor: port-forward and direct-kernel boot

The `--vmm=ch` (Cloud Hypervisor) backend is narrower than the default QEMU backend:

- **No host port-forwarding.** `-p/--port-forward` with `--vmm=ch` errors: *port forwarding is not supported on the cloud-hypervisor backend yet; re-run with `--vmm qemu`*. QEMU's user-mode networking handles port-forwards.
- **Firmware is mandatory; no direct-kernel boot.** Cloud Hypervisor cannot boot a raw disk without a firmware payload, so `--vmm=ch` requires `--firmware PATH` (it does not auto-discover OVMF the way QEMU does). Direct-kernel boot is not implemented for this backend.

Use `--vmm=qemu` (the default) when you need port-forwards or auto-discovered firmware.

## Cross-architecture

`--platform=<os>/<arch>` selects the architecture for **component resolution** (base images, kernels) and for the bootable preflight (`qemu-system-<arch>` detection). Cross-arch **container `RUN` execution** (via `binfmt_misc` + qemu-user-static, as the spec's [Cross-Architecture Builds](specification.md#cross-architecture-builds) describes) is a follow-up: a `--platform` that differs from the host arch resolves the right images but does not yet emulate foreign-arch `RUN` steps. Same-arch builds are unaffected.

## Registry auth

### `credsStore` / `credHelpers` registry auth

UMF does not yet shell out to Docker credential helpers. If `~/.docker/config.json` delegates to a `credsStore` or a per-registry `credHelpers` entry, UMF logs *credsStore not yet supported; falling back* (or *credential helper not yet supported; falling back*) and continues without those credentials.

Supported credential channels: `--username` + `--password-stdin`, the `UMF_REGISTRY_USERNAME` / `UMF_REGISTRY_PASSWORD` environment variables, or an **inline** base64 `auth` entry in `~/.docker/config.json`.

## OCI layer encoding

`umf build` **emits** image layers as gzip-compressed tar (`application/vnd.oci.image.layer.v1.tar+gzip`). The `umf-oci` library also has a zstd emission path (`application/vnd.oci.image.layer.v1.tar+zstd`, [#285](https://github.com/imagilux/umf/issues/285)), but the CLI does not expose a compression choice yet — every layer the CLI emits today is gzip. On the **read** side UMF transparently applies gzip-, zstd-, and uncompressed-tar layers; the build-staging unpacker is narrower and accepts gzip or plain tar only (a zstd/xz/bzip2-compressed staging archive is rejected: *staging unpacks gzip or plain tar only*). Layers UMF produces interoperate with any OCI registry and with `docker` / `podman` / `skopeo`, which all accept gzip.

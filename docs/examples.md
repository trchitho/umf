# Examples

End-to-end workflows showing how UMF builds compose. Each component (kernel, rootfs, bootloader) is itself an OCI artifact produced by a UMF build, so the same DSL and the same `registry → cache → source build` resolution chain apply at every level.

The workflows below follow that progression: build the components, then assemble them into final artifacts for each target.

---

## Component artifacts

### Building a base kernel

A kernel is the output of an ordinary container build that writes the compiled `vmlinuz` and modules to its filesystem and labels itself as a kernel artifact. There is no special build mode — the build runs on a container runtime, same as any container build. Downstream VM builds consume the result via `FROM`, the same way they would any other OCI image.

The standard shape sits on top of a published `kernel-build-env` that supplies the toolchain:

```dockerfile
# kernel-linux-7.0.umf
FROM imagilux/kernel-build-env:1.0
ADD ./config/default /.config
RUN /usr/local/bin/build-linux 7.0

LABEL org.imagilux.umf.type=kernel
LABEL org.imagilux.umf.kernel.release=7.0
LABEL org.imagilux.umf.kernel.config=default
```

`FROM imagilux/kernel-build-env:1.0` is a container-shaped UMF artifact carrying gcc/make and the kernel's required libs — a normal OCI image, resolved through the same `registry → cache → source` chain as everything else. `ADD ./config/default /.config` drops the kernel `.config` at the build's source-tree root for the script to pick up. `RUN /usr/local/bin/build-linux 7.0` fetches sources at the requested release, compiles, and writes `boot/vmlinuz-7.0` plus `lib/modules/7.0/` into the image.

The `org.imagilux.umf.type=kernel` label is what makes the result a kernel artifact — downstream VM builds use it to validate `FROM` (see [L0 Introspection](specification.md#l0-introspection)).

Operators who don't want to trust a pre-published build env can `FROM scratch` instead and inline every step (toolchain ADD, source fetch, compile, install) — the build is still an ordinary container build, just longer. Both shapes produce the same kernel artifact.

Build and publish:

```bash
umf build -t registry.example.com/kernels/linux:7.0 .
umf push registry.example.com/kernels/linux:7.0
```

Downstream VM builds reference the result via `FROM registry.example.com/kernels/linux:7.0`.

### Building a kernel-build-env

The build env that the kernel build `FROM`s is itself a UMF artifact — no hidden builder magic, no implicit toolchain injection. It's a container target (filesystem + tools, no boot chain), built and published like any other component:

```dockerfile
# kernel-build-env-1.0.umf
FROM debian:bookworm

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      bc bison cpio flex gcc kmod libelf-dev libssl-dev make perl rsync zstd && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

LABEL org.imagilux.umf.type=kernel-build-env
LABEL org.imagilux.umf.kernel-build-env.version=1.0
LABEL org.imagilux.umf.kernel-build-env.toolchain=gcc
```

Publish:

```bash
umf build -t registry.example.com/kernel-build-env:1.0 .
umf push registry.example.com/kernel-build-env:1.0
```

Variants are just different artifacts: swap `gcc` for `clang lld llvm`, retag as `:1.0-llvm`, set `kernel-build-env.toolchain=llvm`, and a downstream kernel build `FROM`s `myorg/kernel-build-env:1.0-llvm` to compile a clang-built kernel. Custom patches, Rust-in-kernel, vendor toolchains — same shape, no new directives required.

### Building a curated rootfs

The same pattern produces a reusable rootfs — typically an org's hardened or pre-provisioned baseline. Layer your customisation on top of a vanilla distribution rootfs, then publish under your org's namespace.

```dockerfile
# myorg-base-1.0.umf
FROM scratch
ROOTFS debian:bookworm

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      ca-certificates curl jq systemd-resolved && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

ADD ./certs/myorg-ca.crt /usr/local/share/ca-certificates/myorg-ca.crt
RUN update-ca-certificates

LABEL org.imagilux.umf.type=rootfs
LABEL org.imagilux.umf.rootfs.org=myorg
LABEL org.imagilux.umf.rootfs.version=1.0
```

Publish under your org's rootfs namespace:

```bash
umf build -t registry.example.com/rootfs/myorg-base:1.0 .
umf push registry.example.com/rootfs/myorg-base:1.0
```

Downstream builds reference it as a normal ROOTFS:

```dockerfile
ROOTFS myorg-base:1.0
```

### Building a bootloader

Bootloaders follow the same shape: a UMF build whose output is the bootloader binary + assets, published under your registry. Downstream builds reference it via `BOOTLOADER <name>`. Use this when you need a signed or pinned bootloader (Secure Boot, fleet-locked GRUB config) instead of the upstream-tracking default.

```dockerfile
# myorg-grub-2.12.umf
FROM scratch
ROOTFS debian:bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
      grub-efi-amd64-bin grub-pc-bin grub2-common && \
    apt-get clean && rm -rf /var/lib/apt/lists/*
ADD ./grub.cfg /etc/default/grub
RUN grub-mkconfig -o /boot/grub/grub.cfg

LABEL org.imagilux.umf.type=bootloader
LABEL org.imagilux.umf.bootloader.flavor=grub
LABEL org.imagilux.umf.bootloader.version=2.12
```

This is a container build that writes GRUB binaries and config into its filesystem, then labels itself a bootloader artifact. Downstream VM builds reference it via `BOOTLOADER <ref>` — the `BOOTLOADER` directive in *those* builds installs the binaries into the L0 boot partition.

The choice of `ROOTFS debian:bookworm` here isn't preferential — it just happens to ship `grub-mkconfig`. The same build with `ROOTFS fedora:42 / RUN dnf install -y grub2 / grub2-mkconfig` would publish an equally-valid GRUB artifact. UMF doesn't favour any distro; every ROOTFS value is just a slug the resolver looks up.

---

## Composing artifacts

### Full VM image from custom components

Once your kernel and rootfs are published, a downstream VM build composes them by reference. `FROM` and `ROOTFS` resolution both hit the registry — no source rebuild, no upstream pull.

```dockerfile
FROM registry.example.com/kernels/linux:7.0
FIRMWARE uefi
BOOTLOADER systemd-boot
ROOTFS myorg-base:1.0
ENTRYPOINT systemd

LABEL org.imagilux.umf.author="Gaël THEROND / Imagilux"
LABEL org.imagilux.umf.name="webserver"

RUN apt-get update && apt-get install -y nginx
ADD nginx.conf /etc/nginx/nginx.conf
EXPOSE 80/tcp
EXPOSE 443/tcp
ENABLE nginx.service

HOSTNAME webserver
TIMEZONE Europe/Paris
```

`FROM` + `FIRMWARE uefi` is what marks this as a VM build: FROM resolves to a kernel artifact and the boot chain (BOOTLOADER, ROOTFS) is unlocked. `ENTRYPOINT systemd` selects the init system; the builder generates the appropriate initramfs implicitly at L3 — no separate INITRD directive. This is the payoff of OCI-native distribution: the heavy artifacts (kernel, rootfs) are built once per release and pulled by every downstream build.

---

## Target variations

The same component artifacts compose into different targets by varying the boot chain and ENTRYPOINT.

### Unikernel payload

A binary-path ENTRYPOINT runs the executable directly as PID 1 — no init system, no userland, no initramfs. Pair with `ROOTFS none` for the minimal unikernel shape; `FROM` still references the kernel artifact.

```dockerfile
FROM registry.example.com/kernels/linux:7.0
FIRMWARE uefi
BOOTLOADER none
ROOTFS none
ENTRYPOINT /myapp

ADD myapp /myapp
```

### Container (degenerate case)

Drop the boot chain entirely — no firmware, no bootloader. The result is an ordinary OCI container image; either supply an explicit ENTRYPOINT path or set `ENTRYPOINT none` to let the runtime provide PID 1.

```dockerfile
FROM scratch
ROOTFS alpine:3.21
ENTRYPOINT ["/usr/sbin/nginx", "-g", "daemon off;"]

RUN apk add --no-cache nginx
ADD nginx.conf /etc/nginx/nginx.conf
EXPOSE 80/tcp
```

---

For the full directive reference and resolution rules these workflows depend on, see the [Specification](specification.md).

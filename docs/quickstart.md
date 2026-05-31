# Quickstart

Zero to a built-and-running artifact. This page is about the `umf` reference implementation (**v2.7.0**); for the DSL it builds, see the [Specification](specification.md).

## Install

UMF is a single Rust binary. Build it from the workspace:

```bash
git clone https://github.com/imagilux/umf
cd umf
cargo build --release                                # → target/release/umf
install -m755 target/release/umf ~/.local/bin/umf    # or anywhere on $PATH
```

Edition 2024, stable toolchain (pinned in `rust-toolchain.toml`, auto-installed by rustup on first build).

One system build dependency: the **libseccomp** library and headers. The build engine links `libcontainer` with its `libseccomp` feature so that every container `RUN` step gets the default seccomp syscall filter. Install the dev package before building, for example `sudo apt-get install -y libseccomp-dev` on Debian/Ubuntu, or `sudo dnf install -y libseccomp-devel` on Fedora.

## Check your host

`umf doctor` reports which host runtimes UMF can use. The container target needs nothing external — the build/run engine is linked in:

```console
$ umf doctor
Detected runtimes on this host:
  qemu-system-x86_64: /usr/bin/qemu-system-x86_64
  /dev/kvm: accessible
  container runtime: linked-in (umf-engine + libcontainer) — always available; powers both `umf build` and `umf run` without any external container CLI
  seccomp: default profile active (deny-by-default, N syscalls allowed) on RUN steps

Container RUN-step network egress (NAT out through the host):
  nft: /usr/sbin/nft
  net.ipv4.ip_forward: enabled
  FORWARD policy: unknown — re-run as root (`sudo umf doctor`) to inspect the nftables ruleset
```

Pass a recipe — or a directory holding a `Containerfile`/`Dockerfile` — to scope the check to one build: `umf doctor .`. For the full host checklist and fixes when one of these reads MISSING, see [Prerequisites](prerequisites.md) and [Troubleshooting](troubleshooting.md).

## Build a container

Write a recipe — UMF reuses Dockerfile-familiar syntax. A `FROM` that resolves to a base image (not a kernel) makes this a [container target](compatibility.md#container):

```dockerfile
# Containerfile
FROM alpine:3.21
RUN apk add --no-cache nginx
ADD nginx.conf /etc/nginx/nginx.conf
EXPOSE 80/tcp
ENTRYPOINT ["/usr/sbin/nginx", "-g", "daemon off;"]
```

```bash
umf build --tag local/hello:1.0 .
```

`umf build .` discovers a `Containerfile` (then `Dockerfile`) in the given directory, Docker-style, and uses that directory as the build context. Pass an explicit recipe file of any name, or point `-f`/`--file` at one anywhere — the `.umf` extension is a convention, not a requirement.

The build runs entirely **in-process** — `libcontainer` + overlayfs, no `docker build`, no host container daemon. RUN steps execute in a sealed container assembled from the layers; each directive that writes to the filesystem becomes one content-addressed layer, and re-runs reuse cached layers whose input hash is unchanged.

## Run it

```bash
umf run local/hello:1.0
umf run -i local/hello:1.0 /bin/sh          # interactive shell (allocates a PTY)
umf run local/hello:1.0 -- nginx -t         # override CMD after the ref
```

`umf run` detects the target from the image's `org.imagilux.umf.type` label and runs container artifacts through the same linked-in runtime — again, no external CLI.

## See what you built

```bash
umf images                  # cached refs: REF / TYPE / SIZE / DIGEST
umf inspect local/hello:1.0 # labels, runtime config, layers, history
umf ps                      # every build/run umf has launched (umf is daemonless)
```

## Share it

```bash
umf build --tag registry.example.com/hello:1.0 --push .   # build + push
umf push registry.example.com/hello:1.0                   # push an existing ref
umf pull debian:bookworm                                  # pre-warm a FROM base
```

Credentials resolve in order: `--username` + `--password-stdin`, then `UMF_REGISTRY_USERNAME` / `UMF_REGISTRY_PASSWORD`, then `~/.docker/config.json`. Add `--insecure-registry` for a plain-HTTP local `registry:2`.

## Build a bootable image

Point `FROM` at a kernel artifact (and add a userland with `ADD <oci-ref> /`) to switch to the [bootable target](compatibility.md#bootable). `build` still emits a **plain OCI image** — bootable is just additive metadata (an embedded kernel + a boot manifest). Boot packaging is chosen with a `LABEL org.imagilux.umf.flavor` (`systemd-boot` or `uki`). The bootable *disk* is a projection, produced on demand:

```bash
umf build --tag local/appliance:1.0 .            # → OCI image (type=bootable), pushable like any image
umf run local/appliance:1.0                       # auto-compile to a disk + boot under QEMU (auto-OVMF)
```

`umf run` compiles the image to a disk on first use (cached) and boots it through `umf-vmm` — QEMU via QMP, or Cloud Hypervisor with `--vmm=ch`. To get the disk as a file instead of booting it:

```bash
umf compile local/appliance:1.0 -o ./disk.raw    # project to a sparse raw disk
umf save local/appliance:1.0 --type=block -o ./disk.raw   # or extract one already compiled
```

See [Examples](examples.md) for composing the kernel + rootfs + bootloader artifacts a bootable build consumes.

## Next steps

- [Prerequisites](prerequisites.md) — host packages and permissions (qemu, nftables, KVM group, OVMF, libseccomp).
- [CLI Reference](cli.md) — every command and flag.
- [Specification](specification.md) — the normative directive reference.
- [Examples](examples.md) — kernels, curated rootfs, full VM composition, air-gapped operation.
- [Architecture](architecture.md) — how the reference implementation fits together.
- [Troubleshooting](troubleshooting.md) — common failures (RUN-step egress, rootless uid maps, missing OVMF).
- [Known limitations](known-limitations.md) — the not-yet-supported paths.

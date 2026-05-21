# Target Compatibility

UMF produces four kinds of artifact from a single DSL. The target is **inferred** from the combination of directives — never declared explicitly. The matrix below shows which directives apply to each target.

|              | VM                  | bootc               | unikernel           | container               |
|--------------|---------------------|---------------------|---------------------|-------------------------|
| FROM         | kernel artifact     | kernel artifact     | kernel artifact     | base image \| `scratch` |
| FIRMWARE     | ✓                   | -                   | ✓                   | -                       |
| BOOTLOADER   | ✓                   | -                   | -                   | -                       |
| ROOTFS       | ✓                   | ✓                   | -                   | ✓                       |
| ENTRYPOINT   | `systemd`/`openrc`  | `systemd`/`openrc`  | `<path>`            | `<path>` \| `none`      |

**Legend:** ✓ applies — `-` not applicable to this target — *value* fixed value required.

`FROM` is mandatory in every build but means different things per target: a kernel artifact (`org.imagilux.umf.type=kernel`) for bootable targets, a container base image (or `scratch`) for container builds. See [L0 Introspection](specification.md#l0-introspection) for the resolution and validation rules.

`ENTRYPOINT` is the target discriminator alongside `FIRMWARE`: a keyword (`systemd`, `openrc`) means an init-system build and the builder produces an initramfs implicitly; a binary path (`/myapp` or exec form) means direct execution as PID 1, no initramfs. There is no separate `INITRD` directive.

## Targets at a glance

### VM

Bootable disk image with a full boot chain — firmware, bootloader, kernel (sourced from `FROM`), rootfs, and init system. Suitable for hypervisors (qemu/KVM, VMware, Hyper-V) and bare-metal install.

Boot chain order: FIRMWARE → BOOTLOADER → ROOTFS → kernel install from FROM → initramfs (implicit, generated from the ENTRYPOINT init system). The init system is selected by ENTRYPOINT (typically `systemd`).

### bootc

Bootable container image — kernel (from `FROM`), rootfs, init system. Host firmware and bootloader are supplied by the platform (e.g. an existing OS partition you `bootc switch` into), so FIRMWARE and BOOTLOADER are absent. Initramfs is generated implicitly from the init-system ENTRYPOINT.

### unikernel

Single-binary payload that runs as PID 1 directly on the kernel — no userland, no init system, no initramfs. `FROM` must resolve to a kernel artifact and `ENTRYPOINT` must be the path to the binary (e.g. `/myapp`); ROOTFS is omitted.

### container

The degenerate case: no boot chain at all. Standard OCI container image with a rootfs; runtime supplies PID 1 (`ENTRYPOINT none`).

### Component artifacts

Component artifacts (kernel, kernel-build-env, rootfs, bootloader — anything published for downstream consumption rather than direct boot) sit structurally in the container column above: they are produced by ordinary container builds that write the appropriate payload to the filesystem and label themselves with the right `org.imagilux.umf.type`. They aren't intended to run directly; downstream builds consume them via `FROM` (kernels, kernel-build-envs, derivative bases) or via the corresponding component directive (ROOTFS, BOOTLOADER). See [L0 Introspection](specification.md#l0-introspection) for the rules that govern when each kind is a valid `FROM`.

---

For the directive semantics behind each row, see the [Specification](specification.md). For working configurations of each target, see [Examples](examples.md).

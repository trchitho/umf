# Target Compatibility

UMF produces a **container** artifact or a **bootable** artifact from a single DSL. The target is **inferred** from the combination of directives — never declared explicitly. There are three independent axes; the directives below span all of them.

## Axis 1 — `FIRMWARE`: where it runs

|              | container               | bare metal          | VM                  |
|--------------|-------------------------|---------------------|---------------------|
| `FIRMWARE`   | *absent*                | `none`              | `uefi` \| `uefi-secure` |
| `FROM`       | base image \| `scratch` | kernel artifact     | kernel artifact     |
| `ROOTFS`     | optional                | ✓                   | ✓                   |
| `BOOTLOADER` | -                       | classic \| `none`   | classic \| `none`   |
| `ENTRYPOINT` | `<path>` \| `none`      | init \| `<path>`    | init \| `<path>`    |

**Legend:** ✓ applies — `-` not applicable — *italic* fixed condition.

The **presence** of `FIRMWARE` marks a bootable build (and makes `FROM` a kernel artifact); its **value** picks the environment: `none` = bare metal (the hardware's firmware boots the artifact — you `dd`/provision it onto a disk), `uefi`/`uefi-secure` = VM (the VMM supplies firmware, e.g. OVMF). Absent ⇒ container, no boot chain.

## Axis 2 — `BOOTLOADER`: how the kernel is loaded (bootable only)

- `systemd-boot` / `grub` (**classic**) — a bootloader is installed on the ESP and loads the kernel + initramfs via a loader entry.
- `none` (**UKI**) — no bootloader; the kernel, initramfs, and command line are wrapped in a single `systemd-stub` `.efi` (a Unified Kernel Image) placed at the ESP fallback path, which the firmware boots directly. UMF assembles the UKI at build time.

Classic-vs-UKI is purely this directive's value — *not* a property of the kernel artifact. The same `FROM` kernel works either way.

## Axis 3 — `ENTRYPOINT`: what runs as PID 1 (bootable only)

- `systemd` / `openrc` (or absent ⇒ `systemd`) — init system; the builder generates an initramfs implicitly at L3.
- `<path>` (shell form) or `["<path>", …]` (exec form) — the binary runs directly as PID 1 via the kernel's `init=`; **no init system, no initramfs**. This is the "appliance" shape (a normal Linux kernel running one process — *not* a library-OS unikernel). There is no separate `INITRD` directive.

The leading `/` (or the exec-array form) disambiguates a binary path from the `systemd`/`openrc`/`none` keywords.

## Targets at a glance

### container
The degenerate case: no boot chain. Standard OCI image with a rootfs; the runtime supplies PID 1 (`ENTRYPOINT none`) or runs the image's `ENTRYPOINT`.

### bare metal (`FIRMWARE none`)
A bootable disk image whose firmware is provided by the target hardware. `FROM` is the kernel artifact; `ROOTFS` supplies the userland; `BOOTLOADER` picks classic-vs-UKI; `ENTRYPOINT` picks PID 1. Deployed by writing the image to a physical disk (`dd`, an installer, a cloud provisioner).

### VM (`FIRMWARE uefi`)
Same as bare metal, but the firmware is supplied by the hypervisor (OVMF). Suitable for qemu/KVM, Cloud Hypervisor, etc.

### Component artifacts
Component artifacts (kernel, kernel-build-env, rootfs, bootloader) are produced by ordinary container builds that write the appropriate payload and label themselves with the right `org.imagilux.umf.type`. They aren't booted directly; downstream builds consume them via `FROM` (kernel, kernel-build-env, base) or a component directive (`ROOTFS`, `BOOTLOADER`). The kernel artifact stays a thin component (`vmlinuz` + modules) — UKI assembly happens in the *consuming* build, not at the kernel layer. See [L0 Introspection](specification.md#l0-introspection).

---

For the directive semantics behind each axis, see the [Specification](specification.md). For working configurations, see [Examples](examples.md).

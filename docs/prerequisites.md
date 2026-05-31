# Prerequisites

What the host needs for each kind of UMF build, and how to satisfy it. `umf doctor` is the source of truth: it reports every item below and, given a recipe, scopes the verdict to that one build. Run it first; this page explains each line and how to fix a MISSING one.

```bash
umf doctor       # host-wide report
umf doctor .     # scope to the build in this directory
```

## Build-time (always linked in)

One dependency is needed to **build the `umf` binary itself**, and it is the only hard requirement for container builds:

| Item | Why | Debian / Ubuntu | Fedora |
|------|-----|------------------|--------|
| **libseccomp** (library + headers) | The container engine links `libcontainer` with its `libseccomp` feature, so every `RUN` step runs under the default deny-by-default seccomp filter. The dev package is needed at compile time. | `sudo apt-get install -y libseccomp-dev` | `sudo dnf install -y libseccomp-devel` |

Once built, **container builds and runs need nothing else external**: the build/run engine (youki's `libcontainer` + overlayfs) is linked into the binary. No `docker`, no `podman`, no daemon. `umf doctor` shows this as `container runtime: linked-in`.

The `seccomp:` line in `umf doctor` confirms the vendored default profile loaded. If it reads `UNAVAILABLE`, the binary's embedded profile is corrupt (rebuild from a clean checkout).

## Container RUN-step network egress

A `RUN` step that reaches the network (`apt-get`, `apk add`, `git clone`, `curl`) runs in its own network namespace and is NAT'd out through the host. `umf doctor` reports a **Container RUN-step network egress** section for this. A build whose `RUN` steps never touch the network needs none of it.

| Item | Why | Debian / Ubuntu | Fedora |
|------|-----|------------------|--------|
| **nftables** (`nft` on `PATH`) | UMF programs the host-side NAT masquerade rule with `nft`. Without it the rule cannot be installed and egress fails. | `sudo apt-get install -y nftables` | `sudo dnf install -y nftables` |
| **`net.ipv4.ip_forward`** | The host must forward the veth subnet's packets. UMF enables it per build, but a host that **forces it off** via sysctl will block egress. | `sudo sysctl -w net.ipv4.ip_forward=1` (persist in `/etc/sysctl.d/`) | same |
| **netfilter `FORWARD` policy** | A default-drop `FORWARD` chain silently blocks NAT'd egress, and UMF cannot override a host firewall policy. | allow the container subnet (default `10.69.0.0/16`) or the `umfv*` veths in your firewall | same |

`umf doctor` can only read the `FORWARD` policy as root: a plain run prints `FORWARD policy: unknown`, while `sudo umf doctor` resolves it to `accept` or `DROP`. See [Troubleshooting → apt/apk in a RUN step hangs or fails](troubleshooting.md#a-run-step-that-hits-the-network-aptapkcurl-hangs-or-fails) when egress misbehaves.

## Bootable builds and VM runs

A **bootable** build (`FROM` a kernel artifact) runs its `RUN` steps in a micro-VM, and `umf run` boots a bootable image under a VMM. These need host virtualization:

| Item | Why | Debian / Ubuntu | Fedora |
|------|-----|------------------|--------|
| **QEMU** (`qemu-system-<arch>`) | Default VMM backend for `umf run` and the per-`RUN` micro-VMs. `umf doctor` reports its path or `<none on PATH>`. | `sudo apt-get install -y qemu-system-x86` | `sudo dnf install -y qemu-system-x86` |
| **KVM** (`/dev/kvm`, group access) | Hardware acceleration. Without it QEMU falls back to TCG (much slower); the build still works. `umf doctor` reports `accessible`, `present, no permission`, or `absent`. | add your user to the `kvm` group: `sudo usermod -aG kvm $USER`, then re-login | same |
| **OVMF / EDK II firmware** | UMF is UEFI-only; booting a compiled disk needs an OVMF firmware blob. `umf run` auto-discovers it at the usual host paths (`/usr/share/OVMF/OVMF.fd`, `/usr/share/qemu/OVMF.fd`, `/usr/share/edk2/ovmf/OVMF.fd`, `/usr/share/edk2-ovmf/OVMF.fd`, `/usr/share/ovmf/OVMF.fd`), or pass `--firmware PATH`. | `sudo apt-get install -y ovmf` | `sudo dnf install -y edk2-ovmf` |

> **Real-kernel boot is validated under QEMU/KVM** ([#271](https://github.com/imagilux/umf/issues/271)): a CI boot-smoke test builds, compiles, and boots a minimal image to a userspace marker. Bare-metal-specific hardware is not separately tested; the projected UEFI disk is byte-identical either way. See [Known limitations](known-limitations.md).

The **Cloud Hypervisor** backend (`--vmm=ch`) is an alternative to QEMU. It needs an explicit firmware path (`--firmware`) and does not auto-discover OVMF; some `umf run` flags do not apply to it (see [Known limitations](known-limitations.md)).

## At a glance

| You want to… | You need |
|--------------|----------|
| Build the `umf` binary | `libseccomp-dev` |
| Build/run **containers** | nothing beyond the binary (egress packages only if `RUN` hits the network) |
| `RUN` steps that fetch packages | `nftables` + forwarding allowed |
| Build/run **bootable** images | QEMU, KVM group membership, OVMF |

When a build fails on one of these, [Troubleshooting](troubleshooting.md) has the specific remedy.

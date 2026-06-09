# Troubleshooting

Common failures and their fixes. Run `umf doctor` (or `umf doctor <recipe>`) first: it surfaces most of these as a host report before you hit them mid-build. For the full host checklist see [Prerequisites](prerequisites.md); for paths the implementation rejects by design see [Known limitations](known-limitations.md).

## A RUN step that hits the network (apt/apk/curl) hangs or fails

A `RUN` step that fetches packages runs in its own network namespace, NAT'd out through the host. When name resolution or outbound traffic fails inside that step, the cause is almost always the host egress path, not the recipe.

Check, in order:

1. **`nft` missing.** `umf doctor` prints `nft: <none on PATH>`. The masquerade rule can't be programmed without it. Install `nftables` (see [Prerequisites](prerequisites.md#container-run-step-network-egress)).
2. **`FORWARD` policy is DROP.** A default-drop netfilter `FORWARD` chain silently blocks the NAT'd packets, and UMF cannot override a host firewall policy. `sudo umf doctor` reports `FORWARD policy: DROP`. Allow the container subnet (default `10.69.0.0/16`) or the `umfv*` veth interfaces in your firewall:

    ```bash
    sudo nft add rule inet filter forward ip saddr 10.69.0.0/16 accept
    sudo nft add rule inet filter forward ip daddr 10.69.0.0/16 ct state established,related accept
    ```

    (Adapt to your firewall's table/chain names; the point is to stop the forward chain dropping the subnet.)
3. **`ip_forward` forced off.** `umf doctor` prints `net.ipv4.ip_forward: disabled`. UMF enables it per build, but a host that re-asserts `net.ipv4.ip_forward=0` via sysctl wins. Set and persist `net.ipv4.ip_forward=1`.

A plain `umf doctor` reports `FORWARD policy: unknown` because reading the ruleset needs root; re-run as `sudo umf doctor` to get the real verdict.

> Egress is **best-effort and torn down with the step**. A build whose `RUN` steps never reach the network is unaffected by all of the above.

## Rootless build fails on uid/gid mapping

Container `RUN` steps run **rootless by default**, with the user namespace's uid/gid map derived from the calling user's `/etc/subuid` and `/etc/subgid` allocations. If those are missing or too small, libcontainer cannot set up the mapping and the step fails before the command runs.

- Ensure your user has a subordinate-id range:

    ```bash
    grep "^$(id -un):" /etc/subuid /etc/subgid
    # if empty, allocate one (65536 ids is the usual default):
    sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 "$(id -un)"
    ```

- `newuidmap` / `newgidmap` must be installed and setuid (they ship in `uidmap` on Debian/Ubuntu, `shadow-utils` on Fedora).
- Running inside an outer container or a restrictive sandbox can block user-namespace creation entirely; run on the host, or grant the namespace capabilities the outer environment is withholding.

## `umf run` on a bootable image: no OVMF firmware found

```
error: no OVMF/UEFI firmware found at the usual host paths — install OVMF (e.g. the `ovmf`
package) or pass --firmware PATH to boot this image
```

UMF is UEFI-only and needs an OVMF/EDK II firmware blob to boot a compiled disk. `umf run` probes the well-known paths (`/usr/share/OVMF/OVMF.fd`, `/usr/share/qemu/OVMF.fd`, `/usr/share/edk2/ovmf/OVMF.fd`, `/usr/share/edk2-ovmf/OVMF.fd`, `/usr/share/ovmf/OVMF.fd`).

- Install the firmware: `sudo apt-get install -y ovmf` (Debian/Ubuntu) or `sudo dnf install -y edk2-ovmf` (Fedora).
- Or point at it explicitly: `umf run --firmware /path/to/OVMF.fd <ref>`.
- The **Cloud Hypervisor** backend never auto-discovers firmware: `--vmm=ch` **requires** `--firmware PATH` (it cannot boot a raw disk without a firmware payload).

## A `RUN` in a `FROM scratch` build fails with "no such file or directory"

`FROM scratch` starts from a genuinely empty filesystem, so the first `RUN` has no shell — or any binary — to execute, and fails at exec the same way docker's does. `ADD` the tooling first (a static busybox, your compiled binary) and a subsequent `RUN` sees it through the overlay; or keep scratch stages to `ADD` + metadata, the static-appliance shape they're made for.

## `ADD <image>` rejected on a container build

```
error: ADD <image> (an OCI image source) is not yet supported on the container target —
use a base image or `--from=<stage>`
```

A bare `ADD <oci-ref> /` lays down a base userland only in a **bootable** build. On a container build, get a base from `FROM <image>`, or copy files from an earlier stage with `ADD --from=<stage> <src> <dst>`. See [Known limitations](known-limitations.md#add-oci-ref-on-a-container-build).

## `ADD <url>` rejected

```
error: ADD with a URL source is not yet supported — use a local path
```

`http://` / `https://` sources are not wired yet. Pre-fetch the content with a separate tool into the build context and `ADD` it as a local path. See [Known limitations](known-limitations.md#add-url-remote-blob).

## Registry push/pull is anonymous although my credential helper has the login

UMF shells out to Docker credential helpers: a per-registry `credHelpers` entry, then the global `credsStore`, by executing `docker-credential-<name> get`. When the configured helper can't deliver, UMF degrades to anonymous with one warning:

```
credential helper returned no credentials; falling back to anonymous
```

Checklist:

- the `docker-credential-<name>` binary is on `PATH` for the user running `umf` (a helper that fails to spawn logs *credential helper failed to spawn*);
- the helper actually holds a login for that registry host (`echo <host> | docker-credential-<name> get`);
- a configured helper is **authoritative** for its host — UMF deliberately does not fall back to a stale inline `auths` entry when the helper fails, same as `docker login` semantics.

Full precedence: `--username`/`--password-stdin` → `UMF_REGISTRY_USERNAME`/`UMF_REGISTRY_PASSWORD` → per-registry `credHelpers` → global `credsStore` → inline base64 `auth` entry.

## A `FROM` / base-image pull fails with "unauthenticated pull rate limit"

```
error: ... You have reached your unauthenticated pull rate limit.
https://www.docker.com/increase-rate-limit
```

Docker Hub throttles **anonymous** pulls by client IP, so a first `umf build`
whose `FROM` (or `ADD --from`) resolves to a `docker.io` image can hit this on
an otherwise clean host. It is a registry policy, not a UMF fault: UMF resolved
the reference correctly and the registry refused the pull. Authenticate the
pull (a free Docker Hub account lifts the anonymous limit substantially):

```bash
printf '%s' "$DOCKERHUB_TOKEN" | umf build --username <you> --password-stdin \
  --tag local/hello:1.0 ./hello.umf
```

or export `UMF_REGISTRY_USERNAME` / `UMF_REGISTRY_PASSWORD`, or add an inline
`auth` entry for `https://index.docker.io/v1/` to `~/.docker/config.json`. A
pull-through mirror, or hosting the base on a registry without anonymous
throttling, avoids the limit entirely.

## `umf compile` rejects a non-squashfs rootfs

```
... squashfs ROOTFS partition (ext4 / erofs are not implemented); rebuild with
the default squashfs rootfs
```

The disk projector only writes a **squashfs** root partition today. If an image carries `org.imagilux.umf.rootfs.fs=ext4` (or `erofs`), `umf compile` rejects it; rebuild with the default squashfs rootfs. See [Known limitations](known-limitations.md#ext4-erofs-root-partition-at-compile).

## `umf compile` rejects the flavor

```
error: flavor `<x>` is not supported (expected `systemd-boot` or `uki`; `grub` is reserved)
```

`org.imagilux.umf.flavor` accepts `systemd-boot` (classic) or `uki`. `grub` is reserved and not yet implemented by the projector; an absent label defaults to `systemd-boot` with a warning. For the classic flavor the bootloader `.efi` is read from **inside** the image rootfs (`/usr/lib/systemd/boot/efi/<arch>.efi`); an image that ships no bootloader is an error, so switch to `flavor=uki` or install systemd-boot into the rootfs.

## Still stuck

`umf doctor` plus the relevant `umf <command> --help` is the authoritative, current picture of what the binary supports. If a path you need is listed under [Known limitations](known-limitations.md), it is a tracked gap rather than a misconfiguration.

# CLI Reference

Every `umf` subcommand in the **v1.1.0** reference implementation. This documents the tool; for the DSL it builds, see the [Specification](specification.md). `umf <command> --help` is always the authoritative, current flag list.

UMF is **daemonless** — no background service. Each invocation does its work in-process and records itself in a process registry (see [`umf ps`](#umf-ps)). The container build/run engine is **linked in** (youki's `libcontainer`); there is no `docker` / `podman` dependency on the host.

## Global flags

Available on every subcommand:

| Flag | Purpose |
|------|---------|
| `--layout-dir <PATH>` | Override the on-disk OCI layout. Default `$XDG_CACHE_HOME/umf/oci-layout` (`~/.cache/umf/oci-layout`). Used by build / run / images / push / pull / save / load / inspect / debug; `bench` uses it as the parent for its per-bench tempdir; `parse` and `doctor` ignore it. |
| `--trace-format <text\|json\|pretty>` | Trace/log shape. `text` (default), `json` (one object per span event — pipe to `jq` / Loki / Honeycomb), `pretty` (tree-shaped). |
| `--trace-output <stderr\|stdout\|PATH>` | Where traces go. Default `stderr`. |
| `--trace-level <trace\|debug\|info\|warn\|error>` | Level filter; sugar over `RUST_LOG` (which wins when set). |

## Recipe input

`build`, `parse`, `debug build`, and `bench` resolve the recipe Docker-style (`doctor` does too, for scoping):

| Form | Behaviour |
|------|-----------|
| `umf build <dir>` / `umf build` (no path) | Discover `Containerfile`, then `Dockerfile`, inside the directory (default `.`); that directory is the build context. |
| `umf build <file>` | Use that file as the recipe — any name; the `.umf` extension is a convention, not a requirement. Context is the file's directory. |
| `umf build -f <file> [dir]` | `-f` / `--file` points at a recipe of any name anywhere, bypassing discovery; the positional then names the build-context directory (mirrors `docker build -f`). |

## Authoring

### `umf parse`

`umf parse [--format table|json|debug] [-f <PATH>] [PATH]`

Parse a recipe and print the AST without building (recipe resolution as in [Recipe input](#recipe-input)). `table` (default) is a per-directive summary; `json` includes spans, for tooling/IDEs; `debug` is the raw Rust representation.

```bash
umf parse .
umf parse --format json . | jq '.directives[].kind'
```

### `umf build`

`umf build [OPTIONS] [-f <PATH>] [PATH]`

Build a recipe. The target is **inferred**: `FIRMWARE` present → VM target (sparse disk image); absent → container target (OCI image).

Container target:

| Flag | Purpose |
|------|---------|
| `-f` / `--file <PATH>` | Recipe of any name, anywhere — bypasses `Containerfile`/`Dockerfile` discovery; the positional then names the context dir. See [Recipe input](#recipe-input). |
| `--tag <REF>` | Reference the image is registered under. Required for container builds. |
| `--push` | Push to the registry implied by `--tag` after building. |
| `--insecure-registry` | Allow plain-HTTP push (local `registry:2`). |
| `--username <NAME>` / `--password-stdin` | Registry credentials (else env vars → `~/.docker/config.json`). |
| `--secret id=<id>,src=<path>` *or* `id=<id>,env=<NAME>` | BuildKit-style build secret, bind-mounted at `/run/secrets/<id>` for RUN steps that opt in via `RUN --mount=type=secret`. Never enters a layer. Repeatable. |
| `--platform <os/arch>` | VM-target preflight today (`qemu-system-<arch>` detection); cross-arch container builds are a follow-up. |
| `--metrics <text\|json\|none>` / `--metrics-output <PATH>` | Per-build summary — timings, layer count, total bytes. `text` to stderr (default), `json` for CI. |

VM target:

| Flag | Purpose |
|------|---------|
| `--disk-out <PATH>` | Output path for the sparse raw disk image. Required for VM builds. |
| `--disk-size <BYTES>` | Total disk size. Default 512 MiB. |
| `--esp-size <BYTES>` | EFI System Partition size. Default 500 MiB. |
| `--bootloader-ref <REF>` / `--bootloader-path <PATH>` | Bootloader artifact to pull, or an explicit `systemd-bootx64.efi`. |
| `--rootfs-ref <REF>` / `--rootfs-tarball <PATH>` | Rootfs artifact to pull, or an explicit tarball (air-gapped / tests). |
| `--staging-keep <PATH>` | Persist the unpacked staging tree after the build (debugging). |

```bash
umf build --tag local/app:1.0 .
umf build --tag reg.example.com/app:1.0 --push .
umf build --secret id=signkey,src=./key.pem --tag local/app:1.0 .
umf build -f recipes/web.umf --tag local/app:1.0 .   # explicit recipe of any name + context dir
umf build . --disk-out ./disk.raw --disk-size $((4 * 1024 * 1024 * 1024))
```

## Running

### `umf run`

`umf run [OPTIONS] <REFERENCE> [CMD]...`

Run a previously-built image. The target type is detected from the `org.imagilux.umf.type` label. Container artifacts run via the linked-in `libcontainer` runtime. Bootable artifacts boot through `umf-vmm` against a disk image (transitional flags below) — the same path serves every bootable shape (classic or UKI, init-system or single-binary PID 1). Bare-metal artifacts (`FIRMWARE none`) are written to hardware rather than run here.

Container:

| Flag | Purpose |
|------|---------|
| `-i, --interactive` | Allocate a PTY (like `podman run -i`). |
| `-e, --env <KEY=VAL>` | Set/override an env var (merged over the image's; CLI wins). Repeatable. |
| `--entrypoint <CMD>` | Override ENTRYPOINT (drops the image's CMD). |
| `[CMD]...` | Override CMD/args — everything after the ref or a literal `--`. |
| `--keep-bundle` | Keep the prepared OCI bundle for inspection; path printed on exit. |
| `--insecure-registry` / `--username` / `--password-stdin` | Pull-on-miss TLS / credentials. |

VM (transitional — boot a sparse disk until VM artifacts land in the layout):

| Flag | Purpose |
|------|---------|
| `--vmm <qemu\|ch>` | Backend: `qemu` (universal, mature) or `ch` (Cloud Hypervisor — Rust-native, faster boot, needs `--firmware`). |
| `--disk <PATH>` | Sparse raw disk image to boot. |
| `--firmware <PATH>` | OVMF / EDK II firmware override (required for `ch`). |
| `--memory <MIB>` / `--cpus <N>` | Guest RAM (default 1024) / vCPUs (default 2). |
| `-p, --port-forward <HOST:GUEST[/udp]>` | User-mode networking port forward. Repeatable. |
| `--graphic` | Graphical window instead of the default headless serial console. |

```bash
umf run local/app:1.0
umf run -i local/app:1.0 /bin/sh
umf run --vmm=qemu --disk ./disk.raw -p 8080:80 --memory 2048
```

## Image & layout management

### `umf images`

`umf images [--list] [--remove <REF>...] [--prune] [--format table|json]`

Manage the on-disk layout. With no flag (or `--list`) it lists cached refs (REF / TYPE / SIZE / DIGEST). `--remove` drops refs (blobs untouched unless `--prune` is also passed); `--prune` GCs blobs unreachable from any surviving manifest. (This replaces the old `rmi` subcommand — every `images` action operates on the same layout.)

```bash
umf images
umf images --remove local/app:1.0 --prune
umf images --format json | jq '.[].ref'
```

### `umf push` · `umf pull`

`umf push [OPTIONS] <REFERENCE>` — push an existing layout ref to its registry.
`umf pull [OPTIONS] <REFERENCE>` — pull a ref into the layout without building (pre-warm a `FROM` base for offline builds).

Both take `--insecure-registry`, `--username`, `--password-stdin`.

```bash
umf pull debian:bookworm
umf push reg.example.com/app:1.0
```

### `umf save` · `umf load`

`umf save -o <PATH> <REFERENCES>...` — export refs to an OCI Image Layout tarball.
`umf load -i <PATH> [--overwrite]` — import one back.

Round-trips with `skopeo copy oci-archive:` and `docker save` / `load`. Use `-` for stdout/stdin. The backbone of air-gapped transport (see [Examples → Air-gapped operation](examples.md#air-gapped-operation)). Without `--overwrite`, `load` errors fast on a colliding ref and leaves the layout untouched.

```bash
umf save -o ./bundle.tar debian:bookworm local/app:1.0
umf load -i ./bundle.tar --overwrite
```

## Introspection & operations

### `umf inspect`

`umf inspect [--format table|json] [--show-blobs] <REFERENCE>`

Show an artifact's UMF labels, runtime config, layer composition, and history — the full L0 profile. Pulls from the registry on a layout miss. `--show-blobs` adds per-layer blob digests + sizes in the table view (`json` always includes them).

### `umf ps`

`umf ps [-o pretty|plain|json] [-s KEY[:DIR]] [-f KEY=VALUE,...] [--prune]`

List umf-managed processes — every build and run umf has launched, from `$XDG_STATE_HOME/umf/processes/`. Because umf is daemonless, finished processes remain as history (like `docker ps -a`). Sort keys: `id | name | process | type | status | release | started` (suffix `:asc` / `:desc`). Filter keys: `id, name, process, type, status, release` (all ANDed; `all` / `*` matches anything). `--prune` removes finished records, honouring `--filter`.

```bash
umf ps
umf ps -f status=failed,type=build
umf ps --prune -f status=exited
```

### `umf doctor`

`umf doctor [PATH]`

Report which host runtimes UMF needs and what's installed. With a recipe, scope the report to that build. The container engine is always available (linked in), so `doctor` mostly surfaces VM-target prerequisites — `qemu-system-<arch>`, `/dev/kvm`.

## Developer tooling

### `umf debug build`

`umf debug build [-f <PATH>] [PATH]`

Step through a container build directive-by-directive. The build pauses before each RUN / ADD / metadata directive and offers a small REPL — continue / step / inspect / breakpoint / quit — so you can walk a recipe and see what each directive does without rebuilding from scratch.

### `umf bench`

`umf bench [--runs N] [--warmup N] [--cold-only] [--format text|json] [--tag REF] [-f <PATH>] [PATH]`

Benchmark a recipe: one cold-cache build plus N warm-cache runs (default 5), reporting median / p99 / min / max wall-clock alongside cache-determinism flags (layer count + total bytes should be invariant across warm runs of a deterministic recipe). The registry is never contacted. `--format json` emits a structured `BenchReport` for CI regression tracking.

```bash
umf bench . --runs 10
umf bench . --cold-only --format json
```

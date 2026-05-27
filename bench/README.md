# UMF build-engine benchmark harness

Pinned-input benchmarks for the container-target build engine. The
harness exists to let us A/B the overlayfs-only baseline (whatever's
on `main`) against the experimental erofs-cache path (developed on
the `experiment/erofs-cache` branch) — and to publish the numbers
that justify (or don't) merging the experiment.

## Why this lives in a long-lived branch

Issue [#95] proposed erofs as an on-disk encoding for cached lower
layers. The acceptance criteria are measurement-based: ≥30%
cold-build speedup, ≥3× cache disk savings, on a base with > 50k
files. Implementing the encoding/mounting path is real work; doing
that work without baseline numbers risks shipping a guess. The
discipline this directory enforces:

1. Land the harness here (overlayfs-only on `main` works against it).
2. Develop the erofs path on `experiment/erofs-cache`.
3. A/B the two strategies on one binary via `UMF_LAYER_CACHE=unpack`
   vs `erofs`, recording `bench/results/<sha>-<mode>.json` for each.
4. Diff the two and decide — see the Results section below, which
   landed with the implementation.

That keeps the optimization honest: it has to demonstrate its win
against reproducible inputs, on the same recipe, on the same host.

[#95]: https://github.com/imagilux/umf/issues/95

## Results (2026-05-27, kernel 6.17.0, erofs-utils 1.7.1, NVMe SSD)

A/B on one branch binary via `UMF_LAYER_CACHE`, recipe
`bench/recipes/multi-layer.umf` (debian:bookworm-slim, ~30k-file base):

| metric                | `unpack` (baseline) | `erofs`   | delta            |
|-----------------------|---------------------|-----------|------------------|
| cold build wall       | 0.503 s             | 0.646 s   | **+28% (slower)**|
| warm rebuild wall     | 0.493 s             | 0.087 s   | **−82% (5.6× faster)** |
| layout disk           | 228 MiB             | 300 MiB   | +72 MiB (larger) |
| layer count           | 4                   | 4         | —                |

Result files: `results/<sha>-unpack.json`, `results/<sha>-erofs.json`.

**Honest read — issue #95's stated thresholds don't fit umf's
architecture.** #95 assumed a *persistent* unpacked-layer cache (the
containerd/snapshotter model), so erofs would replace bytes already on
disk and skip a recurring unpack. umf doesn't keep unpacked layers: each
build unpacks the base into an **ephemeral tempdir** that's deleted on
bundle drop. Consequently:

- **Cold build is slower, not ≥30% faster.** The first build pays a
  one-time erofs *encode* (`mkfs.erofs --tar` per base layer) on top of
  work the unpack path doesn't do. (~28% here; it was ~87% before
  encoding straight from the layout blob instead of a temp copy.)
- **Layout disk grows, not 3× smaller.** The erofs cache is *added*
  alongside the gzip blobs; the unpacked tree it replaces was never
  persisted in the layout to begin with.

**What erofs actually buys umf:**

- **Warm rebuilds are ~5.5× faster** — the dominant cost of a repeated
  build (re-unpacking the base every time) becomes an O(1) mount. This is
  the dev-inner-loop win.
- **Inode + transient-disk pressure during a build** drops from ~30k
  freshly-created inodes to a single mounted image (not captured by the
  `du` metric above, which measures the persistent layout only).
- **Cross-image base dedup**: a base layer shared by many recipes encodes
  once (content-addressed on diff_id) and is reused.

Net: a warm-build / inode-pressure optimization, **not** a cold-build or
disk-footprint one. The strategy is selectable per build via
`UMF_LAYER_CACHE=auto|erofs|unpack` (see "How to run"), so the cold/warm
trade-off is a deliberate choice rather than a silent default flip.

## What gets measured

For each run:

- **wall_time_seconds** — total `umf build` runtime, end to end.
- **cold_bundle_prep_seconds** — time spent in `Bundle::from_image`
  on a freshly-emptied layout. (Tracing field; harness greps the
  builder's logs at `--log-level=debug`.)
- **layout_disk_bytes** — `du -sb <layout-dir>` after the build.
- **layer_count** — manifest's layer count.
- **rebuild_wall_time_seconds** — second back-to-back build with a
  warm cache; should be near-instant once the per-step cache hits.

The harness writes a single `results.json` per run so two
checkouts produce comparable JSON files.

## How to run

The A/B is done on a single release binary by flipping the
base-layer cache strategy via `UMF_LAYER_CACHE` (this is cleaner than
main-vs-branch — same binary, same host, same recipe):

```bash
cargo build --release
sudo env UMF_LAYER_CACHE=unpack bash bench/run.sh   # overlayfs baseline
sudo env UMF_LAYER_CACHE=erofs  bash bench/run.sh   # erofs experiment
```

The script:

1. Pre-pulls the fixture's FROM image so registry latency isn't timed.
2. Resets the layout (keeping pulled blobs), and for `erofs` clears
   only `cache/erofs/` so the cold timing measures a genuine encode.
3. Times a cold `umf build` and a warm rebuild against
   `bench/recipes/multi-layer.umf`.
4. Records metrics in `bench/results/<short-sha>-<layer-cache>.json`
   (the mode in the filename keeps the two runs from colliding).

Requires `umf` built (`cargo build --release`) and, for the `erofs`
mode, root + `erofs` kernel module + `mkfs.erofs` (erofs-utils). The
`unpack` baseline only needs root for the overlay mount.

## The fixture

`bench/recipes/multi-layer.umf` deliberately uses a base image with
many small files (debian:bookworm-slim — ~30k files unpacked) plus a
couple of offline `RUN` steps that walk/snapshot the base tree. The
RUN steps are deliberately network-free (RUN runs in an isolated net
namespace today) and rooted at `/` — what we're isolating is the
base-image *bundle prep* cost (unpack vs erofs mount), which is paid
once before any RUN regardless of what the RUN steps do.

Cross-architecture comparisons aren't a concern for this harness;
everything assumes linux/amd64.

## Reading the results

Once both result files exist:

```bash
jq -s '{unpack: .[0].metrics, erofs: .[1].metrics}' \
   bench/results/*-unpack.json bench/results/*-erofs.json
```

Or just diff them side-by-side. There's no auto-PR-on-pass logic —
humans look at the numbers and decide (and, as the Results section
above shows, the decision is more nuanced than the original
threshold-based acceptance).

## Scope

This is intentionally a small harness, not a full benchmark suite.
We're answering one question (is erofs worth the complexity?) on
one workload (the fixture). If we ever want broader engine
benchmarks, extend the harness; it's all of `~150 lines` of bash +
one recipe.

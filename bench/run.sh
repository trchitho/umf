#!/usr/bin/env bash
# UMF build-engine benchmark harness — see bench/README.md.
#
# Output: bench/results/<short-sha>.json with the metrics.
# Exits non-zero on any failure; safe to run in a CI pipeline.

set -euo pipefail

readonly REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly UMF_BIN="$REPO_ROOT/target/release/umf"
readonly RECIPE="$REPO_ROOT/bench/recipes/multi-layer.umf"
readonly RESULTS_DIR="$REPO_ROOT/bench/results"
readonly TAG="example.invalid/umf-bench:latest"

# ── Preflight ────────────────────────────────────────────────────────────────

if [[ ! -x "$UMF_BIN" ]]; then
    echo "error: $UMF_BIN not found — run 'cargo build --release' first" >&2
    exit 2
fi

if [[ ! -f "$RECIPE" ]]; then
    echo "error: $RECIPE missing — corrupted checkout?" >&2
    exit 2
fi

if ! command -v jq >/dev/null 2>&1; then
    echo "error: jq not found on PATH — required for emitting results.json" >&2
    exit 2
fi

if [[ "${EUID:-$(id -u)}" -ne 0 ]] && [[ -z "${UMF_OVERLAY_BACKEND:-}" ]]; then
    echo "warn: running as non-root and UMF_OVERLAY_BACKEND not set — \
the build will try fuse-overlayfs. Install fuse-overlayfs or re-run with sudo." >&2
fi

mkdir -p "$RESULTS_DIR"

# ── Identification ───────────────────────────────────────────────────────────

readonly SHORT_SHA="$(git -C "$REPO_ROOT" rev-parse --short HEAD)"
readonly BRANCH="$(git -C "$REPO_ROOT" rev-parse --abbrev-ref HEAD)"
readonly KERNEL="$(uname -r)"
readonly HOSTARCH="$(uname -m)"
readonly TIMESTAMP="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
# The base-layer cache strategy is the A/B knob: `unpack` (overlayfs
# baseline) vs `erofs` (issue #95). It's read from the environment and
# passed through to `umf build` (which honours UMF_LAYER_CACHE), and it
# labels the result file so the two runs don't collide on the same SHA.
readonly LAYER_CACHE="${UMF_LAYER_CACHE:-auto}"
readonly OUTPUT="$RESULTS_DIR/$SHORT_SHA-$LAYER_CACHE.json"

echo "bench: SHA=$SHORT_SHA  branch=$BRANCH  kernel=$KERNEL  arch=$HOSTARCH  layer-cache=$LAYER_CACHE"

# ── Layout staging ───────────────────────────────────────────────────────────

readonly SCRATCH="$(mktemp -d -t umf-bench.XXXXXX)"
trap 'rm -rf "$SCRATCH"' EXIT
readonly LAYOUT="$SCRATCH/layout"
mkdir -p "$LAYOUT"

# Pre-pull the FROM image so the pull cost isn't counted in wall_time.
# `umf build` re-uses the layout cache; an in-place pull primes it.
echo "bench: pre-pulling FROM (excluded from timing)..."
"$UMF_BIN" build --tag "$TAG-prep" --layout-dir "$LAYOUT" "$RECIPE" \
    >"$SCRATCH/prep.log" 2>&1 || {
    echo "error: pre-pull build failed — see $SCRATCH/prep.log"
    sed -e 's/^/    /' "$SCRATCH/prep.log" >&2
    exit 1
}

# Drop the runtime layout so the cold timing measures real bundle prep
# (the OCI layout's pulled blobs survive — that's the cache that erofs
# also benefits from; we measure unpack-into-bundle, not registry pull).
rm -rf "$LAYOUT"
mkdir -p "$LAYOUT"
echo "bench: pre-pull done; layout reset to empty for the cold run"

# Same pre-pull again, just to seed the new empty layout. Otherwise
# the cold build pays a network cost that's environmental noise.
"$UMF_BIN" build --tag "$TAG-prep2" --layout-dir "$LAYOUT" "$RECIPE" \
    >"$SCRATCH/prep2.log" 2>&1 || true

# The erofs lower cache lives *inside* the layout ($LAYOUT/cache/erofs),
# so prep2 just warmed it. Clear only that cache — keep the pulled blobs
# — so the cold build measures a genuine cold encode (the unpack baseline
# has no such cache, so this is a no-op there).
rm -rf "$LAYOUT/cache/erofs"
echo "bench: cleared erofs lower cache; blobs retained for the cold run"

# ── Cold build ───────────────────────────────────────────────────────────────

echo "bench: cold build..."
COLD_START="$(date +%s.%N)"
"$UMF_BIN" build --tag "$TAG" --layout-dir "$LAYOUT" "$RECIPE" \
    >"$SCRATCH/cold.log" 2>&1
COLD_END="$(date +%s.%N)"
COLD_SECONDS="$(awk "BEGIN {print $COLD_END - $COLD_START}")"

LAYOUT_BYTES_COLD="$(du -sb "$LAYOUT" | awk '{print $1}')"
echo "bench:   cold wall = ${COLD_SECONDS}s  layout size = ${LAYOUT_BYTES_COLD} bytes"

# ── Warm rebuild ─────────────────────────────────────────────────────────────

echo "bench: warm rebuild..."
WARM_START="$(date +%s.%N)"
"$UMF_BIN" build --tag "$TAG" --layout-dir "$LAYOUT" "$RECIPE" \
    >"$SCRATCH/warm.log" 2>&1
WARM_END="$(date +%s.%N)"
WARM_SECONDS="$(awk "BEGIN {print $WARM_END - $WARM_START}")"

LAYOUT_BYTES_WARM="$(du -sb "$LAYOUT" | awk '{print $1}')"
echo "bench:   warm wall = ${WARM_SECONDS}s  layout size = ${LAYOUT_BYTES_WARM} bytes"

# ── Manifest introspection ───────────────────────────────────────────────────

# Find the manifest that names our tag.
MANIFEST_DIGEST="$(jq -r --arg tag "$TAG" \
    '.manifests[] | select(.annotations["org.opencontainers.image.ref.name"] == $tag) | .digest' \
    "$LAYOUT/index.json")"
if [[ -z "$MANIFEST_DIGEST" ]] || [[ "$MANIFEST_DIGEST" = "null" ]]; then
    echo "error: no manifest annotated with $TAG in $LAYOUT/index.json" >&2
    exit 1
fi
MANIFEST_HEX="${MANIFEST_DIGEST#sha256:}"
LAYER_COUNT="$(jq '.layers | length' "$LAYOUT/blobs/sha256/$MANIFEST_HEX")"

# ── Emit results.json ────────────────────────────────────────────────────────

jq -n \
    --arg sha "$SHORT_SHA" \
    --arg branch "$BRANCH" \
    --arg ts "$TIMESTAMP" \
    --arg kernel "$KERNEL" \
    --arg arch "$HOSTARCH" \
    --arg layer_cache "$LAYER_CACHE" \
    --arg cold "$COLD_SECONDS" \
    --arg warm "$WARM_SECONDS" \
    --argjson layout_cold "$LAYOUT_BYTES_COLD" \
    --argjson layout_warm "$LAYOUT_BYTES_WARM" \
    --argjson layers "$LAYER_COUNT" \
    '{
        sha: $sha,
        branch: $branch,
        timestamp: $ts,
        layer_cache: $layer_cache,
        host: { kernel: $kernel, arch: $arch },
        recipe: "bench/recipes/multi-layer.umf",
        metrics: {
            cold_wall_time_seconds: ($cold | tonumber),
            warm_wall_time_seconds: ($warm | tonumber),
            layout_bytes_after_cold: $layout_cold,
            layout_bytes_after_warm: $layout_warm,
            layer_count: $layers
        }
    }' >"$OUTPUT"

echo "bench: wrote $OUTPUT"
echo "---"
cat "$OUTPUT"

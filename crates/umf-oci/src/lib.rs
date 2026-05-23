//! UMF OCI primitives.
//!
//! Image emission, on-disk image-layout cache, registry client (pull/push),
//! tar-archive import (OCI-archive and docker-archive shapes), and build
//! staging. Pulled out of `umf-builder` so the future container build engine
//! (`umf-engine`, issue #75) can consume these primitives without dragging
//! in the builder's higher-level concerns (target lowering, sparse disk
//! emission, runtime config, nftables emission).
//!
//! ## Dependency direction
//!
//! `umf-oci` depends only on [`umf_core`]. The builder, the engine, and the
//! CLI all sit above; none of them are referenced from here. There are no
//! cycles.
//!
//! ## Module map
//!
//! - [`image`] — emit a valid OCI image (manifest + config + layer blobs)
//!   into an [`registry::ImageLayout`]. Pure producer; takes ready-made
//!   layers, never executes anything itself.
//! - [`registry`] — on-disk image-layout cache plus the
//!   distribution-protocol client that pulls into / pushes from it.
//! - [`import`] — parse an OCI-archive or docker-archive tar and route its
//!   blobs into an [`registry::ImageLayout`]. The docker-dispatch path in
//!   `umf-builder` uses this to convert what `docker save` writes into the
//!   UMF cache format.
//! - [`staging`] — temporary directory that accumulates filesystem content
//!   across a build (rootfs unpack, kernel install, RUN-step diffs, …)
//!   before it gets packed into a layer or written into a disk image.

pub mod image;
pub mod import;
pub mod registry;
pub mod staging;

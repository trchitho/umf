//! UMF AST → OCI artifacts.
//!
//! Owns L0 introspection, FROM resolution, RUN execution (container *or*
//! micro-VM depending on the introspected L0 shape), sparse disk image
//! emission, nftables rule generation, and secret mount handling.
//!
//! OCI primitives (image emission, registry client, on-disk layout cache,
//! tar-archive import, build staging) live in the sibling crate
//! [`umf_oci`]; this crate consumes them.
//!
//! Depends on `umf-core` + `umf-oci`; deliberately does **not** depend on
//! `umf-parser` — the AST is the shared interface between the two.

pub mod disk;
pub mod engine_build;
pub mod filesystem;
pub mod host_requirements;
pub mod initrd;
pub mod introspect;
pub mod kernel;
pub mod resolver;
pub mod runner;
pub mod runtime_config;
pub mod stage;
pub mod vm_runner;

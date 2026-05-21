//! UMF AST → OCI artifacts.
//!
//! Owns L0 introspection, FROM resolution, RUN execution (container *or*
//! micro-VM depending on the introspected L0 shape), OCI registry interaction,
//! sparse disk image emission, nftables rule generation, and secret mount
//! handling.
//!
//! Depends on `umf-core`; deliberately does **not** depend on `umf-parser` —
//! the AST is the shared interface between the two.

pub mod disk;
pub mod filesystem;
pub mod host_requirements;
pub mod image;
pub mod initrd;
pub mod introspect;
pub mod kernel;
pub mod registry;
pub mod resolver;
pub mod runner;
pub mod runtime_config;
pub mod stage;
pub mod staging;
pub mod vm_runner;

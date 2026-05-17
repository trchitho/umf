//! RUN execution backends.
//!
//! Dispatches to a container runtime or a micro-VM based on the introspected
//! shape of the L0 artifact — not on the build's target. A `FROM scratch`
//! build constructing a VM runs its RUN steps inside a micro-VM booted from
//! the current layer state; a container-shaped `FROM` runs them in a
//! container.
//!
//! Stub.

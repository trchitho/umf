//! OCI image emission and sparse disk-image construction.
//!
//! Produces the final artifact: an OCI image for container/bootc targets, a
//! sparse disk image (GPT + ESP, single ROOTFS partition) for VM/unikernel
//! targets. No build-time disk size — sparse only, sized at runtime by the
//! consumer (hypervisor, Redfish endpoint, etc.).
//!
//! Stub.

//! Unit tests for the `state` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::{BaseImage, BuildState};
use std::path::Path;
use umf_oci::image::ImageConfig;

pub(crate) fn empty_state() -> BuildState {
    let base = BaseImage {
        layers: Vec::new(),
        config: ImageConfig::default(),
    };
    BuildState::new(base, umf_oci::image::LayerCompression::Gzip)
}

pub(crate) fn upper_root_of_last(state: &BuildState) -> &Path {
    state
        .upper_guards
        .last()
        .expect("at least one upper guard")
        .path()
}

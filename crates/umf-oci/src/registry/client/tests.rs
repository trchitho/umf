//! Unit tests for the `client` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;

#[test]
fn registry_client_is_constructible() {
    let _c = RegistryClient::new();
}

#[test]
fn blob_byte_cap_clamps_declared_size() {
    // Bogus / absent declared sizes fall back to the hard ceiling.
    assert_eq!(blob_byte_cap(-1), MAX_BLOB_BYTES);
    assert_eq!(blob_byte_cap(0), MAX_BLOB_BYTES);
    assert_eq!(blob_byte_cap(i64::MAX), MAX_BLOB_BYTES);
    // A sane declared size is honoured as the ceiling.
    assert_eq!(blob_byte_cap(4096), 4096);
}

#[tokio::test]
async fn capped_buf_rejects_overflow() {
    use tokio::io::AsyncWriteExt as _;
    let mut sink = CappedBuf::with_cap(4);
    sink.write_all(b"ok").await.expect("under cap");
    // A registry that streams past the declared ceiling is rejected before
    // the buffer grows further — this is the DoS guard.
    let err = sink.write_all(b"toolong").await.expect_err("over cap");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(sink.into_inner().len() <= 4);
}

#[test]
fn accepted_media_types_cover_oci_and_docker() {
    assert!(ACCEPTED_MANIFEST_MEDIA_TYPES.contains(&OCI_IMAGE_MEDIA_TYPE));
    assert!(ACCEPTED_MANIFEST_MEDIA_TYPES.contains(&OCI_IMAGE_INDEX_MEDIA_TYPE));
    assert!(ACCEPTED_MANIFEST_MEDIA_TYPES.contains(&IMAGE_MANIFEST_MEDIA_TYPE));
    assert!(ACCEPTED_MANIFEST_MEDIA_TYPES.contains(&IMAGE_MANIFEST_LIST_MEDIA_TYPE));
}

#[test]
fn ref_annotated_entry_sets_annotation() {
    let base = ImageIndexEntry {
        media_type: OCI_IMAGE_MEDIA_TYPE.to_string(),
        digest: "sha256:cafe".into(),
        size: 0,
        platform: None,
        annotations: None,
    };
    let annotated = ref_annotated_entry("foo:bar", base);
    let annotations = annotated.annotations.expect("annotations set");
    assert_eq!(
        annotations.get(REF_NAME_ANNOTATION).map(String::as_str),
        Some("foo:bar"),
    );
}

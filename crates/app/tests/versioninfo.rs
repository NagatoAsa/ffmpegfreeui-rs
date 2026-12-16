#[path = "../build_support.rs"]
mod build_support;

use build_support::{
    COMMENTS, COMPANY_NAME, FILE_DESCRIPTION, INTERNAL_NAME, LEGAL_COPYRIGHT, ORIGINAL_FILENAME,
    PRODUCT_NAME, WindowsVersionMetadata, version_metadata,
};

fn fixed_words(metadata: &WindowsVersionMetadata) -> [u16; 4] {
    [
        (metadata.fixed_version >> 48) as u16,
        (metadata.fixed_version >> 32) as u16,
        (metadata.fixed_version >> 16) as u16,
        metadata.fixed_version as u16,
    ]
}

#[test]
fn stable_identity_fields_match_windows_resource() {
    assert_eq!(COMPANY_NAME, "NagatoAsa");
    assert_eq!(PRODUCT_NAME, "ffmpegfreeui-rs");
    assert_eq!(FILE_DESCRIPTION, "FFmpegFreeUI-RS - FFmpeg GUI");
    assert_eq!(INTERNAL_NAME, "ffmpegfreeui-rs");
    assert_eq!(ORIGINAL_FILENAME, "ffmpegfreeui-rs.exe");
    assert_eq!(LEGAL_COPYRIGHT, "Copyright (c) 2026 NagatoAsa");
    assert_eq!(
        COMMENTS,
        "Cross-platform FFmpeg GUI built with Rust and egui"
    );
}

#[test]
fn derives_current_shape_four_part_version() {
    let metadata = version_metadata("0.10.7").expect("valid package version");
    assert_eq!(metadata.fixed_version, 0x0000_000A_0007_0000);
    assert_eq!(fixed_words(&metadata), [0, 10, 7, 0]);
    assert_eq!(metadata.file_version, "0.10.7.0");
    assert_eq!(metadata.product_version, "0.10.7");
}

#[test]
fn future_versions_need_no_build_script_edits() {
    let metadata = version_metadata("0.11.0").expect("valid package version");
    assert_eq!(fixed_words(&metadata), [0, 11, 0, 0]);
    assert_eq!(metadata.file_version, "0.11.0.0");
    assert_eq!(metadata.product_version, "0.11.0");

    let metadata = version_metadata("12.345.65535").expect("valid package version");
    assert_eq!(fixed_words(&metadata), [12, 345, 65535, 0]);
    assert_eq!(metadata.fixed_version, 0x000C_0159_FFFF_0000);
    assert_eq!(metadata.file_version, "12.345.65535.0");
    assert_eq!(metadata.product_version, "12.345.65535");

    let maximum =
        (u64::from(u16::MAX) << 48) | (u64::from(u16::MAX) << 32) | (u64::from(u16::MAX) << 16);
    assert_eq!(
        version_metadata("65535.65535.65535")
            .expect("all 16-bit words fit")
            .fixed_version,
        maximum
    );
}

#[test]
fn prerelease_and_build_metadata_are_validated_then_normalized() {
    for version in [
        "0.11.0-rc.1",
        "0.11.0+build.42",
        "0.11.0-rc.1+build.42",
        "0.11.0-rc-1+sha.abc-123",
        "0.11.0-0+001",
    ] {
        let metadata = version_metadata(version)
            .unwrap_or_else(|error| panic!("`{version}` should be valid: {error}"));
        assert_eq!(fixed_words(&metadata), [0, 11, 0, 0], "{version}");
        assert_eq!(metadata.file_version, "0.11.0.0", "{version}");
        assert_eq!(metadata.product_version, "0.11.0", "{version}");
    }
}

#[test]
fn malformed_or_out_of_range_versions_are_rejected() {
    for version in [
        "",
        "0.10",
        "0.10.7.0",
        "v0.10.7",
        " 0.10.7",
        "0.010.7",
        "0.10.07",
        "0.10.-7",
        "0.10.7-",
        "0.10.7+",
        "0.10.7-rc..1",
        "0.10.7+build..1",
        "0.10.7-01",
        "0.10.7-rc_1",
        "0.10.7+meta+extra",
        "0.10.7-rc.1+meta!",
        "0.10.7-锁",
        "65536.0.0",
        "0.65536.0",
        "0.0.65536",
        "999999999999999999999999.0.0",
    ] {
        assert!(
            version_metadata(version).is_err(),
            "`{version}` must be rejected"
        );
    }
}

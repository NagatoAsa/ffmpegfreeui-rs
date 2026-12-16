//! Embed the Windows `VS_VERSION_INFO` resource for Windows-host builds of
//! Windows targets. Non-Windows targets and non-Windows hosts deliberately skip
//! the resource compiler so portable checks and cross-checks stay independent
//! of `rc.exe`.

use std::env;

#[cfg(windows)]
#[path = "build_support.rs"]
mod build_support;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_support.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    embed_windows_version_info();
}

#[cfg(windows)]
fn embed_windows_version_info() {
    use build_support::{
        COMMENTS, COMPANY_NAME, FILE_DESCRIPTION, INTERNAL_NAME, LEGAL_COPYRIGHT,
        ORIGINAL_FILENAME, PRODUCT_NAME,
    };

    let version = env::var("CARGO_PKG_VERSION").expect("Cargo must set CARGO_PKG_VERSION");
    let metadata = build_support::version_metadata(&version).unwrap_or_else(|error| {
        panic!("invalid CARGO_PKG_VERSION for Windows VERSIONINFO: {error}")
    });

    let mut resource = winresource::WindowsResource::new();
    resource
        .set("CompanyName", COMPANY_NAME)
        .set("ProductName", PRODUCT_NAME)
        .set("FileDescription", FILE_DESCRIPTION)
        .set("InternalName", INTERNAL_NAME)
        .set("OriginalFilename", ORIGINAL_FILENAME)
        .set("LegalCopyright", LEGAL_COPYRIGHT)
        .set("Comments", COMMENTS)
        .set("FileVersion", &metadata.file_version)
        .set("ProductVersion", &metadata.product_version)
        .set_version_info(
            winresource::VersionInfo::FILEVERSION,
            metadata.fixed_version,
        )
        .set_version_info(
            winresource::VersionInfo::PRODUCTVERSION,
            metadata.fixed_version,
        );
    resource.compile().unwrap_or_else(|error| {
        panic!("failed to compile or link Windows VERSIONINFO resource: {error}")
    });
}

#[cfg(not(windows))]
fn embed_windows_version_info() {}

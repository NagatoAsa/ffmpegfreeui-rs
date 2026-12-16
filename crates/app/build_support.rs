//! Pure VERSIONINFO metadata and version-normalization helpers.
//!
//! This module is shared by `build.rs` and the cross-platform integration tests,
//! so it deliberately contains no Win32 or resource-compiler code.

pub const COMPANY_NAME: &str = "NagatoAsa";
pub const PRODUCT_NAME: &str = "ffmpegfreeui-rs";
pub const FILE_DESCRIPTION: &str = "FFmpegFreeUI-RS - FFmpeg GUI";
pub const INTERNAL_NAME: &str = "ffmpegfreeui-rs";
pub const ORIGINAL_FILENAME: &str = "ffmpegfreeui-rs.exe";
pub const LEGAL_COPYRIGHT: &str = "Copyright (c) 2026 NagatoAsa";
pub const COMMENTS: &str = "Cross-platform FFmpeg GUI built with Rust and egui";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsVersionMetadata {
    /// Packed `FILEVERSION` / `PRODUCTVERSION`: four 16-bit Windows words.
    pub fixed_version: u64,
    /// Four-part dotted string, for example `0.10.7.0`.
    pub file_version: String,
    /// Three-part numeric SemVer core, for example `0.10.7`.
    pub product_version: String,
}

/// Derive Windows version fields from a Cargo package version.
///
/// The prerelease and build suffixes are validated as SemVer metadata, then
/// omitted from the numeric fields so the resource always contains four legal
/// 16-bit words. Every numeric component must fit in `u16`.
pub fn version_metadata(version: &str) -> Result<WindowsVersionMetadata, String> {
    let (without_build, build_metadata) = match version.split_once('+') {
        Some((prefix, build)) => (prefix, Some(build)),
        None => (version, None),
    };
    if let Some(build) = build_metadata {
        validate_identifiers(build, "build metadata", false)
            .map_err(|message| format!("invalid version `{version}`: {message}"))?;
    }

    let (core, prerelease) = match without_build.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (without_build, None),
    };
    if let Some(prerelease) = prerelease {
        validate_identifiers(prerelease, "prerelease", true)
            .map_err(|message| format!("invalid version `{version}`: {message}"))?;
    }

    let mut parts = core.split('.');
    let mut numeric = [0_u16; 3];
    for component in &mut numeric {
        let part = parts.next().ok_or_else(|| {
            format!(
                "invalid version `{version}`: expected exactly major.minor.patch numeric components"
            )
        })?;
        *component = parse_numeric_component(part, version)?;
    }
    if let Some(extra) = parts.next() {
        return Err(format!(
            "invalid version `{version}`: unexpected fourth numeric component `{extra}`"
        ));
    }

    let fixed_version = (u64::from(numeric[0]) << 48)
        | (u64::from(numeric[1]) << 32)
        | (u64::from(numeric[2]) << 16);

    Ok(WindowsVersionMetadata {
        fixed_version,
        file_version: format!("{}.{}.{}.0", numeric[0], numeric[1], numeric[2]),
        product_version: format!("{}.{}.{}", numeric[0], numeric[1], numeric[2]),
    })
}

fn parse_numeric_component(part: &str, version: &str) -> Result<u16, String> {
    if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid version `{version}`: numeric component `{part}` is not a decimal integer"
        ));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(format!(
            "invalid version `{version}`: numeric component `{part}` has a leading zero"
        ));
    }
    part.parse::<u16>().map_err(|_| {
        format!(
            "invalid version `{version}`: component `{part}` exceeds Windows VERSIONINFO's 16-bit limit (65535)"
        )
    })
}

fn validate_identifiers(value: &str, kind: &str, prerelease: bool) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{kind} is empty"));
    }
    for identifier in value.split('.') {
        if identifier.is_empty() {
            return Err(format!("{kind} contains an empty identifier"));
        }
        if !identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(format!(
                "{kind} identifier `{identifier}` contains characters outside ASCII letters, digits, or hyphen"
            ));
        }
        if prerelease
            && identifier.len() > 1
            && identifier.bytes().all(|byte| byte.is_ascii_digit())
            && identifier.starts_with('0')
        {
            return Err(format!(
                "numeric prerelease identifier `{identifier}` has a leading zero"
            ));
        }
    }
    Ok(())
}

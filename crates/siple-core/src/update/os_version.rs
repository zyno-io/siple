//! The running OS version, for comparing with a minimum (`LSMinimumSystemVersion`).

/// An OS version (`major.minor.patch`), for comparing with a minimum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OsVersion(pub u32, pub u32, pub u32);

impl OsVersion {
    /// Matches every minimum (platforms without a check).
    pub const ANY: OsVersion = OsVersion(u32::MAX, u32::MAX, u32::MAX);

    /// One to three numeric parts (`26`, `26.6`, `15.4.1`); missing parts are 0.
    pub fn parse(s: &str) -> Option<OsVersion> {
        let mut parts = [0u32; 3];
        for (n, p) in s.trim().split('.').enumerate() {
            if n == 3 || p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            parts[n] = p.parse().ok()?;
        }
        Some(OsVersion(parts[0], parts[1], parts[2]))
    }
}

/// The version of the running macOS (`NSProcessInfo`); [`OsVersion::ANY`] elsewhere.
pub fn running_os() -> OsVersion {
    #[cfg(target_os = "macos")]
    {
        let v = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
        OsVersion(
            v.majorVersion.max(0) as u32,
            v.minorVersion.max(0) as u32,
            v.patchVersion.max(0) as u32,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        OsVersion::ANY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(OsVersion::parse("15"), Some(OsVersion(15, 0, 0)));
        assert_eq!(OsVersion::parse("15.4.1"), Some(OsVersion(15, 4, 1)));
        for bad in ["", "15.", ".4", "1.2.3.4", "a", "1.-2", "1 .2"] {
            assert_eq!(OsVersion::parse(bad), None, "{bad:?}");
        }
        assert!(OsVersion::ANY >= OsVersion(99, 99, 99));
    }
}

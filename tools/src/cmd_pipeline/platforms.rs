//! The query language's `platform:` and `platform-only:`: results kept by the
//! platform families whose builds analyzed or packaged their files (see
//! `ConcisePerFileInfo::platforms` and `AbstractServer::path_platforms`).

use ustr::Ustr;

use crate::file_format::repo_data_ingestion::{ALL_PLATFORMS, platform_family};

/// How many times a search's limit (or its default's) a search with a
/// platform filter asks for, since the filter only applies to its results
/// (ex: livegrep's), which are mostly other platforms' when the filter is
/// what's needed.
pub const PLATFORM_FETCH_FACTOR: usize = 5;

/// What `platform:` and `platform-only:` keep, each comma-separated platform
/// families (ex: "android"), or "mobile" (Android and iOS) or "desktop" (Linux,
/// Mac and Windows), or platforms (ex: "win64", Windows).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlatformFilter {
    /// `platform:`'s: a file must be one some of them build, or not
    /// platform-specific, which every platform's builds are.
    pub built_for: Vec<String>,
    /// `platform-only:`'s: a file must be platform-specific, and only theirs.
    pub only: Vec<String>,
}

/// A list's platform families (see `PlatformFilter`).
fn families(list: Option<&str>) -> Vec<String> {
    let mut families = vec![];
    for name in list.unwrap_or_default().split(',').map(str::trim) {
        match name.to_lowercase().as_str() {
            "" => {}
            "mobile" => families.extend(["android", "ios"].map(str::to_string)),
            "desktop" => families.extend(["linux", "mac", "windows"].map(str::to_string)),
            "macos" | "osx" => families.push("mac".to_string()),
            name => families.push(platform_family(name)),
        }
    }
    families.sort();
    families.dedup();
    families
}

impl PlatformFilter {
    /// The filter of `platform:`'s and `platform-only:`'s lists, if they name
    /// any.
    pub fn from_args(built_for: Option<&str>, only: Option<&str>) -> Option<Self> {
        let filter = PlatformFilter {
            built_for: families(built_for),
            only: families(only),
        };
        (!filter.built_for.is_empty() || !filter.only.is_empty()).then_some(filter)
    }

    /// Whether a file whose builds' platform families are `platforms` (see
    /// `ConcisePerFileInfo::platforms`: `[ALL_PLATFORMS]` if every family's
    /// builds have it, none if there's no platform data for it) is kept: by
    /// `platform:`, if they include one of its families, or it's every
    /// family's, or there's no data, which might be; by `platform-only:`, if
    /// they're only its families.
    pub fn keeps(&self, platforms: &[Ustr]) -> bool {
        let built_for = self.built_for.is_empty()
            || platforms.is_empty()
            || platforms.iter().any(|p| {
                p.as_str() == ALL_PLATFORMS || self.built_for.iter().any(|f| f == p.as_str())
            });
        let only = self.only.is_empty()
            || (!platforms.is_empty()
                && platforms
                    .iter()
                    .all(|p| self.only.iter().any(|f| f == p.as_str())));
        built_for && only
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ustr::ustr;

    /// `platform:` keeps the files the platforms build, those every platform
    /// builds, and those with no platform data; `platform-only:` keeps only
    /// those only they build; families' aliases.
    #[test]
    fn test_platform_filter() {
        let p = |list: &[&str]| -> Vec<Ustr> { list.iter().map(|f| ustr(f)).collect() };
        let android = PlatformFilter::from_args(Some("android"), None).unwrap();
        assert!(android.keeps(&p(&[])));
        assert!(android.keeps(&p(&[ALL_PLATFORMS])));
        assert!(android.keeps(&p(&["android"])));
        assert!(android.keeps(&p(&["android", "linux"])));
        assert!(!android.keeps(&p(&["linux", "mac", "windows"])));

        let mobile_only = PlatformFilter::from_args(None, Some("mobile")).unwrap();
        assert_eq!(mobile_only.only, vec!["android", "ios"]);
        assert!(!mobile_only.keeps(&p(&[])));
        assert!(!mobile_only.keeps(&p(&[ALL_PLATFORMS])));
        assert!(mobile_only.keeps(&p(&["android"])));
        assert!(mobile_only.keeps(&p(&["android", "ios"])));
        assert!(!mobile_only.keeps(&p(&["android", "linux"])));

        assert_eq!(
            PlatformFilter::from_args(Some("win64, macosx64-aarch64,desktop"), None)
                .unwrap()
                .built_for,
            vec!["linux", "mac", "windows"]
        );
        assert_eq!(PlatformFilter::from_args(Some(""), None), None);
    }
}

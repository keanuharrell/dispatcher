//! The open-core seam (ARCHITECTURE.md §10).
//!
//! **Core code must never branch on [`Entitlements`].** Every local capability
//! is free and always available. Only optional add-on modules, which live
//! outside this repository, ask `has(feature)` before enabling themselves. The
//! open-source build installs [`AllFeatures`].

/// Answers whether a named add-on feature is enabled.
pub trait Entitlements: Send + Sync {
    fn has(&self, feature: &str) -> bool;
}

/// The open-source entitlement source: everything is enabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllFeatures;

impl Entitlements for AllFeatures {
    fn has(&self, _feature: &str) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_features_has_everything() {
        let e: &dyn Entitlements = &AllFeatures;
        assert!(e.has("sync"));
        assert!(e.has(""));
    }
}

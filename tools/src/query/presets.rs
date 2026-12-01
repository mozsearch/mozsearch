//! Query presets (see presets.toml): `/{tree}/query/{preset}?q=...` adds its
//! preset's terms to the query.

use std::collections::BTreeMap;

use lazy_static::lazy_static;
use serde::Deserialize;

/// A query preset: the terms it adds to queries, and what they keep, for its
/// pages.
#[derive(Debug, Deserialize)]
pub struct Preset {
    pub terms: String,
    pub description: String,
}

#[derive(Deserialize)]
struct Presets {
    preset: BTreeMap<String, Preset>,
}

lazy_static! {
    static ref PRESETS: Presets = toml::from_str(include_str!("presets.toml")).unwrap();
}

/// The preset named `name`, if there is one (but `default`, which adds no
/// terms).
pub fn preset(name: &str) -> Option<&'static Preset> {
    PRESETS.preset.get(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::chew_query::chew_query;

    /// The presets' terms are the query language's.
    #[test]
    fn test_presets() {
        assert!(preset("default").is_none());
        let mobile = preset("mobile").unwrap();
        assert_eq!(mobile.terms, "platform:mobile");
        assert_eq!(preset("android").unwrap().terms, "platform:android");
        for (name, preset) in &PRESETS.preset {
            let plan = chew_query(&format!("Foo {}", preset.terms)).unwrap();
            assert!(!plan.groups.is_empty(), "{}'s terms", name);
        }
    }
}

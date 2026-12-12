//! What a cached object is worth: its class decides how fast it ages in the play.
//!
//! Effective age = time since last use x factor. The higher the effective age, the earlier an
//! object goes. Current publications are pinned and never go; build caches of trusted writers age
//! at real speed; everything less important ages faster.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Class {
    /// Published bundles (one writer, large, rare). The newest `PUBLICATION_PINS` per publication
    /// are never evicted; older ones age eight times faster than trusted build caches.
    Publication,
    /// Build caches written by trusted writers (protected branches, our workstations).
    BuildTrusted,
    /// Build caches of the `ci` namespace (everything else).
    BuildCi,
    /// Nix data behind Celler. Hot copies on an edge age like trusted build caches; the store
    /// sweeper never deletes it (Celler's own garbage collection does, or its dedup breaks).
    Nix,
    /// Pull-through copies of content whose source is the internet.
    PullThrough,
}

/// How many of the newest bundles per publication are pinned.
pub const PUBLICATION_PINS: usize = 2;

impl Class {
    pub const ALL: [Class; 5] = [
        Class::Publication,
        Class::BuildTrusted,
        Class::BuildCi,
        Class::Nix,
        Class::PullThrough,
    ];

    /// Ageing factor in the play (charter A26). Publications return the factor of an OLD bundle;
    /// pinning of the current ones is decided separately.
    pub fn factor(self) -> f64 {
        match self {
            Class::BuildTrusted | Class::Nix => 1.0,
            Class::BuildCi => 2.0,
            Class::PullThrough => 4.0,
            Class::Publication => 8.0,
        }
    }

    /// The directory of this class inside the edge store.
    pub fn dir(self) -> &'static str {
        match self {
            Class::Publication => "publication",
            Class::BuildTrusted => "build-trusted",
            Class::BuildCi => "build-ci",
            Class::Nix => "nix",
            Class::PullThrough => "pull-through",
        }
    }

    pub fn from_dir(dir: &str) -> Option<Class> {
        Class::ALL.into_iter().find(|c| c.dir() == dir)
    }

    /// May the store sweeper delete objects of this class? (Nix: never, see above.)
    pub fn sweepable(self) -> bool {
        !matches!(self, Class::Nix)
    }
}

/// The publication an object belongs to: the first path component below its bucket prefix.
pub fn publication_group(key_below_prefix: &str) -> &str {
    key_below_prefix.split('/').next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factors_order_matches_importance() {
        assert!(Class::BuildTrusted.factor() < Class::BuildCi.factor());
        assert!(Class::BuildCi.factor() < Class::PullThrough.factor());
        assert!(Class::PullThrough.factor() < Class::Publication.factor());
    }

    #[test]
    fn dirs_round_trip() {
        for c in Class::ALL {
            assert_eq!(Class::from_dir(c.dir()), Some(c));
        }
    }

    #[test]
    fn publication_group_is_first_component() {
        assert_eq!(publication_group("example/2001-01-01.tar.zst"), "example");
        assert_eq!(publication_group("single"), "single");
    }
}

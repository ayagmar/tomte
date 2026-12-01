//! Lexical paths from the broker's Git tree, not paths resolved on the host.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RepoPath(String);

impl TryFrom<String> for RepoPath {
    type Error = &'static str;
    fn try_from(path: String) -> Result<Self, Self::Error> {
        if path.contains(['\\', '\0']) || path.split('/').any(|c| matches!(c, "" | "." | "..")) {
            return Err("not a canonical repo-relative path");
        }
        Ok(Self(path))
    }
}
impl RepoPath {
    fn covers(&self, other: &Self) -> bool {
        other
            .0
            .strip_prefix(&self.0)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    }
}

/// Empty declarations reserve the whole repository.
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WritePathSet(BTreeSet<RepoPath>);

pub enum TreeEdit {
    Changed(RepoPath),
    Renamed {
        source: RepoPath,
        destination: RepoPath,
    },
}
impl WritePathSet {
    pub fn new(paths: impl IntoIterator<Item = RepoPath>) -> Self {
        Self(paths.into_iter().collect())
    }
    fn covers(&self, path: &RepoPath) -> bool {
        self.0.is_empty() || self.0.iter().any(|root| root.covers(path))
    }
    /// A symlink entry is an editable Git object, but a declaration below it is an alias.
    pub fn check_roots(&self, symlinks: &BTreeSet<RepoPath>) -> Result<(), RepoPath> {
        for root in &self.0 {
            if symlinks
                .iter()
                .any(|link| link != root && link.covers(root))
            {
                return Err(root.clone());
            }
        }
        Ok(())
    }
    pub fn conflicts(&self, other: &Self) -> bool {
        self.0.is_empty()
            || other.0.is_empty()
            || self.0.iter().any(|p| other.covers(p))
            || other.0.iter().any(|p| self.covers(p))
    }
    /// Input is the trusted broker's complete tree diff, never a builder manifest.
    pub fn check_diff(&self, diff: &[TreeEdit]) -> Result<(), RepoPath> {
        let check = |p: &RepoPath| {
            if self.covers(p) {
                Ok(())
            } else {
                Err(p.clone())
            }
        };
        for edit in diff {
            match edit {
                TreeEdit::Changed(path) => check(path)?,
                TreeEdit::Renamed {
                    source,
                    destination,
                } => {
                    check(source)?;
                    check(destination)?;
                }
            }
        }
        Ok(())
    }
}

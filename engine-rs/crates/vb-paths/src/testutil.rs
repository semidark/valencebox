// Shared test fixture: a purely in-memory [`Exists`] probe so every unit test
// exercises the decision layer without touching the real filesystem.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::platform::Exists;

/// Paths seeded as "present" (`fs.existsSync` returns true only for these).
#[derive(Debug, Default, Clone)]
pub(crate) struct FakeFs {
    pub(crate) present: HashSet<PathBuf>,
}

impl FakeFs {
    pub(crate) fn with(mut self, path: PathBuf) -> Self {
        self.present.insert(path);
        self
    }
}

impl Exists for FakeFs {
    fn exists(&self, path: &Path) -> bool {
        self.present.contains(path)
    }
}

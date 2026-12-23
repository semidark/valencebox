//! [`SyncPolicy`]: the never-synced exclusion model for workspace sync.
//!
//! Oracle: `sandbox/guest/usr/local/libexec/workspace-sync.sh` passes the
//! following to unison:
//!
//! ```text
//! -ignore 'Name node_modules'
//! -ignore 'Name .git'
//! -ignore 'Name .DS_Store'
//! -ignore 'Name lost+found'
//! -ignore 'Name .valence-sync-marker'
//! -ignore 'Name .nephelemeta'
//! -ignore 'Name *.nephelemeta'
//! ```
//!
//! `Name X` in unison matches an entry named `X` at **any depth**, which is
//! why AGENTS.md states the first four are "never synced at any depth". The
//! last three are sync plumbing (the handshake marker the host share writes
//! and the guest waits for, plus unison's own metadata), not user data.
//!
//! This crate models the matching as pure data: a policy is an ordered list
//! of rules, [`SyncPolicy::classify`] walks every segment of a
//! [`RelPath`] and returns the first rule that matches (first segment wins,
//! then first rule in policy order). No glob engine: only the single-`*`
//! shapes the oracle uses are supported (see [`ExclusionRule::Glob`]).

use crate::path::RelPath;

/// One exclusion rule, in the shapes the oracle's `-ignore` flags use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExclusionRule {
    /// unison `-ignore 'Name X'`: any entry named exactly `X`, at any depth.
    Name(&'static str),
    /// A deliberately minimal glob subset: a pattern with a single leading
    /// `*` matches by suffix, a single trailing `*` matches by prefix,
    /// anything else is a literal comparison. The oracle only uses
    /// `*.nephelemeta`; real unison globs are richer (a documented gap).
    Glob(&'static str),
}

/// Why an entry is excluded from sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExclusionGroup {
    /// Never synced at any depth: guest-side tooling owns these
    /// (AGENTS.md: `node_modules`, `.git`, `.DS_Store`, `lost+found`;
    /// dependencies are installed inside the guest, never mirrored back).
    NeverSynced,
    /// Sync plumbing, not user data: the `.valence-sync-marker` handshake
    /// file and unison metadata names (`*nephelemeta`).
    SyncControl,
}

/// A matched exclusion: the rule that matched and why it excludes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Exclusion {
    pub group: ExclusionGroup,
    pub rule: ExclusionRule,
}

/// An ordered list of exclusion rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncPolicy {
    rules: Vec<(ExclusionRule, ExclusionGroup)>,
}

impl SyncPolicy {
    /// The policy the guest sync script actually runs (see module docs).
    pub fn oracle_default() -> Self {
        Self::from_rules(vec![
            (ExclusionRule::Name("node_modules"), ExclusionGroup::NeverSynced),
            (ExclusionRule::Name(".git"), ExclusionGroup::NeverSynced),
            (ExclusionRule::Name(".DS_Store"), ExclusionGroup::NeverSynced),
            (ExclusionRule::Name("lost+found"), ExclusionGroup::NeverSynced),
            (ExclusionRule::Name(".valence-sync-marker"), ExclusionGroup::SyncControl),
            (ExclusionRule::Name(".nephelemeta"), ExclusionGroup::SyncControl),
            (ExclusionRule::Glob("*.nephelemeta"), ExclusionGroup::SyncControl),
        ])
    }

    /// A custom policy; first matching rule in this order wins.
    pub fn from_rules(rules: Vec<(ExclusionRule, ExclusionGroup)>) -> Self {
        Self { rules }
    }

    /// The rules in policy order (rule, group).
    pub fn rules(&self) -> &[(ExclusionRule, ExclusionGroup)] {
        &self.rules
    }

    /// Classify a relative path: walks every segment (unison `Name` ignores
    /// match at any depth) and returns the first matching rule.
    pub fn classify(&self, path: &RelPath) -> Option<Exclusion> {
        for segment in path.segments() {
            for (rule, group) in &self.rules {
                if rule_matches(*rule, segment) {
                    return Some(Exclusion {
                        group: *group,
                        rule: *rule,
                    });
                }
            }
        }
        None
    }

    /// True when a single entry name is excluded by any rule.
    pub fn is_excluded(&self, name: &str) -> bool {
        self.rules.iter().any(|(rule, _)| rule_matches(*rule, name))
    }
}

fn rule_matches(rule: ExclusionRule, name: &str) -> bool {
    match rule {
        ExclusionRule::Name(exact) => exact == name,
        ExclusionRule::Glob(pattern) => glob_match(pattern, name),
    }
}

/// The minimal glob subset (see [`ExclusionRule::Glob`]).
fn glob_match(pattern: &str, name: &str) -> bool {
    if let Some(suffix) = pattern.strip_prefix('*') {
        return name.ends_with(suffix);
    }
    if let Some(suffix) = pattern.strip_suffix('*') {
        return name.starts_with(suffix);
    }
    pattern == name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(name: &str) -> Option<Exclusion> {
        SyncPolicy::oracle_default().classify(&RelPath::parse(name).unwrap())
    }

    #[test]
    fn never_synced_names_excluded_at_root_and_any_depth() {
        for name in [
            "node_modules",
            ".git",
            ".DS_Store",
            "lost+found",
            "src/node_modules",
            "a/b/.git",
            "deep/nested/lost+found/entries",
            ".DS_Store",
        ] {
            let exclusion = classify(name).expect("expected exclusion");
            assert_eq!(exclusion.group, ExclusionGroup::NeverSynced, "for {name:?}");
        }
    }

    #[test]
    fn sync_control_names_excluded() {
        for name in [
            ".valence-sync-marker",
            ".nephelemeta",
            "sub/dir/.nephelemeta",
            "foo.nephelemeta",
            "deep/a/b/c/foo.nephelemeta",
        ] {
            let exclusion = classify(name).expect("expected exclusion");
            assert_eq!(exclusion.group, ExclusionGroup::SyncControl, "for {name:?}");
        }
    }

    #[test]
    fn ordinary_user_paths_not_excluded() {
        for name in [
            "project.txt",
            "src/main.rs",
            "node_modules_backup",
            "git",
            "my.nephele",
            ".gitignore",
            "workspace",
        ] {
            assert_eq!(classify(name), None, "unexpected exclusion for {name:?}");
        }
    }

    #[test]
    fn root_path_never_matches() {
        assert_eq!(SyncPolicy::oracle_default().classify(&RelPath::root()), None);
    }

    #[test]
    fn first_matching_segment_wins() {
        // "node_modules" is segment 1, ".nephelemeta" segment 2: the policy
        // order within the first matching segment decides.
        let exclusion = classify("node_modules/x").unwrap();
        assert_eq!(exclusion.rule, ExclusionRule::Name("node_modules"));
    }

    #[test]
    fn glob_subset_shapes() {
        let policy = SyncPolicy::from_rules(vec![(ExclusionRule::Glob("*.tmp"), ExclusionGroup::NeverSynced)]);
        assert!(policy.is_excluded("a.tmp"));
        assert!(policy.is_excluded(".tmp"));
        assert!(!policy.is_excluded("a.txt"));
        let prefix = SyncPolicy::from_rules(vec![(ExclusionRule::Glob("tmp*"), ExclusionGroup::NeverSynced)]);
        assert!(prefix.is_excluded("tmp1"));
        assert!(!prefix.is_excluded("atmp1"));
        let bare = SyncPolicy::from_rules(vec![(ExclusionRule::Glob("*"), ExclusionGroup::NeverSynced)]);
        assert!(bare.is_excluded("anything"));
    }

    #[test]
    fn custom_policy_is_isolated() {
        let policy = SyncPolicy::from_rules(vec![(ExclusionRule::Name("only"), ExclusionGroup::SyncControl)]);
        assert!(policy.is_excluded("only"));
        assert!(!policy.is_excluded("node_modules"));
        assert!(!policy.is_excluded(".git"));
    }
}
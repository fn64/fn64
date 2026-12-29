//! Guest clock contract shared by the runtime, generator and evidence readers.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimingRevision {
    Block,
    Issue,
}

impl TimingRevision {
    pub const PLAY: Self = Self::Block;

    pub const fn name(self) -> &'static str {
        match self {
            Self::Block => "block-v3",
            Self::Issue => "issue-v2",
        }
    }

    /// Raise the version here and in `name` when the play clock changes.
    pub const fn cache_suffix(self) -> &'static [u8] {
        match self {
            Self::Block => b"\0fn64-clock-block-v3",
            Self::Issue => b"\0fn64-clock-issue-v2",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TimingRevision::{Block, Issue};

    #[test]
    fn no_artifact_of_the_first_issue_clock_matches_this_one() {
        assert!(!["block", "issue"].contains(&Issue.name()));
        assert!(![&b""[..], b"\0fn64-clock-issue-v1"].contains(&Issue.cache_suffix()));
    }

    #[test]
    fn block_artifacts_before_data_miss_timing_are_incompatible() {
        assert_ne!(Block.name(), "block");
        assert_ne!(Block.name(), "block-v2");
        assert_ne!(Block.cache_suffix(), b"\0fn64-clock-block-v2");
        assert!(!Block.cache_suffix().is_empty());
        assert_ne!(Block.cache_suffix(), Issue.cache_suffix());
    }
}

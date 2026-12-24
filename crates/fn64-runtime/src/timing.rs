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
            Self::Block => "block",
            Self::Issue => "issue-v2",
        }
    }

    /// The original keys had no timing component. Raise the issue version, here
    /// and in `name`, whenever its cycle or event rules change after play uses it.
    pub const fn cache_suffix(self) -> &'static [u8] {
        match self {
            Self::Block => b"",
            Self::Issue => b"\0fn64-clock-issue-v2",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TimingRevision::{self, Block, Issue};

    #[test]
    fn no_artifact_of_the_first_issue_clock_matches_this_one() {
        assert!(!["block", "issue"].contains(&Issue.name()));
        assert!(![&b""[..], b"\0fn64-clock-issue-v1"].contains(&Issue.cache_suffix()));
    }

    #[test]
    fn block_artifacts_keep_their_names_and_keys() {
        assert_eq!(TimingRevision::PLAY, Block);
        assert_eq!((Block.name(), Block.cache_suffix()), ("block", &b""[..]));
    }
}

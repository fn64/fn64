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
            Self::Issue => "issue",
        }
    }

    /// The original keys had no timing component.
    pub const fn cache_suffix(self) -> &'static [u8] {
        match self {
            Self::Block => b"",
            Self::Issue => b"\0fn64-clock-issue-v1",
        }
    }
}

//! What a session's CPU caches hold.

use crate::TimingRevision;

/// A session picks one when it starts and keeps it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CacheModel {
    /// RDRAM has what every cache line would, so only the tags of the
    /// instruction cache are kept. Play uses it.
    #[default]
    Coherent,
    /// The caches have their own bytes, which can differ from RDRAM as on
    /// hardware. Every word is stepped, so this is for checks and not for play.
    Exact,
}

impl CacheModel {
    /// The clock that counts such a session. Exact caches need each word to
    /// see the bus of its own cycle.
    pub const fn timing_revision(self) -> TimingRevision {
        match self {
            Self::Coherent => TimingRevision::PLAY,
            Self::Exact => TimingRevision::Issue,
        }
    }

    /// What a recording has to name. `None` for the model that every recording
    /// from before there was a choice used.
    pub const fn stamp(self) -> Option<&'static str> {
        match self {
            Self::Coherent => None,
            Self::Exact => Some("exact-v2"),
        }
    }
}

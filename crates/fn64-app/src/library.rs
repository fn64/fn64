//! The title registry and the standalone-vs-library launch policy.
//!
//! A build links its titles at compile time (Stage 8b: one linked
//! `TitleManifest`; the multi-title `fn64-pack` lane lands N). The registry is
//! the single ordered list every host reads: its length decides the
//! [`LaunchPlan`], and its rows pair each display descriptor with the host's
//! launch handle so the two can never drift apart.

/// Stable launch identity of one registered title, plus what the Library UI
/// shows for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryTitle {
    /// Stable identity key (the normalized ROM SHA-256 for linked titles).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Optional one-line detail (TV standard, port count, save chip, ...).
    pub detail: Option<String>,
}

impl LibraryTitle {
    pub fn new(id: impl Into<String>, name: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            detail,
        }
    }
}

/// The launch policy a build resolves from its registry at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchPlan {
    /// No titles registered (a content-free build): the host reports its
    /// intake contract instead of opening a window with nothing to launch.
    Empty,
    /// Exactly one title (a standalone build): launch directly into it.
    Direct {
        /// The registry index of the single title.
        index: usize,
    },
    /// Two or more titles (a library build): open the Library UI first and
    /// launch the title the player focuses.
    Library,
}

/// One registry row: the display descriptor paired with the host's launch
/// handle (`fn64-shell` uses its `TitlePlugin`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryEntry<H> {
    pub title: LibraryTitle,
    pub handle: H,
}

impl<H> RegistryEntry<H> {
    pub fn new(title: LibraryTitle, handle: H) -> Self {
        Self { title, handle }
    }
}

/// Ordered registry of every title this build can launch.
///
/// `TitleRegistry::new` traps loudly on an empty or duplicate title id, so a
/// mis-wired multi-title build can never silently launch the wrong title or
/// render a library with two identical rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleRegistry<H> {
    entries: Vec<RegistryEntry<H>>,
}

impl<H> TitleRegistry<H> {
    /// Build a registry from `entries`, trapping loudly on an empty or
    /// duplicate title id. An empty registry is valid (a content-free build);
    /// [`Self::launch_plan`] then reports [`LaunchPlan::Empty`].
    pub fn new(entries: Vec<RegistryEntry<H>>) -> Self {
        let mut seen: Vec<&str> = Vec::with_capacity(entries.len());
        for entry in &entries {
            assert!(
                !entry.title.id.is_empty(),
                "fn64-app: TitleRegistry entry {:?} has an empty title id",
                entry.title.name
            );
            assert!(
                !entry.title.name.is_empty(),
                "fn64-app: TitleRegistry entry {:?} has an empty title name",
                entry.title.id
            );
            assert!(
                !seen.contains(&entry.title.id.as_str()),
                "fn64-app: duplicate title id {:?} in the TitleRegistry",
                entry.title.id
            );
            seen.push(&entry.title.id);
        }
        Self { entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[RegistryEntry<H>] {
        &self.entries
    }

    pub fn get(&self, index: usize) -> Option<&RegistryEntry<H>> {
        self.entries.get(index)
    }

    /// The registry index of the title with this id, if registered.
    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.title.id == id)
    }

    /// Resolve the startup launch policy from the registry's size.
    pub fn launch_plan(&self) -> LaunchPlan {
        match self.entries.len() {
            0 => LaunchPlan::Empty,
            1 => LaunchPlan::Direct { index: 0 },
            _ => LaunchPlan::Library,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, name: &str) -> RegistryEntry<()> {
        RegistryEntry::new(LibraryTitle::new(id, name, None), ())
    }

    #[test]
    fn registry_launch_plan_is_empty_direct_or_library_by_size() {
        assert_eq!(TitleRegistry::<()>::new(vec![]).launch_plan(), LaunchPlan::Empty);
        assert_eq!(
            TitleRegistry::new(vec![entry("a", "Title A")]).launch_plan(),
            LaunchPlan::Direct { index: 0 }
        );
        let two = TitleRegistry::new(vec![entry("a", "Title A"), entry("b", "Title B")]);
        assert_eq!(two.launch_plan(), LaunchPlan::Library);
        assert_eq!(two.len(), 2);
        assert!(!two.is_empty());
        assert_eq!(two.index_of("b"), Some(1));
        assert_eq!(two.index_of("missing"), None);
        assert_eq!(two.get(1).unwrap().title.name, "Title B");
    }

    #[test]
    fn registry_traps_loudly_on_duplicate_or_empty_ids() {
        let duplicate = std::panic::catch_unwind(|| {
            TitleRegistry::new(vec![entry("same", "Title A"), entry("same", "Title B")]);
        });
        assert!(duplicate.is_err(), "duplicate ids must trap");

        let empty_id = std::panic::catch_unwind(|| {
            TitleRegistry::new(vec![entry("", "Title A")]);
        });
        assert!(empty_id.is_err(), "empty ids must trap");

        let empty_name = std::panic::catch_unwind(|| {
            TitleRegistry::new(vec![entry("a", "")]);
        });
        assert!(empty_name.is_err(), "empty names must trap");
    }
}
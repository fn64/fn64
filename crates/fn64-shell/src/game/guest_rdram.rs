//! Host read access to guest RDRAM, whichever side owns the allocation.
//!
//! Use `with_bytes` between pumps. Its exclusive borrow blocks pumping or
//! tearing down the same shell during the visit. Do not re-enter the ABI
//! directly from a visitor. Copy any bytes needed after the visit.
//!
//! The nine remaining `main.rs` calls to `bytes` (across both boot modes)
//! migrate immediately after #1080. The legacy slice cannot enforce this scope.

#[cfg(fn64_game_linked)]
pub(super) struct GuestRdram(Vec<u8>);

#[cfg(fn64_game_linked)]
impl GuestRdram {
    pub fn shell_owned(rdram: Vec<u8>) -> Self {
        Self(rdram)
    }

    pub fn with_bytes<R>(&mut self, visit: impl for<'read> FnOnce(&'read [u8]) -> R) -> R {
        visit(&self.0)
    }

    /// Deprecated until the post-#1080 migration. Use [`Self::with_bytes`].
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

/// The allocation `fn64-session` handed to this thread's ABI. Not `Send`: the
/// ABI registration it reads is thread-local.
#[cfg(not(fn64_game_linked))]
pub(super) struct GuestRdram(std::marker::PhantomData<*const ()>);

#[cfg(not(fn64_game_linked))]
impl GuestRdram {
    /// Call only after the session started: the ABI must own guest RDRAM.
    pub fn abi_owned() -> Self {
        Self(std::marker::PhantomData)
    }

    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "runtime callers migrate after #1080")
    )]
    pub fn with_bytes<R>(&mut self, visit: impl for<'read> FnOnce(&'read [u8]) -> R) -> R {
        fn64_abi::with_registered_physical_rdram_read(|rdram| rdram.with_storage_bytes(visit))
            .expect("fn64-session registers guest RDRAM before the shell reads it")
    }

    /// Deprecated until the post-#1080 migration. Use [`Self::with_bytes`].
    pub fn bytes(&self) -> &[u8] {
        fn64_abi::with_registered_physical_rdram_read(|rdram| {
            let len = rdram.len();
            // SAFETY: Registration covers len bytes until ABI teardown. Legacy
            // callers on the sole emulation thread must finish reading before
            // any guest/device work resumes or the session is torn down.
            unsafe { std::slice::from_raw_parts(rdram.as_mut_ptr().cast_const(), len) }
        })
        .expect("fn64-session registers guest RDRAM before the shell reads it")
    }
}

#[cfg(test)]
mod tests {
    use super::GuestRdram;

    #[cfg(fn64_game_linked)]
    #[test]
    fn linked_visit_can_retain_an_owned_copy() {
        let mut rdram = GuestRdram::shell_owned(vec![1, 2, 3, 4]);
        let copy = rdram.with_bytes(|bytes| bytes[1..3].to_vec());
        rdram.0.fill(0);
        drop(rdram);
        assert_eq!(copy, [2, 3]);
    }

    #[cfg(not(fn64_game_linked))]
    #[test]
    #[should_panic(expected = "fn64-session registers guest RDRAM")]
    fn visit_requires_a_live_registration() {
        GuestRdram::abi_owned().with_bytes(|_| ());
    }

    #[cfg(not(fn64_game_linked))]
    #[test]
    fn owned_copy_survives_guest_steps_and_teardown() {
        const WORD: usize = 0x10_0000;
        let mut image = vec![0; 0x2000];
        image[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        image[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        image[0x3b..0x3f].copy_from_slice(b"NTSE");
        // Synthetic loop from perf/tests.rs increments the word at 0x8010_0000.
        let code = [0x3c08_8010u32, 0x2529_0001, 0xad09_0000, 0x0800_0101, 0];
        for (slot, word) in image[0x1000..].chunks_exact_mut(4).zip(code) {
            slot.copy_from_slice(&word.to_be_bytes());
        }
        let guest = super::super::test_game::discover(&image, Default::default())
            .unwrap()
            .install();
        fn64_session::configure_interactive_observation();
        guest.start(Default::default()).unwrap();
        let mut rdram = GuestRdram::abi_owned();
        let before = rdram.with_bytes(|bytes| {
            assert_eq!(bytes.len(), fn64_runtime::rdram::DEFAULT_RDRAM_SIZE);
            bytes[WORD..WORD + 4].to_vec()
        });
        for _ in 0..8 {
            assert!(fn64_abi::run_one_step());
        }
        let after = rdram.with_bytes(|bytes| bytes[WORD..WORD + 4].to_vec());
        let _ = fn64_abi::teardown_and_reset_session();
        assert!(fn64_abi::with_registered_physical_rdram_read(|_| ()).is_none());
        assert_eq!(before, [0; 4]);
        assert_ne!(after, before);
    }
}

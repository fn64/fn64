//! Host read access to guest RDRAM, whichever side owns the allocation.

#[cfg(fn64_game_linked)]
pub(super) struct GuestRdram(Vec<u8>);

#[cfg(fn64_game_linked)]
impl GuestRdram {
    pub fn shell_owned(rdram: Vec<u8>) -> Self {
        Self(rdram)
    }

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

    /// Storage-order physical RDRAM, read between guest pumps.
    pub fn bytes(&self) -> &[u8] {
        fn64_abi::with_registered_physical_rdram_read(|rdram| {
            let len = rdram.len();
            // SAFETY: the ABI keeps this allocation, `len` bytes of physical
            // RDRAM, at a stable address until its teardown, which outlives
            // the shell's last read. `fn64-emu` is the only thread that runs
            // guest or device work, and the shell borrows only between pumps.
            unsafe { std::slice::from_raw_parts(rdram.as_mut_ptr().cast_const(), len) }
        })
        .expect("fn64-session registers guest RDRAM before the shell reads it")
    }
}

//! What a load, a store or a `CACHE` reaches.
//!
//! The semantic kernel is written once over it and compiled twice. Play has the
//! copy for [`Rdram`], whose methods these are, and pays nothing for the other
//! one (see `Interp::straight` in [`crate::semantic`]). Only a run that asked for
//! exact caches steps through [`crate::primary_cache`].

use crate::cpi::{self, TurnFetch};
use crate::runtime::{DataAccessError, DataAccessKind, Rdram, RecompContext};

macro_rules! data_bus {
    (
        loads { $($load:ident($($seed:ident: $seed_ty:ty)?) -> $loaded:ty;)* }
        stores { $($store:ident($value:ty);)* }
    ) => {
        /// The data accesses of one instruction, translated and checked. A
        /// load can change a cache, so it borrows the bus as a store does.
        pub(crate) trait DataBus {
            $(fn $load(
                &mut self,
                ctx: &RecompContext,
                $($seed: $seed_ty,)?
                vaddr: u64,
            ) -> Result<$loaded, DataAccessError>;)*
            $(fn $store(
                &mut self,
                ctx: &RecompContext,
                vaddr: u64,
                value: $value,
            ) -> Result<(), DataAccessError>;)*

            fn cop1_alignment_fault_first(
                &self,
                ctx: &RecompContext,
                vaddr: u64,
                access: DataAccessKind,
                width: u64,
            ) -> bool;

            /// Run `CACHE op, vaddr`. See [`cpi::cache_instruction`] for `turn`.
            fn cache_instruction(
                &mut self,
                ctx: &mut RecompContext,
                op: u8,
                vaddr: u64,
                turn: Option<TurnFetch<'_>>,
            ) -> Result<(), DataAccessError>;
        }

        impl DataBus for Rdram<'_> {
            $(#[inline(always)]
            fn $load(
                &mut self,
                ctx: &RecompContext,
                $($seed: $seed_ty,)?
                vaddr: u64,
            ) -> Result<$loaded, DataAccessError> {
                Rdram::$load(self, ctx, $($seed,)? vaddr)
            })*
            $(#[inline(always)]
            fn $store(
                &mut self,
                ctx: &RecompContext,
                vaddr: u64,
                value: $value,
            ) -> Result<(), DataAccessError> {
                Rdram::$store(self, ctx, vaddr, value)
            })*

            #[inline(always)]
            fn cop1_alignment_fault_first(
                &self,
                ctx: &RecompContext,
                vaddr: u64,
                access: DataAccessKind,
                width: u64,
            ) -> bool {
                Rdram::cop1_alignment_fault_first(self, ctx, vaddr, access, width)
            }

            #[inline(always)]
            fn cache_instruction(
                &mut self,
                ctx: &mut RecompContext,
                op: u8,
                vaddr: u64,
                turn: Option<TurnFetch<'_>>,
            ) -> Result<(), DataAccessError> {
                cpi::cache_instruction(ctx, op, vaddr, turn)
            }
        }
    };
}

data_bus! {
    loads {
        try_load_w_translated() -> i32;
        try_load_h_translated() -> i16;
        try_load_hu_translated() -> u16;
        try_load_b_translated() -> i8;
        try_load_bu_translated() -> u8;
        try_load_wl_translated(initial: u64) -> i32;
        try_load_wr_translated(initial: u64) -> u64;
        try_load_d_translated() -> u64;
        try_load_dl_translated(initial: u64) -> u64;
        try_load_dr_translated(initial: u64) -> u64;
    }
    stores {
        try_store_w_translated(u32);
        try_store_h_translated(u32);
        try_store_b_translated(u32);
        try_store_wl_translated(u32);
        try_store_wr_translated(u32);
        try_store_d_translated(u64);
        try_store_dl_translated(u64);
        try_store_dr_translated(u64);
    }
}

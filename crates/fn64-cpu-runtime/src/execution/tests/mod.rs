    use super::*;

    #[test]
    fn unbacked_fetch_regions_require_direct_mapping_and_keep_uncached_sp_memory() {
        use UnbackedFetchRegion::{AbsentDevice, NoDevice};

        for segment in [0x8000_0000, 0xA000_0000] {
            let kseg0_sp = (segment == 0x8000_0000).then_some(NoDevice);
            for (physical, expected) in [
                (0, None),
                (0x0040_0000, None),
                (0x007F_FFFF, None),
                (0x0080_0000, Some(NoDevice)),
                (0x03FF_FFFF, Some(NoDevice)),
                (0x0400_0000, kseg0_sp),
                (0x0400_0FFC, kseg0_sp),
                (0x0400_1000, kseg0_sp),
                (0x0400_1FFF, kseg0_sp),
                (0x0400_2000, Some(NoDevice)),
                (0x0400_4338, Some(NoDevice)),
                (0x0403_FFFF, Some(NoDevice)),
                (0x0404_0000, Some(NoDevice)),
                (0x04FF_FFFF, Some(NoDevice)),
                (0x0500_0000, Some(AbsentDevice)),
                (0x0800_0000, Some(AbsentDevice)),
                (0x0FFF_FFFF, Some(AbsentDevice)),
                (0x1000_0000, None),
                (0x1FC0_0000, None),
                (0x1FFF_FFFF, None),
            ] {
                let va = segment | physical;
                assert_eq!(UnbackedFetchRegion::classify(va), expected, "{va:#010X}");
            }
        }
        for va in [
            0x0080_0000,
            0x0400_0000,
            0x6500_0000,
            0xC080_0000,
            0xC400_0000,
            0xE400_0000,
            0xE500_0000,
        ] {
            assert_eq!(UnbackedFetchRegion::classify(va), None);
        }
    }

    #[test]
    fn guarded_unmapped_transfer_never_enters_guest_exception() {
        let fault = CpuFault {
            at: ExecutionKey::new(BankId::new(1), GuestPc::new(0x8040_1200)),
            kind: CpuFaultKind::GuardedUnmappedTransfer {
                transfer_pc: GuestPc::new(0x8000_2010),
                link_register: Some(31),
                delay_slot_executed: true,
            },
        };
        let mut ctx = RecompContext::new();
        assert_eq!(fault.enter_exception(&mut ctx), None);
        let msg = fault.to_string();
        assert!(msg.contains("stagea:guarded-unmapped-exit 0x80401200"), "{msg}");
        assert!(msg.contains("0x80002010"), "{msg}");
        assert!(msg.contains("link_register=Some(31)"), "{msg}");
        assert!(msg.contains("delay_slot_executed=true"), "{msg}");
    }

    #[test]
    fn generated_lane_post_steps_return_at_an_opened_interrupt_window() {
        let bank = BankId::new(0x1234);
        let resume = GuestPc::new(0x8000_1004);
        let key = ExecutionKey::new(bank, resume);
        let budget = InstructionBudget::new(32).unwrap();

        crate::runtime::request_interrupt_window_boundary();
        assert_eq!(
            post_straight_instruction_exit(bank, resume, 1, budget, true),
            Some(BlockExit::Checkpoint(key))
        );
        assert_eq!(post_straight_instruction_exit(bank, resume, 2, budget, true), None);

        // A runner at its artifact edge keeps its proven transfer; the request
        // waits for the next boundary.
        crate::runtime::request_interrupt_window_boundary();
        assert_eq!(post_straight_instruction_exit(bank, resume, 1, budget, false), None);
        // The dispatcher serves it at its next loop turn, where it can pin the
        // transfer's provenance before the checkpoint.
        assert_eq!(
            finalize_executable_write_exit(bank, BlockExit::Transfer(key)),
            BlockExit::Transfer(key)
        );
        assert!(crate::runtime::take_interrupt_window_boundary());

        let resolve = BlockExit::ResolveTransfer {
            source_bank: bank,
            target_pc: resume,
        };
        crate::runtime::request_interrupt_window_boundary();
        assert_eq!(finalize_executable_write_exit(bank, resolve), resolve);
        assert!(crate::runtime::take_interrupt_window_boundary());
    }

    #[cfg(feature = "diagnostic-targeted-checkpoint")]
    #[test]
    fn diagnostic_straight_checkpoint_is_bank_qualified_persistent_and_receipted() {
        let bank = BankId::new(0x1234);
        let other_bank = BankId::new(0x5678);
        let resume = GuestPc::new(0x8011_81bc);
        let target = DiagnosticStraightInstructionCheckpoint::new(ExecutionKey::new(bank, resume));
        let budget = InstructionBudget::new(32).unwrap();

        assert_eq!(set_diagnostic_straight_instruction_checkpoint(None), None);
        assert_eq!(take_diagnostic_straight_instruction_checkpoint_hit(), None);
        assert_eq!(
            set_diagnostic_straight_instruction_checkpoint(Some(target)),
            None
        );
        assert_eq!(
            post_straight_instruction_exit(other_bank, resume, 1, budget, true),
            None
        );
        assert_eq!(
            post_straight_instruction_exit(
                bank,
                GuestPc::new(resume.get() + 4),
                2,
                budget,
                true,
            ),
            None
        );
        assert_eq!(
            post_straight_instruction_exit(bank, resume, 3, budget, false),
            None
        );
        assert_eq!(
            post_straight_instruction_exit(bank, resume, 3, budget, true),
            Some(BlockExit::Checkpoint(target.resume()))
        );
        assert_eq!(
            take_diagnostic_straight_instruction_checkpoint_hit(),
            Some(target)
        );

        assert_eq!(
            post_straight_instruction_exit(bank, resume, 1, budget, true),
            Some(BlockExit::Checkpoint(target.resume()))
        );
        assert_eq!(
            take_diagnostic_straight_instruction_checkpoint_hit(),
            Some(target)
        );
        assert_eq!(
            set_diagnostic_straight_instruction_checkpoint(None),
            Some(target)
        );
    }

    #[cfg(feature = "diagnostic-targeted-checkpoint")]
    #[test]
    #[should_panic(
        expected = "diagnostic straight-instruction checkpoint hit was not consumed before the target recurred"
    )]
    fn diagnostic_straight_checkpoint_rejects_an_overwritten_hit() {
        let target = DiagnosticStraightInstructionCheckpoint::new(ExecutionKey::new(
            BankId::new(0x1234),
            GuestPc::new(0x8011_81bc),
        ));
        set_diagnostic_straight_instruction_checkpoint(Some(target));
        let budget = InstructionBudget::new(1).unwrap();
        assert_eq!(
            post_straight_instruction_exit(
                target.resume().bank,
                target.resume().pc,
                1,
                budget,
                true,
            ),
            Some(BlockExit::Checkpoint(target.resume()))
        );
        let _ = post_straight_instruction_exit(
            target.resume().bank,
            target.resume().pc,
            1,
            budget,
            true,
        );
    }

mod programs;
use programs::mapped_observation_bank;

    #[test]
    fn generated_runner_runtime_receipts_preserve_v1_and_issue_source_complete_v2() {
        let v1 = generated_runner_runtime_source_receipt_v1();
        assert_eq!(v1.schema(), GENERATED_RUNNER_RUNTIME_SOURCE_SCHEMA_V1);
        assert_ne!(v1.source_sha256(), [0; 32]);
        assert_eq!(v1, generated_runner_runtime_source_receipt_v1());

        let v2 = generated_runner_runtime_source_receipt_v2();
        assert_eq!(v2.schema(), GENERATED_RUNNER_RUNTIME_SOURCE_SCHEMA_V2);
        assert_ne!(v2.source_sha256(), [0; 32]);
        assert_ne!(v2.source_sha256(), v1.source_sha256());
        assert_eq!(v2, generated_runner_runtime_source_receipt_v2());
        assert!(v2.typed_rdram());
        assert!(v2.typed_mmio());
        assert!(v2.typed_host_boundaries());
    }

    #[test]
    fn precompiled_image_admission_hashes_live_architectural_bytes_and_fails_closed() {
        let words = [0x3c1a_8003u32, 0x275a_6790, 0x0340_0008, 0];
        let expected: [u8; 32] = Sha256::digest(
            words
                .iter()
                .flat_map(|word| word.to_be_bytes())
                .collect::<Vec<_>>(),
        )
        .into();
        let mut storage = vec![0u8; 0x200];
        let mut mem = Rdram::new(&mut storage);
        for (index, word) in words.into_iter().enumerate() {
            mem.store_w(0xffff_ffff_8000_0180 + index as u64 * 4, word);
        }
        let bank = BankId::new(0x1234);
        assert_eq!(
            verify_precompiled_image(bank, GuestPc::new(0x8000_0180), 16, expected, &mem),
            Ok(())
        );

        mem.store_w(0xffff_ffff_8000_018c, 1);
        let miss = verify_precompiled_image(bank, GuestPc::new(0x8000_0180), 16, expected, &mem)
            .unwrap_err();
        assert_eq!(miss.expected_bank, bank);
        assert_ne!(miss.actual_sha256, miss.expected_sha256);
        assert!(miss
            .to_string()
            .starts_with("AotMiss for bank:0000000000001234"));
    }

    #[test]
    fn instruction_admission_ignores_neighbors_and_fails_before_a_changed_word() {
        let mut storage = vec![0u8; 0x200];
        let mut mem = Rdram::new(&mut storage);
        let pc = GuestPc::new(0x8000_0180);
        let bank = BankId::new(0x5678);
        mem.store_w(0xffff_ffff_8000_017c, 0xdead_beef);
        mem.store_w(0xffff_ffff_8000_0180, 0x2402_0001);
        mem.store_w(0xffff_ffff_8000_0184, 0xcafe_babe);
        assert_eq!(
            verify_precompiled_instruction_word(bank, pc, 0x2402_0001, &mem),
            Ok(())
        );

        mem.store_w(0xffff_ffff_8000_0180, 0x2402_0002);
        let miss = verify_precompiled_instruction_word(bank, pc, 0x2402_0001, &mem)
            .expect_err("changed fetched word must fail closed");
        assert_eq!(miss.expected_bank, bank);
        assert_eq!(miss.va_start, pc);
        assert_eq!(miss.byte_len, 4);
        assert_ne!(miss.actual_sha256, miss.expected_sha256);
    }

    #[test]
    fn synchronous_exception_entry_sets_epc_bd_exl_cause_and_vector() {
        let bank = BankId::new(7);
        let mut ctx = RecompContext::new();
        ctx.cop0_cause = 0x0000_0100; // preserve an unrelated pending bit
        let fault = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_1004)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::Breakpoint,
                epc: GuestPc::new(0x8000_1000),
                branch_delay: true,
                instruction_code: 7,
                bad_vaddr: None,
                coprocessor: None,
            },
        };

        assert_eq!(
            fault.enter_exception(&mut ctx),
            Some(GuestPc::new(0x8000_0180))
        );
        assert_eq!(ctx.cop0_epc, 0xffff_ffff_8000_1000);
        assert_ne!(ctx.cop0_status & (1 << 1), 0);
        assert_ne!(ctx.cop0_cause & (1 << 31), 0);
        assert_eq!((ctx.cop0_cause >> 2) & 0x1F, 9);
        assert_ne!(ctx.cop0_cause & 0x100, 0);
    }

    #[test]
    fn floating_point_exception_enters_general_vector_with_exc_code_15() {
        let bank = BankId::new(0xF1);
        let mut ctx = RecompContext::new();
        let fault = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_1804)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::FloatingPoint,
                epc: GuestPc::new(0x8000_1800),
                branch_delay: true,
                instruction_code: 0,
                bad_vaddr: None,
                coprocessor: None,
            },
        };

        assert_eq!(
            fault.enter_exception(&mut ctx),
            Some(GuestPc::new(0x8000_0180))
        );
        assert_eq!(ctx.cop0_epc, 0xffff_ffff_8000_1800);
        assert_eq!((ctx.cop0_cause >> 2) & 0x1f, 15);
        assert_ne!(ctx.cop0_cause & (1 << 31), 0);
        assert_ne!(ctx.cop0_status & (1 << 1), 0);
    }

    #[test]
    fn nested_exception_preserves_first_epc_bd_and_bev_selects_boot_vector() {
        let bank = BankId::new(8);
        let mut ctx = RecompContext::new();
        ctx.cop0_status = (1 << 1) | (1 << 22); // EXL + BEV
        ctx.cop0_epc = 0x8000_2000;
        ctx.cop0_cause = 1 << 31;
        let nested = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_3000)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::Syscall,
                epc: GuestPc::new(0x8000_3000),
                branch_delay: false,
                instruction_code: 0,
                bad_vaddr: None,
                coprocessor: None,
            },
        };

        assert_eq!(
            nested.enter_exception(&mut ctx),
            Some(GuestPc::new(0xBFC0_0380))
        );
        assert_eq!(ctx.cop0_epc, 0x8000_2000);
        assert_ne!(ctx.cop0_cause & (1 << 31), 0);
        assert_eq!((ctx.cop0_cause >> 2) & 0x1F, 8);
    }

    #[test]
    fn address_exception_commits_badvaddr_and_architectural_cause_code() {
        let bank = BankId::new(9);
        let mut ctx = RecompContext::new();
        let fault = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_4000)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::AddressErrorLoad,
                epc: GuestPc::new(0x8000_4000),
                branch_delay: false,
                instruction_code: 0,
                bad_vaddr: Some(0x8000_0001),
                coprocessor: None,
            },
        };

        assert_eq!(
            fault.enter_exception(&mut ctx),
            Some(GuestPc::new(0x8000_0180))
        );
        assert_eq!(ctx.cop0_badvaddr, 0x8000_0001);
        assert_eq!(ctx.cop0_epc, 0xffff_ffff_8000_4000);
        assert_eq!((ctx.cop0_cause >> 2) & 0x1F, 4);
        assert_eq!(ctx.cop0_cause & (1 << 31), 0);
    }

    #[test]
    fn tlb_refill_commits_translation_registers_and_selects_refill_vector() {
        let bank = BankId::new(0x71);
        let mut ctx = RecompContext::new();
        ctx.cop0_context = 0x1234_5678_ab80_0000;
        ctx.cop0_entry_hi = 0x0000_0042;
        let fault = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_4000)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::TlbRefillLoad,
                epc: GuestPc::new(0x8000_4000),
                branch_delay: false,
                instruction_code: 0,
                bad_vaddr: Some(0x1234_5678),
                coprocessor: None,
            },
        };

        assert_eq!(
            fault.enter_exception(&mut ctx),
            Some(GuestPc::new(0x8000_0000))
        );
        assert_eq!(ctx.cop0_badvaddr, 0x1234_5678);
        assert_eq!(ctx.cop0_context, 0x1234_5678_ab89_1a20);
        assert_eq!(ctx.cop0_entry_hi, 0x1234_4042);
        assert_eq!((ctx.cop0_cause >> 2) & 0x1f, 2);

        let mut bev_ctx = RecompContext::new();
        bev_ctx.cop0_status = 1 << 22;
        assert_eq!(
            fault.enter_exception(&mut bev_ctx),
            Some(GuestPc::new(0xbfc0_0200))
        );
    }

    /// The VR4300 PC is 64 bits; a 32-bit kseg0/kseg1 PC is its sign
    /// extension, so with Status.KX=1 it stays in unmapped ckseg0/ckseg1
    /// (VR4300 User's Manual, 64-bit kernel address space). A zero-extended
    /// PC would instead be an xkuseg address and take a TLB refill (#404).
    #[test]
    fn extended_kernel_fetch_of_a_kseg0_or_kseg1_pc_is_unmapped() {
        const STATUS_KX: u32 = 1 << 7;
        const WORD: u32 = 0x2402_0001; // addiu $v0,$zero,1
        let bank = BankId::new(0x404);
        let mut catalog = crate::PhysicalCodeCatalog::new();
        catalog
            .register(crate::PhysicalCodeBank::new(bank, 0x0000_0400, vec![WORD]).unwrap())
            .unwrap();
        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        ctx.cop0_status = STATUS_KX;
        for pc in [0x8000_0400, 0xa000_0400] {
            let site = crate::InstructionFetchSite::primary(GuestPc::new(pc));
            let fetched = crate::fetch_instruction(&catalog, &ctx, bank, site)
                .unwrap_or_else(|fault| panic!("KX=1 fetch at {pc:#x} faulted: {fault:?}"));
            assert_eq!(fetched.word, WORD);
            assert_eq!(fetched.virtual_pc, GuestPc::new(pc));
        }

        // A kuseg PC is still mapped: with no TLB entry it takes the XTLB refill.
        let site = crate::InstructionFetchSite::primary(GuestPc::new(0x0000_0400));
        let fault = crate::fetch_instruction(&catalog, &ctx, bank, site).unwrap_err();
        assert!(matches!(
            fault.kind,
            CpuFaultKind::Exception {
                exception: CpuException::XTlbRefillLoad,
                bad_vaddr: Some(0x400),
                ..
            }
        ));
    }

    /// The AdEL an unaligned branch target raises (execution/program.rs) commits
    /// the sign-extended BadVAddr, matching n64-systemtest `UnalignedJump`
    /// (KX=0: ExceptPC = BadVAddr = `addr as i32 as u64`).
    #[test]
    fn unaligned_branch_target_commits_a_sign_extended_bad_vaddr() {
        let fault = CpuFault::instruction_address_error(ExecutionKey::new(
            BankId::new(0x406),
            GuestPc::new(0x8000_0402),
        ));
        assert!(matches!(
            fault.kind,
            CpuFaultKind::Exception {
                bad_vaddr: Some(0xffff_ffff_8000_0402),
                ..
            }
        ));
        let mut ctx = RecompContext::new();
        assert_eq!(fault.enter_exception(&mut ctx), Some(GuestPc::new(0x8000_0180)));
        assert_eq!(ctx.cop0_badvaddr, 0xffff_ffff_8000_0402);
        assert_eq!(ctx.cop0_epc, 0xffff_ffff_8000_0402);
    }

    /// In 32-bit kernel mode (KX=0) a TLB miss on a kseg2 PC commits the
    /// sign-extended address: BadVAddr, XContext.R/BadVPN2 and EntryHi.R/VPN2
    /// see VA[63:62] = 0b11 and VA[39:32] = 0xff. Context sees VA[31:13] only.
    #[test]
    fn kx0_kseg2_fetch_miss_commits_sign_extended_translation_state() {
        let bank = BankId::new(0x407);
        let catalog = crate::PhysicalCodeCatalog::new();
        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        ctx.cop0_entry_hi = 0x51;
        let site = crate::InstructionFetchSite::primary(GuestPc::new(0xc000_4000));
        let fault = crate::fetch_instruction(&catalog, &ctx, bank, site).unwrap_err();
        assert!(matches!(
            fault.kind,
            CpuFaultKind::Exception {
                exception: CpuException::TlbRefillLoad,
                bad_vaddr: Some(0xffff_ffff_c000_4000),
                ..
            }
        ));
        assert_eq!(fault.enter_exception(&mut ctx), Some(GuestPc::new(0x8000_0000)));
        assert_eq!(ctx.cop0_badvaddr, 0xffff_ffff_c000_4000);
        assert_eq!(ctx.cop0_epc, 0xffff_ffff_c000_4000);
        assert_eq!(ctx.cop0_entry_hi, 0xc000_00ff_c000_4051);
        assert_eq!(ctx.cop0_context, 0x0060_0020);
        assert_eq!(ctx.cop0_xcontext, 0x0000_0001_ffe0_0020);
    }

    /// An unaligned 32-bit kseg0 PC reports its sign-extended BadVAddr.
    #[test]
    fn unaligned_kseg0_fetch_reports_a_sign_extended_bad_vaddr() {
        let bank = BankId::new(0x405);
        let catalog = crate::PhysicalCodeCatalog::new();
        let ctx = RecompContext::new();
        let site = crate::InstructionFetchSite::primary(GuestPc::new(0x8000_0402));
        let fault = crate::fetch_instruction(&catalog, &ctx, bank, site).unwrap_err();
        assert!(matches!(
            fault.kind,
            CpuFaultKind::Exception {
                exception: CpuException::AddressErrorLoad,
                bad_vaddr: Some(0xffff_ffff_8000_0402),
                ..
            }
        ));
    }

    #[test]
    fn xtlb_refill_commits_full_translation_state_and_selects_extended_vector() {
        const BAD_VADDR: u64 = 0x4000_0088_7654_2040;
        let bank = BankId::new(0x73);
        let fault = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_4000)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::XTlbRefillLoad,
                epc: GuestPc::new(0x8000_4000),
                branch_delay: false,
                instruction_code: 0,
                bad_vaddr: Some(BAD_VADDR),
                coprocessor: None,
            },
        };

        let mut ctx = RecompContext::new();
        ctx.cop0_context = 0x1234_5678_ab80_0000;
        ctx.cop0_xcontext = 0x1234_5678_0000_0000;
        ctx.cop0_entry_hi = 0x51;
        assert_eq!(
            fault.enter_exception(&mut ctx),
            Some(GuestPc::new(0x8000_0080))
        );
        assert_eq!(ctx.cop0_badvaddr, BAD_VADDR);
        assert_eq!(ctx.cop0_context & !0x007f_ffff, 0x1234_5678_ab80_0000);
        assert_eq!(
            ctx.cop0_context & 0x007f_fff0,
            (BAD_VADDR >> 9) & 0x007f_fff0
        );
        assert_eq!(
            ctx.cop0_xcontext & 0xffff_fffe_0000_0000,
            0x1234_5678_0000_0000 & 0xffff_fffe_0000_0000
        );
        assert_eq!((ctx.cop0_xcontext >> 31) & 0b11, BAD_VADDR >> 62);
        assert_eq!(
            (ctx.cop0_xcontext >> 4) & 0x07ff_ffff,
            (BAD_VADDR >> 13) & 0x07ff_ffff
        );
        assert_eq!(
            ctx.cop0_entry_hi,
            (BAD_VADDR & 0xc000_00ff_ffff_e000) | 0x51
        );
        assert_eq!((ctx.cop0_cause >> 2) & 0x1f, 2);

        let mut bev_ctx = RecompContext::new();
        bev_ctx.cop0_status = 1 << 22;
        assert_eq!(
            fault.enter_exception(&mut bev_ctx),
            Some(GuestPc::new(0xbfc0_0280))
        );

        let mut nested = RecompContext::new();
        nested.cop0_status = 1 << 1;
        nested.cop0_epc = 0x8000_1234;
        assert_eq!(
            fault.enter_exception(&mut nested),
            Some(GuestPc::new(0x8000_0180))
        );
        assert_eq!(nested.cop0_epc, 0x8000_1234);
        assert_eq!(nested.cop0_badvaddr, BAD_VADDR);
    }

    #[test]
    fn an_address_error_writes_the_registers_a_tlb_exception_does() {
        const BAD_VADDR: u64 = 0x9000_0001_0000_0040;
        let bank = BankId::new(0x74);
        let mut ctx = RecompContext::new();
        ctx.cop0_context = 0xabcd_1234;
        ctx.cop0_xcontext = 0x1234_5678_9abc_def0;
        ctx.cop0_entry_hi = 0x4000_0042;
        let fault = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_4000)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::AddressErrorStore,
                epc: GuestPc::new(0x8000_4000),
                branch_delay: false,
                instruction_code: 0,
                bad_vaddr: Some(BAD_VADDR),
                coprocessor: None,
            },
        };

        assert_eq!(
            fault.enter_exception(&mut ctx),
            Some(GuestPc::new(0x8000_0180))
        );
        assert_eq!(ctx.cop0_badvaddr, BAD_VADDR);
        assert_eq!(ctx.cop0_context, 0xab80_0000);
        assert_eq!(ctx.cop0_xcontext, 0x1234_5679_0080_0000);
        assert_eq!(ctx.cop0_entry_hi, 0x8000_0001_0000_0042);
        assert_eq!((ctx.cop0_cause >> 2) & 0x1f, 5);
    }

    #[test]
    fn invalid_modified_and_nested_refill_use_the_common_vector() {
        let bank = BankId::new(0x72);
        for (exception, expected_code) in [
            (CpuException::TlbInvalidStore, 3),
            (CpuException::TlbModified, 1),
        ] {
            let mut ctx = RecompContext::new();
            let fault = CpuFault {
                at: ExecutionKey::new(bank, GuestPc::new(0x8000_5000)),
                kind: CpuFaultKind::Exception {
                    exception,
                    epc: GuestPc::new(0x8000_5000),
                    branch_delay: false,
                    instruction_code: 0,
                    bad_vaddr: Some(0x0040_0000),
                    coprocessor: None,
                },
            };
            assert_eq!(
                fault.enter_exception(&mut ctx),
                Some(GuestPc::new(0x8000_0180))
            );
            assert_eq!((ctx.cop0_cause >> 2) & 0x1f, expected_code);
        }

        let mut nested = RecompContext::new();
        nested.cop0_status = 1 << 1;
        nested.cop0_epc = 0x8000_1234;
        let refill = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_6000)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::TlbRefillStore,
                epc: GuestPc::new(0x8000_6000),
                branch_delay: false,
                instruction_code: 0,
                bad_vaddr: Some(0xc001_2345),
                coprocessor: None,
            },
        };
        assert_eq!(
            refill.enter_exception(&mut nested),
            Some(GuestPc::new(0x8000_0180))
        );
        assert_eq!(nested.cop0_epc, 0x8000_1234);
        assert_eq!(nested.cop0_badvaddr, 0xc001_2345);
    }

    #[test]
    fn nested_address_exception_updates_badvaddr_without_replacing_epc_or_bd() {
        let bank = BankId::new(10);
        let mut ctx = RecompContext::new();
        ctx.cop0_status = 1 << 1;
        ctx.cop0_epc = 0x8000_5000;
        ctx.cop0_cause = 1 << 31;
        let fault = CpuFault {
            at: ExecutionKey::new(bank, GuestPc::new(0x8000_6004)),
            kind: CpuFaultKind::Exception {
                exception: CpuException::AddressErrorStore,
                epc: GuestPc::new(0x8000_6000),
                branch_delay: true,
                instruction_code: 0,
                bad_vaddr: Some(0x8000_0002),
                coprocessor: None,
            },
        };

        assert_eq!(
            fault.enter_exception(&mut ctx),
            Some(GuestPc::new(0x8000_0180))
        );
        assert_eq!(ctx.cop0_badvaddr, 0x8000_0002);
        assert_eq!(ctx.cop0_epc, 0x8000_5000);
        assert_ne!(ctx.cop0_cause & (1 << 31), 0);
        assert_eq!((ctx.cop0_cause >> 2) & 0x1F, 5);
    }

    #[test]
    fn cause_ce_names_the_unusable_coprocessor_and_is_zero_for_the_rest() {
        let bank = BankId::new(11);
        let pc = GuestPc::new(0x8000_7000);
        for coprocessor in [0, 1, 2, 3] {
            let mut ctx = RecompContext::new();
            ctx.cop0_cause = 3 << 28;
            let fault = CpuFault {
                at: ExecutionKey::new(bank, pc),
                kind: CpuFaultKind::Exception {
                    exception: CpuException::CoprocessorUnusable,
                    epc: pc,
                    branch_delay: false,
                    instruction_code: 0,
                    bad_vaddr: None,
                    coprocessor: Some(coprocessor),
                },
            };

            assert_eq!(
                fault.enter_exception(&mut ctx),
                Some(GuestPc::new(0x8000_0180))
            );
            assert_eq!((ctx.cop0_cause >> 2) & 0x1F, 11);
            assert_eq!((ctx.cop0_cause >> 28) & 0b11, u32::from(coprocessor));
            assert_eq!(ctx.cop0_epc, 0xffff_ffff_8000_7000);
        }

        // A nested exception clears it too, and so does an interrupt.
        for status in [0, 1 << 1] {
            let mut ctx = RecompContext::new();
            ctx.cop0_status = status;
            ctx.cop0_cause = 2 << 28 | 0x300;
            let fault = CpuFault::instruction_address_error(ExecutionKey::new(bank, pc));
            fault.enter_exception(&mut ctx);
            assert_eq!(ctx.cop0_cause, 4 << 2 | 0x300);
        }
        let mut ctx = RecompContext::new();
        ctx.cop0_cause = 2 << 28 | 0x300;
        assert_eq!(enter_pending_interrupt(&mut ctx, pc), None);
        assert_eq!(ctx.cop0_cause, 2 << 28 | 0x300);
        ctx.cop0_status = 0x101;
        assert!(enter_pending_interrupt(&mut ctx, pc).is_some());
        assert_eq!(ctx.cop0_cause, 0x300);
    }

    #[test]
    fn level_sensitive_interrupt_entry_obeys_ie_im_exl_and_erl() {
        let mut ctx = RecompContext::new();
        let interrupted = GuestPc::new(0x8000_1000);
        CpuInterruptLine::RCP.set_level(&mut ctx, true);
        assert_eq!(enter_pending_interrupt(&mut ctx, interrupted), None);
        assert_ne!(ctx.cop0_cause & CpuInterruptLine::RCP.cause_bit(), 0);

        ctx.cop0_status = 1 | CpuInterruptLine::RCP.cause_bit();
        ctx.cop0_cause |= (9 << 2) | (1 << 31);
        assert_eq!(
            enter_pending_interrupt(&mut ctx, interrupted),
            Some(GuestPc::new(0x8000_0180))
        );
        assert_eq!(ctx.cop0_epc, interrupted.sign_extended());
        assert_ne!(ctx.cop0_status & (1 << 1), 0);
        assert_eq!((ctx.cop0_cause >> 2) & 0x1F, 0);
        assert_eq!(ctx.cop0_cause & (1 << 31), 0);
        assert_ne!(ctx.cop0_cause & CpuInterruptLine::RCP.cause_bit(), 0);

        assert_eq!(enter_pending_interrupt(&mut ctx, interrupted), None);
        CpuInterruptLine::RCP.set_level(&mut ctx, false);
        assert_eq!(ctx.cop0_cause & CpuInterruptLine::RCP.cause_bit(), 0);
    }

    const VA: GuestPc = GuestPc::new(0x8000_1000);

    fn bank(id: u64, words: &[u32]) -> CodeBank {
        CodeBank::new(BankId::new(id), VA, words.to_vec()).unwrap()
    }

    fn instruction_entry_lo(physical_page: u32, valid: bool) -> u32 {
        ((physical_page >> 6) & 0x03ff_ffc0) | 1 | ((valid as u32) << 1) | (1 << 2)
    }

    fn map_instruction_pair(
        ctx: &mut RecompContext,
        virtual_pair: u32,
        even_physical: u32,
        odd_physical: u32,
        odd_valid: bool,
    ) {
        ctx.tlb_entries.write(
            0,
            crate::runtime::TlbEntryRaw {
                page_mask: 0,
                entry_hi: u64::from(virtual_pair & 0xffff_e000),
                entry_lo0: instruction_entry_lo(even_physical, true),
                entry_lo1: instruction_entry_lo(odd_physical, odd_valid),
            },
        );
    }

    fn first_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        ctx.set_r32(2, 1);
        BlockRun::new(BlockExit::Yield(entry), 1)
    }

    fn second_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        ctx.set_r32(2, 2);
        BlockRun::new(BlockExit::Yield(entry), 1)
    }

    fn catalog_dispatch_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        if entry.pc == VA {
            return BlockRun::new(
                BlockExit::ResolveCall {
                    source_bank: entry.bank,
                    target_pc: GuestPc::new(VA.get() + 4),
                    resume: ExecutionKey::new(entry.bank, GuestPc::new(VA.get() + 8)),
                },
                1,
            );
        }
        BlockRun::new(BlockExit::Yield(entry), 1)
    }

    fn catalog_dispatch_host(_ctx: &mut RecompContext, _mem: &mut Rdram<'_>) {}

    fn catalog_budget_runner(
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        ctx.set_r32(2, budget.get().try_into().unwrap());
        BlockRun::new(BlockExit::Yield(entry), budget.get())
    }

    fn catalog_test_program(
        id: BankId,
        runner: GeneratedBankFn,
        artifact_byte: u8,
    ) -> BlockProgram {
        let mut program = BlockProgram::new();
        program
            .register(
                CodeBank::new(id, VA, vec![0, 0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    id,
                    runner,
                    ProgramArtifactIdentity::new([artifact_byte; 32]),
                ),
            )
            .unwrap();
        program
    }

    #[test]
    fn catalog_block_program_captures_canonical_evidence_and_fixed_execution() {
        let id = BankId::new(0xc001);
        let entry = ExecutionKey::new(id, VA);
        let budget = InstructionBudget::new(2).unwrap();
        let program = catalog_test_program(id, first_runner, 0x11);
        let expected_evidence = program.evidence_snapshot();
        let catalog = CatalogBlockProgramV1::new(program, entry, budget).unwrap();

        assert_eq!(catalog.entry(), entry);
        assert_eq!(catalog.budget(), budget);
        assert_eq!(catalog.evidence(), &expected_evidence);
        assert_eq!(catalog.identity(), expected_evidence.identity);
        assert_eq!(catalog.build_receipt(), static_execution_build_receipt());
        assert!(catalog.reserves_bank(id));
        assert!(!catalog.reserves_bank(BankId::new(0xc0ff)));
        assert_eq!(catalog.resolve_entry(VA).unwrap(), entry);
        assert_eq!(catalog.resolve_transfer(id, VA).unwrap(), entry);

        let mut storage = [];
        let mut memory = Rdram::new(&mut storage);
        let mut context = RecompContext::new();
        assert_eq!(catalog.run(&mut context, &mut memory).instructions, 1);
        assert_eq!(context.r_u32(2), 1);
        assert_eq!(catalog.copy_execution_destinations()[0].destination, entry);
    }

    #[test]
    fn catalog_block_program_rejects_unadmitted_entry_and_unidentified_runner() {
        let id = BankId::new(0xc002);
        let hole = ExecutionKey::new(id, GuestPc::new(VA.get() + 8));
        assert!(matches!(
            CatalogBlockProgramV1::new(
                catalog_test_program(id, first_runner, 0x22),
                hole,
                InstructionBudget::new(2).unwrap(),
            ),
            Err(CatalogBlockProgramErrorV1::EntryNotAdmitted(CpuFault {
                kind: CpuFaultKind::UnmappedPc { .. },
                ..
            }))
        ));

        let mut unidentified = BlockProgram::new();
        unidentified
            .register(
                CodeBank::new(id, VA, vec![0]).unwrap(),
                GeneratedBankRunner::new(id, first_runner),
            )
            .unwrap();
        assert!(matches!(
            CatalogBlockProgramV1::new(
                unidentified,
                ExecutionKey::new(id, VA),
                InstructionBudget::new(2).unwrap(),
            ),
            Err(CatalogBlockProgramErrorV1::MissingRunnerArtifactIdentity { bank })
                if bank == id
        ));
    }

    #[test]
    fn catalog_block_program_replacement_is_validated_before_installation() {
        let first = BankId::new(0xc003);
        let second = BankId::new(0xc004);
        let budget = InstructionBudget::new(2).unwrap();
        let mut catalog = CatalogBlockProgramV1::new(
            catalog_test_program(first, first_runner, 0x33),
            ExecutionKey::new(first, VA),
            budget,
        )
        .unwrap();
        let first_identity = catalog.identity();

        assert!(catalog
            .replace_program(
                catalog_test_program(second, second_runner, 0x44),
                ExecutionKey::new(second, GuestPc::new(VA.get() + 8)),
            )
            .is_err());
        assert_eq!(catalog.identity(), first_identity);
        assert_eq!(catalog.entry(), ExecutionKey::new(first, VA));

        catalog
            .replace_program(
                catalog_test_program(second, second_runner, 0x44),
                ExecutionKey::new(second, VA),
            )
            .unwrap();
        assert_ne!(catalog.identity(), first_identity);
        let mut storage = [];
        let mut memory = Rdram::new(&mut storage);
        let mut context = RecompContext::new();
        catalog.run(&mut context, &mut memory);
        assert_eq!(context.r_u32(2), 2);
    }

    #[test]
    fn catalog_block_dispatch_prefers_host_call_over_overlapping_guest_code() {
        let bank = BankId::new(0xc005);
        let entry = ExecutionKey::new(bank, VA);
        let mut block_program = BlockProgram::new();
        block_program
            .register(
                CodeBank::new(bank, VA, vec![0, 0, 0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    catalog_dispatch_runner,
                    ProgramArtifactIdentity::new([0x55; 32]),
                ),
            )
            .unwrap();
        let program =
            CatalogBlockProgramV1::new(block_program, entry, InstructionBudget::new(4).unwrap())
                .unwrap();
        let target = GuestPc::new(VA.get() + 4);
        let resume = ExecutionKey::new(bank, GuestPc::new(VA.get() + 8));
        let hosts =
            HostFunctionCatalogV1::new(vec![(target.get(), catalog_dispatch_host)]).unwrap();
        let mut storage = [];
        let mut mem = Rdram::new(&mut storage);
        let mut ctx = RecompContext::new();

        assert_eq!(
            program.resolve_transfer(bank, target),
            Ok(ExecutionKey::new(bank, target)),
            "the host target must also be admitted guest code for this precedence regression"
        );

        assert_eq!(
            program
                .dispatch_exposing_exceptions_at(entry, &hosts, &mut ctx, &mut mem)
                .unwrap()
                .exit,
            BlockExit::HostCall {
                vram: target,
                resume,
            }
        );

        let no_hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
        assert_eq!(
            program
                .dispatch_exposing_exceptions_at(entry, &no_hosts, &mut ctx, &mut mem)
                .unwrap()
                .exit,
            BlockExit::Yield(ExecutionKey::new(bank, target))
        );
    }

    #[test]
    fn catalog_block_dispatch_asks_late_host_bindings_before_guest_code() {
        struct LateAt(GuestPc);
        impl LateHostBindings for LateAt {
            fn late_call(&self, target: GuestPc, _: &RecompContext, _: &Rdram<'_>) -> LateCall {
                if target == self.0 {
                    LateCall::Host
                } else {
                    LateCall::Unbound
                }
            }
        }

        let bank = BankId::new(0xc007);
        let entry = ExecutionKey::new(bank, VA);
        let mut block_program = BlockProgram::new();
        block_program
            .register(
                CodeBank::new(bank, VA, vec![0, 0, 0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    catalog_dispatch_runner,
                    ProgramArtifactIdentity::new([0x56; 32]),
                ),
            )
            .unwrap();
        let program =
            CatalogBlockProgramV1::new(block_program, entry, InstructionBudget::new(4).unwrap())
                .unwrap();
        let target = GuestPc::new(VA.get() + 4);
        let resume = ExecutionKey::new(bank, GuestPc::new(VA.get() + 8));
        let no_hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
        let mut storage = [];
        let mut mem = Rdram::new(&mut storage);
        let mut ctx = RecompContext::new();
        let budget = InstructionBudget::new(4).unwrap();

        assert_eq!(
            program
                .dispatch_exposing_exceptions_at_budget(
                    entry,
                    &no_hosts,
                    &LateAt(target),
                    budget,
                    &mut ctx,
                    &mut mem,
                )
                .unwrap()
                .exit,
            BlockExit::HostCall {
                vram: target,
                resume,
            },
            "a binding recognized after install owns the call, though the target is also guest code"
        );
        assert_eq!(
            program
                .dispatch_exposing_exceptions_at_budget(
                    entry,
                    &no_hosts,
                    &LateAt(GuestPc::new(0)),
                    budget,
                    &mut ctx,
                    &mut mem,
                )
                .unwrap()
                .exit,
            BlockExit::Yield(ExecutionKey::new(bank, target)),
            "a binding elsewhere leaves the call guest-resolved"
        );

        struct Revalidate;
        impl LateHostBindings for Revalidate {
            fn late_call(&self, _: GuestPc, _: &RecompContext, _: &Rdram<'_>) -> LateCall {
                LateCall::Revalidate
            }
        }
        assert_eq!(
            program
                .dispatch_exposing_exceptions_at_budget(
                    entry,
                    &no_hosts,
                    &Revalidate,
                    budget,
                    &mut ctx,
                    &mut mem,
                )
                .unwrap()
                .exit,
            BlockExit::ResolveCall {
                source_bank: bank,
                target_pc: target,
                resume,
            },
            "a revalidating binding hands the unconsumed call back to the caller"
        );
    }

    #[test]
    fn catalog_block_dispatch_accepts_an_explicit_slice_budget() {
        let bank = BankId::new(0xc006);
        let entry = ExecutionKey::new(bank, VA);
        let program = CatalogBlockProgramV1::new(
            catalog_test_program(bank, catalog_budget_runner, 0x56),
            entry,
            InstructionBudget::new(4).unwrap(),
        )
        .unwrap();
        let hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
        let mut storage = [];
        let mut mem = Rdram::new(&mut storage);
        let mut ctx = RecompContext::new();

        let one = program
            .dispatch_exposing_exceptions_at_budget(
                entry,
                &hosts,
                &NoLateHostBindings,
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
            )
            .unwrap();
        assert_eq!(one.instructions, 2);
        assert_eq!(ctx.r_u32(2), 2);
        assert_eq!(program.budget().get(), 4);

        let installed = program
            .dispatch_exposing_exceptions_at(entry, &hosts, &mut ctx, &mut mem)
            .unwrap();
        assert_eq!(installed.instructions, 4);
        assert_eq!(ctx.r_u32(2), 4);
    }

    #[test]
    fn catalog_reservation_includes_physical_code_banks() {
        let static_bank = BankId::new(0xc007);
        let physical_bank = BankId::new(0xc008);
        let mut block_program = catalog_test_program(static_bank, first_runner, 0x57);
        block_program
            .register_physical_code(mapped_observation_bank(physical_bank))
            .unwrap();
        let program = CatalogBlockProgramV1::new(
            block_program,
            ExecutionKey::new(static_bank, VA),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap();

        assert!(program.reserves_bank(static_bank));
        assert!(program.reserves_bank(physical_bank));
        assert!(!program.reserves_bank(BankId::new(0xc009)));
    }

mod successors {
    use super::*;

    fn dispatch(program: &CatalogBlockProgramV1, mem: &mut Rdram<'_>) -> DispatchRun {
        program
            .dispatch_exposing_exceptions_at(
                program.entry(),
                &HostFunctionCatalogV1::new(vec![]).unwrap(),
                &mut RecompContext::new(),
                mem,
            )
            .unwrap()
    }

    #[test]
    fn successor_link_stops_at_self_modifying_store_and_rechecks_live_word() {
        fn write(_: crate::runtime::GuestWriteEvent) -> crate::runtime::GuestWriteBoundary {
            crate::runtime::GuestWriteBoundary::ExecutableChanged
        }
        fn runner(
            entry: ExecutionKey,
            _: InstructionBudget,
            ctx: &mut RecompContext,
            mem: &mut Rdram<'_>,
        ) -> BlockRun {
            if let Err(miss) = verify_precompiled_instruction_word(entry.bank, entry.pc, 0, mem) {
                return BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 0);
            }
            ctx.set_r32(2, ctx.r_s32(2) + 1);
            if ctx.r_u32(2) == 3 {
                mem.store_w(0xffff_ffff_8000_1000, 1);
            }
            BlockRun::new(BlockExit::Transfer(entry), 1)
        }
        let bank = BankId::new(1);
        let entry = ExecutionKey::new(bank, VA);
        let program = CatalogBlockProgramV1::new(
            catalog_test_program(bank, runner, 1),
            entry,
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap();
        let mut bytes = [0u8; 0x1004];
        let mut mem = Rdram::new(&mut bytes);
        let prior = crate::runtime::set_guest_write_boundary_observer(Some(write));
        program::ENTRY_LOOKUPS.set(0);
        let first = dispatch(&program, &mut mem);
        crate::runtime::set_guest_write_boundary_observer(prior);
        assert_eq!(
            first.exit,
            BlockExit::ExecutableWrite {
                source_bank: bank,
                resume: entry
            }
        );
        assert_eq!((first.blocks, first.instructions), (3, 3));
        let next = dispatch(&program, &mut mem);
        assert!(matches!(next.exit, BlockExit::ImageChanged { at, .. } if at == entry));
        assert_eq!(next.instructions, 0);
        assert_eq!(program.copy_execution_destinations().len(), 3);
        assert_eq!(
            program::ENTRY_LOOKUPS.get(),
            2,
            "the executable write must force readmission"
        );
        let third = dispatch(&program, &mut mem);
        assert!(matches!(third.exit, BlockExit::ImageChanged { at, .. } if at == entry));
        assert_eq!(third.instructions, 0);
        assert_eq!(
            program::ENTRY_LOOKUPS.get(),
            3,
            "ImageChanged must evict its link independently of ExecutableWrite"
        );
    }

    #[test]
    fn successor_link_switches_runner_at_same_pc_in_another_bank() {
        fn runner(
            entry: ExecutionKey,
            _: InstructionBudget,
            ctx: &mut RecompContext,
            _: &mut Rdram<'_>,
        ) -> BlockRun {
            ctx.set_r32(2, ctx.r_s32(2) + 1);
            let next = if ctx.r_u32(2) == 3 {
                ExecutionKey::new(BankId::new(2), VA)
            } else {
                entry
            };
            BlockRun::new(BlockExit::Transfer(next), 1)
        }
        let entry = ExecutionKey::new(BankId::new(1), VA);
        let other = ExecutionKey::new(BankId::new(2), VA);
        let mut blocks = catalog_test_program(entry.bank, runner, 1);
        let id = ProgramArtifactIdentity::new([2; 32]);
        blocks
            .register(
                CodeBank::new(other.bank, VA, vec![1]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(other.bank, second_runner, id),
            )
            .unwrap();
        let program =
            CatalogBlockProgramV1::new(blocks, entry, InstructionBudget::new(8).unwrap()).unwrap();
        program::ENTRY_LOOKUPS.set(0);
        let result = dispatch(&program, &mut Rdram::new(&mut []));
        assert_eq!(result.exit, BlockExit::Yield(other));
        let observed = program.copy_execution_destinations();
        assert_eq!(observed.len(), 4);
        assert_eq!(observed[3].runner_artifact_identity, Some(id));
        assert_eq!(program::ENTRY_LOOKUPS.get(), 2, "one admission per bank");
    }

    #[test]
    fn successor_link_survives_yield_but_not_reusing_a_retired_bank_id() {
        let entry = ExecutionKey::new(BankId::new(42), VA);
        let mut blocks = catalog_test_program(entry.bank, first_runner, 1);
        let mut ctx = RecompContext::new();
        let run = |blocks: &BlockProgram, ctx: &mut RecompContext| {
            let result = blocks
                .dispatch(
                    entry,
                    InstructionBudget::new(4).unwrap(),
                    ctx,
                    &mut Rdram::new(&mut []),
                    &mut |_, _| unreachable!(),
                )
                .unwrap();
            assert_eq!(result.exit, BlockExit::Yield(entry));
        };
        program::ENTRY_LOOKUPS.set(0);
        run(&blocks, &mut ctx);
        run(&blocks, &mut ctx);
        assert_eq!(program::ENTRY_LOOKUPS.get(), 1);
        assert_eq!(ctx.r_u32(2), 1);
        assert!(blocks.unregister(entry.bank));
        blocks
            .register(
                CodeBank::new(entry.bank, VA, vec![1]).unwrap(),
                GeneratedBankRunner::new(entry.bank, second_runner),
            )
            .unwrap();
        run(&blocks, &mut ctx);
        assert_eq!(ctx.r_u32(2), 2);
        assert_eq!(program::ENTRY_LOOKUPS.get(), 2);
    }

    #[test]
    fn successor_link_empty_generation_inventory_respects_host_precedence_and_source_bank_shortcut() {
        struct FixedLate(GuestPc, LateCall);
        impl LateHostBindings for FixedLate {
            fn late_call(&self, target: GuestPc, _: &RecompContext, _: &Rdram<'_>) -> LateCall {
                if target == self.0 {
                    self.1
                } else {
                    LateCall::Unbound
                }
            }
        }

        const BANK_A: BankId = BankId::new(11);
        const BANK_B: BankId = BankId::new(12);
        let entry_pc = VA;
        let target_pc = GuestPc::new(VA.get() + 4);
        let resume_pc = GuestPc::new(VA.get() + 8);
        let resume = ExecutionKey::new(BANK_A, resume_pc);

        // ctx.r_u32(4): 0 = warm target directly, 1 = ResolveTransfer, 2 = ResolveCall.
        fn runner_a(
            entry: ExecutionKey,
            _: InstructionBudget,
            ctx: &mut RecompContext,
            _: &mut Rdram<'_>,
        ) -> BlockRun {
            let target_pc = GuestPc::new(VA.get() + 4);
            let resume_pc = GuestPc::new(VA.get() + 8);
            if entry.pc == target_pc {
                ctx.set_r32(2, 0xA001);
                return BlockRun::new(BlockExit::Yield(entry), 1);
            }
            match ctx.r_u32(4) {
                1 => BlockRun::new(
                    BlockExit::ResolveTransfer {
                        source_bank: BANK_A,
                        target_pc,
                    },
                    1,
                ),
                2 => BlockRun::new(
                    BlockExit::ResolveCall {
                        source_bank: BANK_A,
                        target_pc,
                        resume: ExecutionKey::new(BANK_A, resume_pc),
                    },
                    1,
                ),
                _ => unreachable!("unexpected mode {}", ctx.r_u32(4)),
            }
        }

        fn runner_b(
            entry: ExecutionKey,
            _: InstructionBudget,
            _: &mut RecompContext,
            _: &mut Rdram<'_>,
        ) -> BlockRun {
            panic!("overlapping secondary bank {entry} must not win over warmed source bank")
        }

        fn host_fn(_: &mut RecompContext, _: &mut Rdram<'_>) {}

        let mut blocks = BlockProgram::new();
        blocks
            .register(
                CodeBank::new(BANK_A, entry_pc, vec![0, 0, 0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    BANK_A,
                    runner_a,
                    ProgramArtifactIdentity::new([0x31; 32]),
                ),
            )
            .unwrap();
        blocks
            .register(
                CodeBank::new(BANK_B, target_pc, vec![0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    BANK_B,
                    runner_b,
                    ProgramArtifactIdentity::new([0x32; 32]),
                ),
            )
            .unwrap();
        let program = CatalogBlockProgramV1::new(
            blocks,
            ExecutionKey::new(BANK_A, entry_pc),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap();
        let generations = std::cell::RefCell::new(
            crate::generation::BackedPrecompiledGenerationCatalogV1::new(
                crate::generation::PrecompiledGenerationCatalog::new(),
                Vec::new(),
            )
            .unwrap(),
        );
        let no_hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
        let installed_hosts =
            HostFunctionCatalogV1::new(vec![(target_pc.get(), host_fn)]).unwrap();
        let mut storage = [];
        let mut mem = Rdram::new(&mut storage);
        let budget = InstructionBudget::new(8).unwrap();

        // Warm source-bank target link `(BANK_A, target_pc)` directly first.
        program::ENTRY_LOOKUPS.set(0);
        let mut ctx = RecompContext::new();
        let warm = program
            .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                ExecutionKey::new(BANK_A, target_pc),
                &no_hosts,
                &NoLateHostBindings,
                &generations,
                budget,
                &mut ctx,
                &mut mem,
            )
            .unwrap();
        assert_eq!(warm.exit, BlockExit::Yield(ExecutionKey::new(BANK_A, target_pc)));
        assert_eq!(ctx.r_u32(2), 0xA001);
        assert_eq!(program::ENTRY_LOOKUPS.get(), 1);

        // 1. ResolveTransfer takes the warmed source-bank link despite overlapping BANK_B.
        ctx.set_r32(2, 0);
        ctx.set_r32(4, 1);
        let transfer = program
            .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                ExecutionKey::new(BANK_A, entry_pc),
                &no_hosts,
                &NoLateHostBindings,
                &generations,
                budget,
                &mut ctx,
                &mut mem,
            )
            .unwrap();
        assert_eq!(transfer.exit, BlockExit::Yield(ExecutionKey::new(BANK_A, target_pc)));
        assert_eq!(ctx.r_u32(2), 0xA001);
        assert_eq!(
            program::ENTRY_LOOKUPS.get(),
            2,
            "warmed source-bank target must reuse its link without another lookup"
        );

        // 2. Installed host binding wins over the warmed source-bank guest link.
        ctx.set_r32(2, 0);
        ctx.set_r32(4, 2);
        let installed = program
            .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                ExecutionKey::new(BANK_A, entry_pc),
                &installed_hosts,
                &NoLateHostBindings,
                &generations,
                budget,
                &mut ctx,
                &mut mem,
            )
            .unwrap();
        assert_eq!(
            installed.exit,
            BlockExit::HostCall {
                vram: target_pc,
                resume,
            }
        );
        assert_eq!(ctx.r_u32(2), 0);

        // 3. LateCall::Host wins over the warmed source-bank guest link.
        let late_host = FixedLate(target_pc, LateCall::Host);
        ctx.set_r32(2, 0);
        ctx.set_r32(4, 2);
        let late = program
            .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                ExecutionKey::new(BANK_A, entry_pc),
                &no_hosts,
                &late_host,
                &generations,
                budget,
                &mut ctx,
                &mut mem,
            )
            .unwrap();
        assert_eq!(
            late.exit,
            BlockExit::HostCall {
                vram: target_pc,
                resume,
            }
        );
        assert_eq!(ctx.r_u32(2), 0);

        // 4. LateCall::Revalidate returns ResolveCall without entering the warmed link.
        let late_reval = FixedLate(target_pc, LateCall::Revalidate);
        ctx.set_r32(2, 0);
        ctx.set_r32(4, 2);
        let reval = program
            .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                ExecutionKey::new(BANK_A, entry_pc),
                &no_hosts,
                &late_reval,
                &generations,
                budget,
                &mut ctx,
                &mut mem,
            )
            .unwrap();
        assert_eq!(
            reval.exit,
            BlockExit::ResolveCall {
                source_bank: BANK_A,
                target_pc,
                resume,
            }
        );
        assert_eq!(ctx.r_u32(2), 0);

        // 5. LateCall::Unbound takes the warmed source-bank guest link via the shortcut.
        let late_unbound = FixedLate(target_pc, LateCall::Unbound);
        ctx.set_r32(2, 0);
        ctx.set_r32(4, 2);
        let unbound = program
            .dispatch_exposing_exceptions_with_generation_cell_at_budget(
                ExecutionKey::new(BANK_A, entry_pc),
                &no_hosts,
                &late_unbound,
                &generations,
                budget,
                &mut ctx,
                &mut mem,
            )
            .unwrap();
        assert_eq!(unbound.exit, BlockExit::Yield(ExecutionKey::new(BANK_A, target_pc)));
        assert_eq!(ctx.r_u32(2), 0xA001);
        assert_eq!(program::ENTRY_LOOKUPS.get(), 2);
    }

    #[test]
    fn successor_link_collision_cannot_admit_a_sparse_hole() {
        fn runner(
            entry: ExecutionKey,
            _: InstructionBudget,
            _: &mut RecompContext,
            _: &mut Rdram<'_>,
        ) -> BlockRun {
            let next = ExecutionKey::new(entry.bank, GuestPc::new(entry.pc.get() + 0x400));
            BlockRun::new(BlockExit::Transfer(next), 1)
        }
        let bank = BankId::new(1);
        let entry = ExecutionKey::new(bank, VA);
        let mut blocks = BlockProgram::new();
        let spans = [0, 0x800]
            .map(|offset| CodeSpan::new(bank, GuestPc::new(VA.get() + offset), vec![0]).unwrap());
        blocks
            .register(
                CodeBank::from_spans(bank, spans.to_vec()).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    runner,
                    ProgramArtifactIdentity::new([1; 32]),
                ),
            )
            .unwrap();
        let program =
            CatalogBlockProgramV1::new(blocks, entry, InstructionBudget::new(4).unwrap()).unwrap();
        let run = dispatch(&program, &mut Rdram::new(&mut []));
        assert!(matches!(run.exit, BlockExit::Fault(CpuFault {
            at, kind: CpuFaultKind::UnmappedPc { .. }
        }) if at.pc.get() == VA.get() + 0x400));
        assert_eq!(program.copy_execution_destinations().len(), 1);
    }
}

    #[test]
    fn catalog_resolution_reserves_inactive_generation_banks_until_digest_activation() {
        fn cycle(
            entry: ExecutionKey,
            _: InstructionBudget,
            _: &mut RecompContext,
            _: &mut Rdram<'_>,
        ) -> BlockRun {
            let exit = if entry.pc == VA {
                BlockExit::Transfer(ExecutionKey::new(
                    BankId::new(0xc103),
                    GuestPc::new(VA.get() + 0x100),
                ))
            } else {
                BlockExit::ResolveTransfer { source_bank: entry.bank, target_pc: VA }
            };
            BlockRun::new(exit, 1)
        }
        let first = BankId::new(0xc101);
        let second = BankId::new(0xc102);
        let static_bank = BankId::new(0xc103);
        let static_pc = GuestPc::new(VA.get() + 0x100);
        let image_a = 0x2402_0001u32.to_be_bytes();
        let image_b = 0x2402_0002u32.to_be_bytes();
        let mut block_program = BlockProgram::new();
        for (bank, pc, word, identity) in [
            (first, VA, 0x2402_0001, 0x81),
            (second, VA, 0x2402_0002, 0x82),
            (static_bank, static_pc, 0, 0x83),
        ] {
            block_program
                .register(
                    CodeBank::new(bank, pc, vec![word]).unwrap(),
                    GeneratedBankRunner::new_with_artifact_identity(
                        bank,
                        cycle,
                        ProgramArtifactIdentity::new([identity; 32]),
                    ),
                )
                .unwrap();
        }
        let program = CatalogBlockProgramV1::new(
            block_program,
            ExecutionKey::new(static_bank, static_pc),
            InstructionBudget::new(4).unwrap(),
        )
        .unwrap();
        let mut catalog = crate::generation::PrecompiledGenerationCatalog::new();
        for (id, bank, bytes) in [(1, first, image_a), (2, second, image_b)] {
            catalog
                .register(
                    crate::generation::PrecompiledGeneration::new(
                        crate::generation::GenerationId::new(id),
                        VA,
                        GuestPc::new(VA.get() + 4),
                        VA,
                        GuestPc::new(VA.get() + 4),
                        Sha256::digest(bytes).into(),
                        vec![crate::generation::PrecompiledShard::new(
                            bank,
                            VA,
                            GuestPc::new(VA.get() + 4),
                        )
                        .unwrap()],
                    )
                    .unwrap(),
                )
                .unwrap();
        }
        let backing = |id| {
            crate::generation::PrecompiledGenerationBackingV1::new(
                crate::generation::GenerationId::new(id),
                vec![crate::generation::BackedExecutableSpanV1::new(VA, 0x1000, 4).unwrap()],
            )
            .unwrap()
        };
        let mut generations = crate::generation::BackedPrecompiledGenerationCatalogV1::new(
            catalog,
            vec![backing(2), backing(1)],
        )
        .unwrap();
        program
            .validate_precompiled_generations(&generations)
            .unwrap();
        assert!(program.reserves_bank_with_generations(first, &generations));
        assert!(program.reserves_bank_with_generations(second, &generations));
        assert!(program.reserves_bank_with_generations(static_bank, &generations));
        assert!(!program.reserves_bank_with_generations(BankId::new(0xc104), &generations));

        assert!(matches!(
            program.resolve_entry_with_generations(VA, &generations),
            Err(CpuFault {
                kind: CpuFaultKind::NoActiveGeneration,
                ..
            })
        ));
        assert!(matches!(
            program.probe_transfer(second, VA, Some(&generations)),
            Err(CpuFault {
                kind: CpuFaultKind::NoActiveGeneration,
                ..
            })
        ));
        let outside = GuestPc::new(static_pc.get() + 4);
        assert_eq!(
            program.probe_transfer(second, outside, Some(&generations)),
            Ok(None)
        );
        assert_eq!(
            program.resolve_transfer_with_generations(second, outside, &generations),
            Err(CpuFault {
                at: ExecutionKey::new(second, outside),
                kind: CpuFaultKind::UnmappedPc {
                    bank_start: VA.get(),
                    bank_end: VA.get() + 4,
                },
            })
        );
        generations
            .activate_for_fetch_with_physical(VA, |physical| {
                image_a[usize::try_from(physical - 0x1000).unwrap()]
            })
            .unwrap();
        assert_eq!(
            program.probe_transfer(second, VA, Some(&generations)),
            Ok(Some(ExecutionKey::new(first, VA)))
        );
        assert_eq!(
            program
                .resolve_entry_with_generations(VA, &generations)
                .unwrap(),
            ExecutionKey::new(first, VA)
        );
        assert_eq!(
            program
                .resolve_transfer_with_generations(second, static_pc, &generations)
                .unwrap(),
            ExecutionKey::new(static_bank, static_pc)
        );

        // The resident exit can point into either generation at the same VA.
        let dispatch = |generations: &crate::generation::BackedPrecompiledGenerationCatalogV1| {
            program
                .dispatch_exposing_exceptions_with_generations_at(
                    program.entry(),
                    &HostFunctionCatalogV1::new(Vec::new()).unwrap(),
                    generations,
                    &mut RecompContext::new(),
                    &mut Rdram::new(&mut []),
                )
                .unwrap()
        };
        assert_eq!(dispatch(&generations).blocks, 4);
        assert_eq!(program.copy_execution_destinations()[3].destination.bank, first);
        assert_eq!(
            generations.invalidate_physical_write(0x1003, 0x1004).unwrap(),
            vec![crate::generation::GenerationId::new(1)]
        );
        assert!(matches!(
            dispatch(&generations).exit,
            BlockExit::Fault(CpuFault { kind: CpuFaultKind::NoActiveGeneration, .. })
        ));
        generations
            .activate_for_fetch_with_physical(VA, |physical| {
                image_b[usize::try_from(physical - 0x1000).unwrap()]
            })
            .unwrap();
        assert_eq!(dispatch(&generations).blocks, 4);
        let observed = program.copy_execution_destinations();
        assert_eq!(observed.len(), 9);
        assert_eq!(observed[6].destination.bank, second);
        assert_eq!(observed[8].destination.bank, second);
    }

    /// The last shard of an image may run past it. Those words belong to no
    /// generation, and a runner that was linked there does not change that.
    #[test]
    fn a_warm_link_does_not_enter_a_shard_past_its_image() {
        use crate::generation::{
            BackedExecutableSpanV1, BackedPrecompiledGenerationCatalogV1, GenerationId,
            PrecompiledGeneration, PrecompiledGenerationBackingV1, PrecompiledGenerationCatalog,
            PrecompiledShard,
        };
        const PAST_IMAGE: GuestPc = GuestPc::new(VA.get() + 4);
        fn run(
            entry: ExecutionKey,
            _: InstructionBudget,
            _: &mut RecompContext,
            _: &mut Rdram<'_>,
        ) -> BlockRun {
            let exit = if entry.pc == VA {
                BlockExit::ResolveTransfer {
                    source_bank: entry.bank,
                    target_pc: PAST_IMAGE,
                }
            } else {
                BlockExit::ThreadReturn
            };
            BlockRun::new(exit, 1)
        }
        let bank = BankId::new(0xc111);
        let word = 0x2402_0001u32;
        let image = word.to_be_bytes();
        let shard_end = GuestPc::new(VA.get() + 8);
        let mut blocks = BlockProgram::new();
        blocks
            .register(
                CodeBank::new(bank, VA, vec![word; 2]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    run,
                    ProgramArtifactIdentity::new([0x91; 32]),
                ),
            )
            .unwrap();
        let program = CatalogBlockProgramV1::new(
            blocks,
            ExecutionKey::new(bank, VA),
            InstructionBudget::new(4).unwrap(),
        )
        .unwrap();
        let mut catalog = PrecompiledGenerationCatalog::new();
        catalog
            .register(
                PrecompiledGeneration::new(
                    GenerationId::new(1),
                    VA,
                    PAST_IMAGE,
                    VA,
                    PAST_IMAGE,
                    Sha256::digest(image).into(),
                    vec![PrecompiledShard::new(bank, VA, shard_end).unwrap()],
                )
                .unwrap(),
            )
            .unwrap();
        let backing = PrecompiledGenerationBackingV1::new(
            GenerationId::new(1),
            vec![BackedExecutableSpanV1::new(VA, 0x1000, 4).unwrap()],
        )
        .unwrap();
        let mut generations =
            BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing]).unwrap();
        program.validate_precompiled_generations(&generations).unwrap();
        generations
            .activate_for_fetch_with_physical(VA, |physical| {
                image[usize::try_from(physical - 0x1000).unwrap()]
            })
            .unwrap();
        let generations = std::cell::RefCell::new(generations);
        let hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
        let dispatch = |native_images: bool| {
            let dispatch = if native_images {
                CatalogBlockProgramV1::dispatch_native_images_at_budget
            } else {
                CatalogBlockProgramV1::dispatch_exposing_exceptions_with_generation_cell_at_budget
            };
            let run = dispatch(
                &program,
                program.entry(),
                &hosts,
                &NoLateHostBindings,
                &generations,
                InstructionBudget::new(4).unwrap(),
                &mut RecompContext::new(),
                &mut Rdram::new(&mut []),
            )
            .unwrap();
            assert!(
                matches!(
                    run.exit,
                    BlockExit::Fault(CpuFault {
                        kind: CpuFaultKind::UnmappedPc { .. },
                        ..
                    })
                ),
                "{:?}",
                run.exit
            );
            assert_eq!(run.blocks, 1);
        };
        dispatch(false);
        dispatch(true);
        // A dispatch without generations links the word.
        let linked = program
            .dispatch_exposing_exceptions_at(
                ExecutionKey::new(bank, PAST_IMAGE),
                &hosts,
                &mut RecompContext::new(),
                &mut Rdram::new(&mut []),
            )
            .unwrap();
        assert_eq!(linked.exit, BlockExit::ThreadReturn);
        dispatch(false);
        dispatch(true);
    }

    fn zero_progress_executable_write_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let resume = ExecutionKey::new(entry.bank, GuestPc::new(VA.get() + 12));
        let exit = match entry.pc.get() - VA.get() {
            0 => BlockExit::ExecutableWrite {
                source_bank: entry.bank,
                resume,
            },
            4 => BlockExit::ExecutableWriteResolveCall {
                source_bank: entry.bank,
                target_pc: GuestPc::new(0x8000_2000),
                resume,
            },
            8 => BlockExit::ExecutableWriteFault(CpuFault::instruction_address_error(entry)),
            _ => unreachable!("test runner received an unexpected entry"),
        };
        BlockRun::new(exit, 0)
    }

    fn observation_transfer_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let first_bank = BankId::new(0x501);
        let second_bank = BankId::new(0x502);
        match entry {
            key if key == ExecutionKey::new(first_bank, VA) => BlockRun::new(
                BlockExit::Transfer(ExecutionKey::new(first_bank, GuestPc::new(VA.get() + 4))),
                1,
            ),
            key if key == ExecutionKey::new(first_bank, GuestPc::new(VA.get() + 4)) => {
                BlockRun::new(
                    BlockExit::ResolveTransfer {
                        source_bank: first_bank,
                        target_pc: VA,
                    },
                    1,
                )
            }

            key if key == ExecutionKey::new(second_bank, VA) => {
                BlockRun::new(BlockExit::Yield(key), 1)
            }
            _ => unreachable!("observation runner received unexpected destination {entry}"),
        }
    }

    fn observation_host_call_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let bank = BankId::new(0x503);
        match entry.pc {
            pc if pc == VA => BlockRun::new(
                BlockExit::HostCall {
                    vram: GuestPc::new(0x8000_4000),
                    resume: ExecutionKey::new(bank, GuestPc::new(VA.get() + 4)),
                },
                1,
            ),
            pc if pc == GuestPc::new(VA.get() + 4) => BlockRun::new(BlockExit::Yield(entry), 1),
            _ => unreachable!("host-call runner received unexpected destination {entry}"),
        }
    }

    fn observation_image_changed_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RecompContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        if entry.pc == VA {
            return BlockRun::new(
                BlockExit::Transfer(ExecutionKey::new(entry.bank, GuestPc::new(VA.get() + 4))),
                3,
            );
        }
        let miss = AotMiss {
            expected_bank: entry.bank,
            va_start: VA,
            byte_len: 8,
            expected_sha256: [0x11; 32],
            actual_sha256: [0x22; 32],
            first_diff_offset: None,
        };
        BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 0)
    }

    #[test]
    fn resolves_an_interior_instruction_without_a_function_entry() {
        let mut catalog = CodeCatalog::new();
        catalog
            .register(bank(1, &[0x1111, 0x2222, 0x3333]))
            .unwrap();

        let key = ExecutionKey::new(BankId::new(1), GuestPc::new(VA.get() + 4));
        assert_eq!(catalog.resolve(key).unwrap().word, 0x2222);
    }

    #[test]
    fn transfer_probe_skips_bank_queries_outside_the_virtual_index() {
        let source = BankId::new(1);
        let mut catalog = CodeCatalog::new();
        let check = |catalog: &CodeCatalog, pc| {
            assert_eq!(
                catalog.probe_transfer_where(source, pc, |_| {
                    panic!("out-of-range transfer queried bank admission at {pc:?}")
                }),
                Ok(None)
            );
        };
        check(&catalog, VA);
        catalog.register(bank(source.get(), &[1, 2, 3, 4])).unwrap();
        check(&catalog, GuestPc::new(VA.get() - 4));
        check(&catalog, GuestPc::new(VA.get() + 16));
    }

    #[test]
    fn transfer_probe_preserves_nested_spans_holes_and_ambiguity() {
        let outer = BankId::new(1);
        let inner = BankId::new(2);
        let unknown = BankId::new(3);
        let nested = GuestPc::new(VA.get() + 4);
        let tail = GuestPc::new(VA.get() + 12);
        let mut catalog = CodeCatalog::new();
        catalog.register(bank(outer.get(), &[1, 2, 3, 4])).unwrap();
        catalog
            .register(CodeBank::new(inner, nested, vec![5]).unwrap())
            .unwrap();
        let probe = |source, pc| catalog.probe_transfer_where(source, pc, |_| true);
        assert_eq!(probe(unknown, VA), Ok(Some(ExecutionKey::new(outer, VA))));
        assert_eq!(
            probe(unknown, tail),
            Ok(Some(ExecutionKey::new(outer, tail)))
        );
        assert_eq!(
            probe(inner, nested),
            Ok(Some(ExecutionKey::new(inner, nested)))
        );
        assert!(matches!(
            probe(unknown, nested),
            Err(CpuFault {
                kind: CpuFaultKind::AmbiguousPc { .. },
                ..
            })
        ));
        let misaligned = GuestPc::new(VA.get() - 1);
        assert_eq!(
            probe(unknown, misaligned),
            Err(CpuFault::instruction_address_error(ExecutionKey::new(
                unknown, misaligned
            )))
        );
        catalog
            .register(CodeBank::new(unknown, GuestPc::new(VA.get() + 20), vec![6]).unwrap())
            .unwrap();
        assert_eq!(
            catalog.probe_transfer_where(outer, GuestPc::new(VA.get() + 16), |_| true),
            Ok(None)
        );
    }

    #[test]
    fn static_transfer_resolution_prefers_an_admitting_source_bank() {
        let first = BankId::new(0xd001);
        let second = BankId::new(0xd002);
        let mut catalog = CodeCatalog::new();
        catalog.register(bank(first.get(), &[1, 2])).unwrap();
        catalog.register(bank(second.get(), &[3, 4])).unwrap();
        let target = GuestPc::new(VA.get() + 4);

        assert_eq!(
            catalog.resolve_transfer(second, target).unwrap(),
            ExecutionKey::new(second, target)
        );
        assert!(matches!(
            catalog.resolve_entry(first, target),
            Err(CpuFault {
                at,
                kind: CpuFaultKind::AmbiguousPc {
                    first_candidate,
                    second_candidate,
                    candidate_count: 2,
                },
            }) if at == ExecutionKey::new(first, target)
                && first_candidate == first
                && second_candidate == second
        ));
    }

    #[test]
    fn catalog_resolver_policy_evidence_is_implementation_issued_and_build_bound() {
        let evidence = catalog_resolver_policy_evidence_v1();
        assert_eq!(evidence.policy(), CATALOG_RESOLVER_POLICY_NAME_V1);
        assert_eq!(
            evidence.exception_vectors(),
            &CATALOG_RESOLVER_EXCEPTION_VECTORS_V1
        );
        assert!(evidence.aligned_pc_admission());
        assert!(evidence.exact_active_owner_resolution());
        assert!(evidence.explicit_thread_return_boundary());
        assert!(evidence.misaligned_target_fault());
        assert!(evidence.unmapped_or_ambiguous_target_fault());
        assert!(evidence.traps_enter_shared_resolver());
        assert_eq!(evidence.build_receipt(), static_execution_build_receipt());
    }

    #[test]
    fn static_transfer_resolution_admits_one_cross_bank_target() {
        let source = BankId::new(0xd010);
        let destination = BankId::new(0xd011);
        let target = GuestPc::new(0x8000_2000);
        let mut catalog = CodeCatalog::new();
        catalog.register(bank(source.get(), &[1])).unwrap();
        catalog
            .register(CodeBank::new(destination, target, vec![2]).unwrap())
            .unwrap();

        assert_eq!(
            catalog.resolve_transfer(source, target).unwrap(),
            ExecutionKey::new(destination, target)
        );
        assert_eq!(
            catalog.resolve_entry(source, target).unwrap(),
            ExecutionKey::new(destination, target)
        );
    }

    #[test]
    fn static_resolution_reports_ordered_complete_ambiguity() {
        let first = BankId::new(0xd020);
        let second = BankId::new(0xd021);
        let third = BankId::new(0xd022);
        let fault_bank = BankId::new(0xd0ff);
        let mut catalog = CodeCatalog::new();
        for id in [third, first, second] {
            catalog.register(bank(id.get(), &[1])).unwrap();
        }

        assert!(matches!(
            catalog.resolve_entry(fault_bank, VA),
            Err(CpuFault {
                at,
                kind: CpuFaultKind::AmbiguousPc {
                    first_candidate,
                    second_candidate,
                    candidate_count: 3,
                },
            }) if at == ExecutionKey::new(fault_bank, VA)
                && first_candidate == first
                && second_candidate == second
        ));
    }

    #[test]
    fn static_resolution_fails_typed_for_unmapped_unknown_and_misaligned_targets() {
        let known = BankId::new(0xd030);
        let unknown = BankId::new(0xd031);
        let mut catalog = CodeCatalog::new();
        catalog.register(bank(known.get(), &[1])).unwrap();
        let unmapped = GuestPc::new(0x8000_3000);

        assert!(matches!(
            catalog.resolve_transfer(known, unmapped),
            Err(CpuFault {
                at,
                kind: CpuFaultKind::UnmappedPc { bank_start, bank_end },
            }) if at == ExecutionKey::new(known, unmapped)
                && bank_start == VA.get()
                && bank_end == VA.get() + 4
        ));
        assert!(matches!(
            catalog.resolve_entry(unknown, unmapped),
            Err(CpuFault {
                at,
                kind: CpuFaultKind::UnknownBank,
            }) if at == ExecutionKey::new(unknown, unmapped)
        ));

        let misaligned = GuestPc::new(VA.get() + 2);
        assert_eq!(
            catalog.resolve_transfer(known, misaligned),
            Err(CpuFault::instruction_address_error(ExecutionKey::new(
                known, misaligned,
            )))
        );
        assert_eq!(
            catalog.resolve_entry(unknown, misaligned),
            Err(CpuFault::instruction_address_error(ExecutionKey::new(
                unknown, misaligned,
            )))
        );
    }

    #[test]
    fn executable_region_rewrite_retires_stale_bank_and_runner_atomically() {
        let first = BankId::new(0x101);
        let second = BankId::new(0x102);
        let mut program = BlockProgram::new();
        let mut region = ExecutableRegion::new(VA, GuestPc::new(VA.get() + 4));
        let mut storage = [0u8; 16];
        let mut mem = Rdram::new(&mut storage);
        let mut ctx = RecompContext::new();

        assert_eq!(
            region
                .install(
                    &mut program,
                    CodeBank::new(first, VA, vec![0x2402_0001]).unwrap(),
                    GeneratedBankRunner::new(first, first_runner),
                )
                .unwrap(),
            None
        );
        let first_key = region.resolve(VA).unwrap();
        assert_eq!(
            program
                .run(
                    first_key,
                    InstructionBudget::new(2).unwrap(),
                    &mut ctx,
                    &mut mem,
                )
                .instructions,
            1
        );
        assert_eq!(ctx.r_u32(2), 1);

        assert_eq!(
            region
                .install(
                    &mut program,
                    CodeBank::new(second, VA, vec![0x2402_0002]).unwrap(),
                    GeneratedBankRunner::new(second, second_runner),
                )
                .unwrap(),
            Some(first)
        );
        assert_eq!(region.active_bank(), Some(second));
        assert!(matches!(
            program
                .run(
                    first_key,
                    InstructionBudget::new(2).unwrap(),
                    &mut ctx,
                    &mut mem,
                )
                .exit,
            BlockExit::Fault(CpuFault {
                kind: CpuFaultKind::UnknownBank,
                ..
            })
        ));
        let second_key = region.resolve(VA).unwrap();
        assert_eq!(second_key.bank, second);
        program.run(
            second_key,
            InstructionBudget::new(2).unwrap(),
            &mut ctx,
            &mut mem,
        );
        assert_eq!(ctx.r_u32(2), 2);
    }

    #[test]
    fn same_virtual_address_resolves_by_bank_identity() {
        let mut catalog = CodeCatalog::new();
        catalog.register(bank(1, &[0x1111])).unwrap();
        catalog.register(bank(2, &[0x2222])).unwrap();

        let first = ExecutionKey::new(BankId::new(1), VA);
        let second = ExecutionKey::new(BankId::new(2), VA);
        assert_eq!(catalog.resolve(first).unwrap().word, 0x1111);
        assert_eq!(catalog.resolve(second).unwrap().word, 0x2222);
    }

    #[test]
    fn sparse_bank_sorts_spans_and_never_resolves_a_bounding_hole() {
        let id = BankId::new(3);
        let bank = CodeBank::from_spans(
            id,
            vec![
                CodeSpan::new(id, GuestPc::new(VA.get() + 0x20), vec![0x3333]).unwrap(),
                CodeSpan::new(id, VA, vec![0x1111, 0x2222]).unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(bank.vram_start(), VA);
        assert_eq!(bank.vram_end(), GuestPc::new(VA.get() + 0x24));
        assert_eq!(bank.instruction_count(), 3);

        let mut catalog = CodeCatalog::new();
        catalog.register(bank).unwrap();
        assert_eq!(
            catalog
                .resolve(ExecutionKey::new(id, GuestPc::new(VA.get() + 0x20)))
                .unwrap()
                .word,
            0x3333
        );
        assert!(matches!(
            catalog
                .resolve(ExecutionKey::new(id, GuestPc::new(VA.get() + 0x10)))
                .unwrap_err()
                .kind,
            CpuFaultKind::UnmappedPc { .. }
        ));
    }

    #[test]
    fn sparse_bank_rejects_overlap_and_cross_bank_spans() {
        let id = BankId::new(4);
        let overlap = CodeBank::from_spans(
            id,
            vec![
                CodeSpan::new(id, VA, vec![1, 2]).unwrap(),
                CodeSpan::new(id, GuestPc::new(VA.get() + 4), vec![3]).unwrap(),
            ],
        );
        assert_eq!(
            overlap,
            Err(BankError::OverlappingSpans {
                bank: id,
                left_end: GuestPc::new(VA.get() + 8),
                right_start: GuestPc::new(VA.get() + 4),
            })
        );

        let other = BankId::new(5);
        assert_eq!(
            CodeBank::from_spans(id, vec![CodeSpan::new(other, VA, vec![1]).unwrap()]),
            Err(BankError::SpanBankMismatch {
                bank: id,
                span_bank: other,
                start: VA,
            })
        );
    }

    #[test]
    fn classify_uses_sparse_admission_and_rejects_holes() {
        let id = BankId::new(6);
        let bank = CodeBank::from_spans(
            id,
            vec![
                CodeSpan::new(id, VA, vec![0x2402_0001]).unwrap(),
                CodeSpan::new(id, GuestPc::new(VA.get() + 0x20), vec![0x0100_0008]).unwrap(),
            ],
        )
        .unwrap();
        let mut catalog = CodeCatalog::new();
        catalog.register(bank).unwrap();
        assert_eq!(
            catalog.classify(ExecutionKey::new(id, VA)).unwrap(),
            BankWordKind::Straight
        );
        assert_eq!(
            catalog
                .classify(ExecutionKey::new(id, GuestPc::new(VA.get() + 0x20)))
                .unwrap(),
            BankWordKind::ControlTransfer
        );
        assert!(matches!(
            catalog.classify(ExecutionKey::new(id, GuestPc::new(VA.get() + 0x10))),
            Err(CpuFault {
                kind: CpuFaultKind::UnmappedPc { .. },
                ..
            })
        ));
    }

#[cfg(test)]
mod aot_miss_offset_tests {
    use super::super::{AotMiss, BankId, GuestPc};

    #[test]
    fn a_digest_only_miss_reports_no_offset_and_says_nothing_extra() {
        // The seams that hold only a digest must not invent a location.
        let miss = AotMiss {
            expected_bank: BankId::new(7),
            va_start: GuestPc::new(0x8000_1000),
            byte_len: 0x40,
            expected_sha256: [0x11; 32],
            actual_sha256: [0x22; 32],
            first_diff_offset: None,
        };
        let rendered = miss.to_string();
        assert!(!rendered.contains("first differing byte"), "{rendered}");
    }

    #[test]
    fn a_located_miss_names_the_offset_and_its_address() {
        // This is the whole point: "which byte" distinguishes a game writing
        // to a data field inside the image from a different overlay entirely.
        let miss = AotMiss {
            expected_bank: BankId::new(7),
            va_start: GuestPc::new(0x8000_1000),
            byte_len: 0x40,
            expected_sha256: [0x11; 32],
            actual_sha256: [0x22; 32],
            first_diff_offset: Some(0x24),
        };
        let rendered = miss.to_string();
        assert!(rendered.contains("first differing byte at +0x24"), "{rendered}");
        assert!(rendered.contains("0x80001024"), "{rendered}");
    }
}

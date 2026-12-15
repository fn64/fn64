//! VR4300 User's Manual §§8.2.6–7, Table 8-1 and FCR31 (§6.3.2.2).
use fn64_cpu_runtime::RecompContext;

#[test]
fn mul_s_flushes_a_negative_exact_tiny_product() {
    let mut ctx = RecompContext::new();
    ctx.write_fcr(31, 0x0100_0e04);
    ctx.set_f_bits(2, 0x80a3_d70a);
    ctx.set_f_bits(0, 0x3f00_0000);
    assert!(!ctx.fpu_mul_s(20, 2, 0), "masked tiny result trapped");
    assert_eq!(ctx.f_bits(20), 0x8000_0000);
    assert_eq!(ctx.read_fcr(31), 0x0100_3e0c);
}

const FS: u32 = 1 << 24;
const ENABLE_U: u32 = 1 << 8;
const ENABLE_I: u32 = 1 << 7;
const CAUSE_E: u32 = 1 << 17;
const CAUSE_AND_FLAGS_UI: u32 = (3 << 12) | (3 << 2);
const SENTINEL: u64 = 0xdead_beef;

type Binary = fn(&mut RecompContext, u8, u8, u8) -> bool;

#[test]
fn tiny_binary_results_and_denormal_operands() {
    use RecompContext as Cpu;
    // Even registers in FR=0 let each row supply either a pair or its low word.
    let formats: [(u64, u64, u64, [Binary; 4]); 2] = [
        (
            1 << 31,
            1 << 23,
            0x3f00_0000,
            [
                Cpu::fpu_add_s,
                Cpu::fpu_sub_s,
                Cpu::fpu_mul_s,
                Cpu::fpu_div_s,
            ],
        ),
        (
            1 << 63,
            1 << 52,
            0x3fe0_0000_0000_0000,
            [
                Cpu::fpu_add_d,
                Cpu::fpu_sub_d,
                Cpu::fpu_mul_d,
                Cpu::fpu_div_d,
            ],
        ),
    ];
    for (sign_bit, min, half, [add, sub, mul, div]) in formats {
        let two = half + 2 * min;
        for sign in [0, sign_bit] {
            let a = sign | min;
            let larger = a + min / 2;
            for (op, lhs, rhs, name) in [
                (add, larger, a ^ sign_bit, "add"),
                (sub, larger, a, "sub"),
                (mul, a, half, "mul"),
                (div, a, two, "div"),
                // Even a gradual result rounded all the way to zero is tiny.
                (mul, a, min, "deep underflow"),
            ] {
                for rm in 0..4 {
                    for mode in [
                        0,
                        FS,
                        FS | ENABLE_I,
                        FS | ENABLE_U,
                        FS | ENABLE_I | ENABLE_U,
                    ] {
                        let mut ctx = Cpu::new();
                        let control = mode | rm | (1 << 6); // preserve sticky Invalid
                        ctx.write_fcr(31, control | (1 << 15)); // replace stale Cause.Z
                        ctx.set_d_bits(0, SENTINEL);
                        ctx.set_d_bits(2, lhs);
                        ctx.set_d_bits(4, rhs);
                        let trapped = op(&mut ctx, 0, 2, 4);
                        let outward = (rm == 2 && sign == 0) || (rm == 3 && sign != 0);
                        let (want, flags) = if mode == FS {
                            (sign | if outward { min } else { 0 }, CAUSE_AND_FLAGS_UI)
                        } else {
                            (SENTINEL, CAUSE_E)
                        };
                        assert_eq!(
                            (trapped, ctx.d_bits(0), ctx.read_fcr(31)),
                            (mode != FS, want, control | flags),
                            "{name} {lhs:x} {rhs:x} control={control:x}"
                        );

                        ctx.write_fcr(31, control);
                        ctx.set_d_bits(0, SENTINEL);
                        ctx.set_d_bits(2, sign | 1);
                        assert!(op(&mut ctx, 0, 2, 4));
                        assert_eq!(ctx.d_bits(0), SENTINEL);
                        assert_eq!(ctx.read_fcr(31), control | CAUSE_E);
                    }
                }
            }
        }
    }
}

#[test]
fn square_root_and_conversion_boundaries() {
    for rm in 0..4 {
        for mode in [
            0,
            FS,
            FS | ENABLE_I,
            FS | ENABLE_U,
            FS | ENABLE_I | ENABLE_U,
        ] {
            let mut ctx = RecompContext::new();
            let control = mode | rm;
            for negative in [false, true] {
                let sign_s = u32::from(negative) << 31;
                let sign_d = u64::from(negative) << 63;
                ctx.write_fcr(31, control);
                ctx.set_d_bits(2, sign_d | (f64::from(f32::MIN_POSITIVE) * 0.5).to_bits());
                let narrow = ctx.try_cvt_s_d_bits(2);
                if mode == FS {
                    let magnitude = match (negative, rm) {
                        (false, 2) | (true, 3) => 0x0080_0000,
                        _ => 0,
                    };
                    assert_eq!(narrow.unwrap(), sign_s | magnitude);
                    assert_eq!(ctx.read_fcr(31), control | CAUSE_AND_FLAGS_UI);
                } else {
                    assert!(narrow.is_err());
                    assert_eq!(ctx.read_fcr(31), control | CAUSE_E);
                }

                ctx.write_fcr(31, control);
                ctx.set_d_bits(0, SENTINEL);
                ctx.set_f_bits(2, sign_s | 1);
                assert!(ctx.fpu_sqrt_s(0, 2));
                assert_eq!(ctx.read_fcr(31), control | CAUSE_E);
                assert!(ctx.try_cvt_d_s_bits(2).is_err());
                assert!(ctx.try_fpu_to_i32_s(2, None).is_err());
                assert!(ctx.try_fpu_to_i64_s(2, None).is_err());
                ctx.set_d_bits(2, sign_d | 1);
                assert!(ctx.fpu_sqrt_d(0, 2));
                assert_eq!(ctx.read_fcr(31), control | CAUSE_E);
                assert!(ctx.try_cvt_s_d_bits(2).is_err());
                assert!(ctx.try_fpu_to_i32_d(2, None).is_err());
                assert!(ctx.try_fpu_to_i64_d(2, None).is_err());
                assert_eq!(ctx.d_bits(0), SENTINEL);
                assert_eq!(ctx.read_fcr(31), control | CAUSE_E);
            }

            // SQRT and widening cannot produce subnormal results from normals.
            ctx.set_f_bits(2, f32::MIN_POSITIVE.to_bits());
            assert!(!ctx.fpu_sqrt_s(0, 2));
            assert_eq!(ctx.f_bits(0), (2.0f32).powi(-63).to_bits());
            assert_eq!(
                ctx.try_cvt_d_s_bits(2).unwrap(),
                f64::from(f32::MIN_POSITIVE).to_bits()
            );
            ctx.set_d_bits(2, f64::MIN_POSITIVE.to_bits());
            assert!(!ctx.fpu_sqrt_d(0, 2));
            assert_eq!(ctx.d_bits(0), (2.0f64).powi(-511).to_bits());
            assert_eq!(ctx.read_fcr(31), control);

            // Integer 1 shares a bit pattern with a subnormal float.
            ctx.set_d_bits(2, 1);
            assert_eq!(ctx.try_cvt_s_w_bits(2).unwrap(), 1.0f32.to_bits());
            assert_eq!(ctx.try_cvt_s_l_bits(2).unwrap(), 1.0f32.to_bits());
            assert_eq!(ctx.try_cvt_d_w_bits(2).unwrap(), 1.0f64.to_bits());
            assert_eq!(ctx.try_cvt_d_l_bits(2).unwrap(), 1.0f64.to_bits());
            assert_eq!(ctx.read_fcr(31), control);
        }
    }
}

#[test]
fn tiny_before_gradual_rounding_and_exact_cancellation() {
    for mode in [0, FS, ENABLE_U, FS | ENABLE_U] {
        let mut ctx = RecompContext::new();
        let tiny = mode == FS;
        let flags = if tiny { CAUSE_AND_FLAGS_UI } else { CAUSE_E };
        // Gradual underflow would round to minimum normal. With an
        // unbounded exponent the 24/53-bit significand remains tiny.
        ctx.write_fcr(31, mode);
        ctx.set_f_bits(2, f32::MIN_POSITIVE.to_bits());
        ctx.set_f_bits(4, 1.0f32.to_bits() - 1);
        assert_eq!(ctx.fpu_mul_s(0, 2, 4), !tiny);
        assert_eq!(ctx.read_fcr(31), mode | flags);
        assert!(!ctx.fpu_sub_s(0, 2, 2));
        assert_eq!(ctx.f_bits(0), 0);
        assert_eq!(ctx.read_fcr(31), mode | (flags & 0x7c));

        ctx.write_fcr(31, mode);
        ctx.set_d_bits(2, f64::MIN_POSITIVE.to_bits());
        ctx.set_d_bits(4, 1.0f64.to_bits() - 1);
        assert_eq!(ctx.fpu_mul_d(0, 2, 4), !tiny);
        assert_eq!(ctx.read_fcr(31), mode | flags);
        assert!(!ctx.fpu_sub_d(0, 2, 2));
        assert_eq!(ctx.d_bits(0), 0);
        assert_eq!(ctx.read_fcr(31), mode | (flags & 0x7c));

        ctx.write_fcr(31, mode);
        ctx.set_d_bits(2, 0x380f_ffff_e000_0000);
        assert_eq!(ctx.try_cvt_s_d_bits(2).is_ok(), tiny);
        assert_eq!(ctx.read_fcr(31), mode | flags);
        ctx.write_fcr(31, mode);
        ctx.set_d_bits(2, 0x380f_ffff_f000_0000);
        assert_eq!(ctx.try_cvt_s_d_bits(2).unwrap(), 0x0080_0000);
        assert_eq!(ctx.read_fcr(31), mode | 0x1004);
    }
}

#[test]
fn directed_division_at_the_normal_boundary() {
    let mut ctx = RecompContext::new();
    for mode in [2, FS | 2] {
        ctx.write_fcr(31, mode);
        ctx.set_f_bits(2, 0x00bf_ffff);
        ctx.set_f_bits(4, 0x3fc0_0000);
        assert_eq!(ctx.fpu_div_s(0, 2, 4), mode == 2);
        let flags = if mode == 2 {
            CAUSE_E
        } else {
            CAUSE_AND_FLAGS_UI
        };
        assert_eq!(ctx.read_fcr(31), mode | flags);
        ctx.set_d_bits(2, 0x0017_ffff_ffff_ffff);
        ctx.set_d_bits(4, 0x3ff8_0000_0000_0000);
        assert_eq!(ctx.fpu_div_d(0, 2, 4), mode == 2);
        assert_eq!(ctx.read_fcr(31), mode | flags);
    }
}

#[test]
fn flush_replaces_the_previous_cause_and_preserves_its_flag() {
    let mut ctx = RecompContext::new();
    ctx.write_fcr(31, FS);
    ctx.set_f_bits(2, 1.0f32.to_bits());
    ctx.set_f_bits(4, 0);
    assert!(!ctx.fpu_div_s(0, 2, 4));
    assert_eq!(ctx.read_fcr(31), FS | (1 << 15) | (1 << 5));
    ctx.set_f_bits(2, f32::MIN_POSITIVE.to_bits());
    ctx.set_f_bits(4, 0.5f32.to_bits());
    assert!(!ctx.fpu_mul_s(0, 2, 4));
    assert_eq!(ctx.read_fcr(31), FS | CAUSE_AND_FLAGS_UI | (1 << 5));
}

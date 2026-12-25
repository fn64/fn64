//! COP1 arithmetic against what a VR4300 gave for 28 million random operands.
//!
//! nemu64-test (MIT) `cop1/randomized.rs` runs each operation on random bits, NaNs
//! and denormals included, with FS and the rounding mode counting up, and hashes
//! every result and FCSR. These are the hashes that it expects of its stress tests.
//! The hardware suite only runs the short ones.

use fn64_cpu_runtime::RecompContext;

/// PCG-XSH-RR with the state and constants of oorandom (MIT) `Rand32`, seed 0.
struct Rand32(u64);

impl Rand32 {
    fn new() -> Self {
        let mut random = Self(0);
        random.next();
        random.next();
        random
    }

    fn next(&mut self) -> u32 {
        const INCREMENT: u64 = 1442695040888963407 << 1 | 1;
        let old = self.0;
        self.0 = old
            .wrapping_mul(6364136223846793005)
            .wrapping_add(INCREMENT);
        ((((old >> 18) ^ old) >> 27) as u32).rotate_right((old >> 59) as u32)
    }
}

/// oorandom `Rand64`, seed 0.
struct Rand64(u128);

impl Rand64 {
    fn new() -> Self {
        let mut random = Self(0);
        random.next();
        random.next();
        random
    }

    fn next(&mut self) -> u64 {
        const INCREMENT: u128 = 0x2FE0E169_FFBD06E3_5BC307BD_4D2F814F << 1 | 1;
        let old = self.0;
        self.0 = old
            .wrapping_mul(47026247687942121848144207491837523525)
            .wrapping_add(INCREMENT);
        ((((old >> 29) ^ old) >> 58) as u64).rotate_right((old >> 122) as u32)
    }
}

/// f4 = the operation of f0 and f2.
type Operation = fn(&mut RecompContext);

/// A trap leaves f4 as the operation before it did, and FCSR as the handler
/// reads it.
fn hash(operation: Operation, iterations: u32, mut operands: impl FnMut() -> [u64; 2]) -> u64 {
    let mut ctx = RecompContext::new();
    ctx.cop0_status = 1 << 29 | 1 << 26;
    let mut hash = 0u64;
    for i in 0..iterations {
        let [f0, f2] = operands();
        ctx.set_d_bits(0, f0);
        ctx.set_d_bits(2, f2);
        ctx.write_fcr(31, (i & 1) << 24 | (i >> 1) & 3);
        operation(&mut ctx);
        for value in [ctx.d_bits(4), ctx.read_fcr(31).into()] {
            hash = hash.wrapping_mul(397) ^ value;
        }
    }
    hash
}

#[test]
fn random_operands_give_the_hashes_of_the_hardware() {
    let singles: [(&str, Operation, u32, u64); 7] = [
        (
            "add.s",
            |ctx| _ = ctx.fpu_add_s(4, 0, 2),
            3_000_000,
            0x464cfdae544a9be0,
        ),
        (
            "sub.s",
            |ctx| _ = ctx.fpu_sub_s(4, 0, 2),
            3_000_000,
            0x5906d66d6ed35481,
        ),
        (
            "mul.s",
            |ctx| _ = ctx.fpu_mul_s(4, 0, 2),
            2_000_000,
            0xd6fcbec0926cc113,
        ),
        (
            "div.s",
            |ctx| _ = ctx.fpu_div_s(4, 0, 2),
            2_000_000,
            0x76efe398daa10453,
        ),
        (
            "sqrt.s",
            |ctx| _ = ctx.fpu_sqrt_s(4, 0),
            2_000_000,
            0x4fde48202eec2625,
        ),
        (
            "cvt.s.w",
            |ctx| {
                if let Ok(bits) = ctx.try_cvt_s_w_bits(0) {
                    ctx.set_fd_bits(4, bits);
                }
            },
            2_000_000,
            0x1adc160325245c23,
        ),
        (
            "cvt.w.s",
            |ctx| {
                if let Ok(value) = ctx.try_fpu_to_i32_s(0, None) {
                    ctx.set_fd_bits(4, value as u32);
                }
            },
            2_000_000,
            0x1e1b3c375a34d773,
        ),
    ];
    let doubles: [(&str, Operation, u32, u64); 5] = [
        (
            "add.d",
            |ctx| _ = ctx.fpu_add_d(4, 0, 2),
            3_000_000,
            0x25d261c14617031e,
        ),
        (
            "sub.d",
            |ctx| _ = ctx.fpu_sub_d(4, 0, 2),
            3_000_000,
            0xe6dee76e5196222f,
        ),
        (
            "mul.d",
            |ctx| _ = ctx.fpu_mul_d(4, 0, 2),
            2_000_000,
            0xe2c05aaec9cc1dc4,
        ),
        (
            "div.d",
            |ctx| _ = ctx.fpu_div_d(4, 0, 2),
            2_000_000,
            0xf64eb203f41fe776,
        ),
        (
            "sqrt.d",
            |ctx| _ = ctx.fpu_sqrt_d(4, 0),
            2_000_000,
            0x88edc4c0aec12da4,
        ),
    ];

    let mut wrong = Vec::new();
    for (name, operation, iterations, expected) in singles {
        let mut random = Rand32::new();
        let operands = || [random.next().into(), random.next().into()];
        if hash(operation, iterations, operands) != expected {
            wrong.push(name);
        }
    }
    for (name, operation, iterations, expected) in doubles {
        let mut random = Rand64::new();
        if hash(operation, iterations, || [random.next(), random.next()]) != expected {
            wrong.push(name);
        }
    }
    assert!(wrong.is_empty(), "not the hardware's results: {wrong:?}");
}

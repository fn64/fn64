use fn64_cpu_runtime::{AotMiss, BankId, GuestPc, Rdram};
use sha2::{Digest, Sha256};

/// Verify a short immutable executable image without hashing on the matching
/// hot path.
///
/// The expected digest remains the admitted image identity reported by an
/// [`AotMiss`]. Only a mismatch materializes and hashes the live bytes.
/// The miss also identifies the first differing byte in guest address order.
/// This is intended for tiny, frequently entered vector images where SHA-256
/// setup dominates the actual comparison.
pub fn verify_precompiled_words(
    expected_bank: BankId,
    va_start: GuestPc,
    expected_words: &[u32],
    expected_sha256: [u8; 32],
    mem: &Rdram<'_>,
) -> Result<(), AotMiss> {
    assert!(va_start.is_instruction_aligned());
    let byte_len = u32::try_from(
        expected_words
            .len()
            .checked_mul(4)
            .expect("precompiled word image length overflow"),
    )
    .expect("precompiled word image exceeds u32 length");
    for (index, expected_word) in expected_words.iter().copied().enumerate() {
        let offset = u32::try_from(index)
            .expect("precompiled word index exceeds u32")
            .checked_mul(4)
            .expect("precompiled word offset overflow");
        let pc = va_start
            .get()
            .checked_add(offset)
            .expect("precompiled word image range overflow");
        let address = 0xffff_ffff_0000_0000u64 | u64::from(pc);
        let difference = mem.load_w(address) as u32 ^ expected_word;
        if difference != 0 {
            let bytes = (0..byte_len)
                .map(|byte_offset| {
                    mem.load_bu(
                        0xffff_ffff_0000_0000u64
                            | u64::from(
                                va_start
                                    .get()
                                    .checked_add(byte_offset)
                                    .expect("precompiled word image range overflow"),
                            ),
                    )
                })
                .collect::<Vec<_>>();
            return Err(AotMiss {
                expected_bank,
                va_start,
                byte_len,
                expected_sha256,
                actual_sha256: Sha256::digest(bytes).into(),
                // Guest words are big-endian, so the first byte is the high byte.
                first_diff_offset: Some(offset + difference.leading_zeros() / 8),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_cpu_runtime::verify_precompiled_image;

    #[test]
    fn word_admission_matches_full_image_miss_evidence() {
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
        let bank = BankId::new(0x4321);
        let start = GuestPc::new(0x8000_0180);
        let base = 0xffff_ffff_0000_0000 | u64::from(start.get());
        for (index, word) in words.iter().copied().enumerate() {
            mem.store_w(base + index as u64 * 4, word);
        }
        assert_eq!(
            verify_precompiled_words(bank, start, &words, expected, &mem),
            Ok(())
        );

        let byte_len = size_of_val(&words) as u32;
        for offset in 0..byte_len {
            let address = base + u64::from(offset);
            let original = u32::from(mem.load_bu(address));
            mem.store_b(address, original ^ 1);
            let word_miss = verify_precompiled_words(bank, start, &words, expected, &mem)
                .expect_err("changed vector word must fail closed");
            let image_miss = verify_precompiled_image(bank, start, byte_len, expected, &mem)
                .expect_err("the full-image gate must see the same changed bytes");
            assert_eq!(image_miss.first_diff_offset, None);
            assert_eq!(
                word_miss,
                AotMiss {
                    first_diff_offset: Some(offset),
                    ..image_miss
                }
            );
            mem.store_b(address, original);
        }
    }
}

//! Desktop archive boundary. The session owns machine conversion, save
//! policy, history and atomic publication. The container owns all parsing.
use crate::container::{
    self, ArchiveInspection, ArchiveStatus, MediaItem, OptionalOutcome, SaveArchiveBuilder,
};
use crate::manifest::{Card, MediaKind, ModProfilePolicy, Picture, SessionPolicy};
use fn64_session::save_states::{
    projection, ExtensionCheckpoint, InGameSaves, ModProfileStatePolicy, SlotMeta, SlotThumbnail,
    StateArchive, StateFileError, THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH,
};
use fn64_session::timing::{CURRENT_DEFAULT_CLOCK, CURRENT_DEFAULT_RDP_POLICY};
use StateFileError::Damaged;

type Result<T> = std::result::Result<T, StateFileError>;

/// Also works for files outside the active game's four slots, including a
/// development save whose slot now has a newer archive beside it.
pub(crate) fn recover_file(source: &std::path::Path) -> Result<(std::path::PathBuf, bool)> {
    use fn64_session::save_states::{read_bounded, write_new};
    let input = read_bounded(std::fs::File::open(source)?)?;
    let (bytes, partial) = recover(&input, None)?;
    let output = source.with_extension("recovered.fn64save");
    write_new(&output, &bytes)?;
    Ok((output, partial))
}

#[derive(Debug)]
pub(super) struct Desktop;

fn hex(digest: [u8; 32]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(hex: &str) -> Result<[u8; 32]> {
    if !hex.is_ascii() || hex.len() != 64 {
        return Err(Damaged);
    }
    let mut bytes = [0; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| Damaged)?;
    }
    Ok(bytes)
}

fn failure(error: impl std::fmt::Display) -> StateFileError {
    StateFileError::Archive(error.to_string())
}

fn development(bytes: &[u8]) -> bool {
    bytes.starts_with(b"fn64stat") || bytes.starts_with(b"fn64sta2")
}

fn inspect(rom: [u8; 32], bytes: &[u8]) -> Result<ArchiveInspection> {
    if development(bytes) {
        return Err(StateFileError::Development);
    }
    let archive = container::inspect_archive(bytes, Some(&hex(rom)));
    match archive.status {
        ArchiveStatus::ReadyState => Ok(archive),
        ArchiveStatus::ReadyMediaOnly => Err(StateFileError::MediaOnly),
        ArchiveStatus::NeedsNewerContainer { found_container } => {
            Err(StateFileError::NewerVersion {
                kind: "container",
                found: found_container,
            })
        }
        ArchiveStatus::NeedsNewerMachine { found_format } => Err(StateFileError::NewerVersion {
            kind: "machine",
            found: found_format,
        }),
        ArchiveStatus::DifferentGame { .. } => Err(StateFileError::OtherRom),
        ArchiveStatus::InvalidMachine(_) | ArchiveStatus::Damaged(_) => Err(Damaged),
    }
}

fn read_card(archive: ArchiveInspection) -> Result<SlotMeta> {
    let policy = archive.manifest.ok_or(Damaged)?.session.unwrap_or_default();
    let card = match archive.card {
        OptionalOutcome::Present(card) => card,
        _ => Card::default(),
    };
    let thumbnail = match archive.picture {
        OptionalOutcome::Present(picture) => {
            SlotThumbnail::new(THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT, picture.into_bytes())
        }
        _ => None,
    };
    let extension_checkpoint = archive
        .extension_bin
        .map(|bytes| {
            ExtensionCheckpoint::decode(&bytes).map_err(|_| StateFileError::ExtensionMismatch)
        })
        .transpose()?;
    let mod_profile = policy
        .mod_profile
        .map(|p| -> Result<_> {
            Ok(ModProfileStatePolicy {
                receipt_sha256: digest(&p.receipt_sha256)?,
                simulation_policy_sha256: digest(&p.simulation_policy_sha256)?,
            })
        })
        .transpose()?;
    Ok(SlotMeta {
        title: card.title,
        note: card.note,
        saved_at_unix_ms: card.saved_at_ms,
        play_time_secs: card.play_time_s,
        thumbnail,
        memory_rules_digest: policy
            .memory_rules_digest
            .as_deref()
            .map(digest)
            .transpose()?,
        memory_rules_fired_sequences: policy.memory_rules_fired_sequences,
        mod_profile,
        extension_checkpoint,
    })
}

impl StateArchive for Desktop {
    fn encode(&self, rom: [u8; 32], meta: &SlotMeta, owners: &[u8]) -> Result<Vec<u8>> {
        let (machine, saves) = projection::separate(owners)?;
        let mut media = Vec::new();
        if let Some(bytes) = saves.cartridge {
            let kind = MediaKind::from_cart_chip(machine.cart.chip_kind).ok_or(Damaged)?;
            media.push(MediaItem::cartridge(kind, bytes).map_err(failure)?);
        }
        for (index, image) in saves.controller_paks.into_iter().enumerate() {
            if let Some(bytes) = image {
                let pak = machine.ports.ports[index].pak.ok_or(Damaged)?;
                media.push(
                    MediaItem::controller_pak(
                        index as u8 + 1,
                        pak.bank_count,
                        pak.active_bank,
                        bytes,
                    )
                    .map_err(failure)?,
                );
            }
        }
        let policy = SessionPolicy {
            memory_rules_digest: meta.memory_rules_digest.map(hex),
            memory_rules_fired_sequences: meta.memory_rules_fired_sequences.clone(),
            mod_profile: meta.mod_profile.map(|p| ModProfilePolicy {
                receipt_sha256: hex(p.receipt_sha256),
                simulation_policy_sha256: hex(p.simulation_policy_sha256),
            }),
            extension_checkpoint: None,
        };
        let card = Card {
            title: meta.title.clone(),
            note: meta.note.clone(),
            saved_at_ms: meta.saved_at_unix_ms,
            play_time_s: meta.play_time_secs,
            capture_instant: Some(machine.clocks.sim_time),
            ..Card::default()
        };
        container::write_archive(&SaveArchiveBuilder {
            save_id: container::sha256_hex(owners),
            revision: 1,
            game_sha256: hex(rom),
            media,
            machine: Some(machine),
            session: (policy != SessionPolicy::default()).then_some(policy),
            extension_bin: meta.extension_checkpoint.map(|cp| cp.encode().to_vec()),
            card: Some(card),
            picture: meta
                .thumbnail
                .as_ref()
                .map(|t| Picture::try_new(t.rgba().to_vec()))
                .transpose()
                .map_err(failure)?,
        })
        .map_err(failure)
    }

    fn metadata(&self, rom: [u8; 32], bytes: &[u8]) -> Result<SlotMeta> {
        read_card(inspect(rom, bytes)?)
    }

    fn decode(&self, rom: [u8; 32], bytes: &[u8]) -> Result<(SlotMeta, Vec<u8>)> {
        let mut archive = inspect(rom, bytes)?;
        let mut machine = archive.machine.take().ok_or(Damaged)?;
        let (clock, policy) = fn64_abi::save_state::live_timing();
        machine
            .adapt_timing_for_live(
                clock,
                policy,
                clock != CURRENT_DEFAULT_CLOCK || policy != CURRENT_DEFAULT_RDP_POLICY,
            )
            .map_err(|e| StateFileError::Timing(e.to_string()))?;
        let mut saves = InGameSaves {
            cartridge: None,
            controller_paks: [const { None }; 4],
        };
        for medium in archive.recovered_media.drain(..) {
            match medium.descriptor.port {
                Some(n @ 1..=4) => saves.controller_paks[usize::from(n - 1)] = Some(medium.bytes),
                None => saves.cartridge = Some(medium.bytes),
                _ => return Err(Damaged),
            }
        }
        Ok((read_card(archive)?, projection::join(*machine, saves)?))
    }
}

/// Rebuild only individually verified members. The caller must publish under
/// a new name and must never open the source for writing.
pub(super) fn recover(bytes: &[u8], expected: Option<[u8; 32]>) -> Result<(Vec<u8>, bool)> {
    let id = format!("recovered-{}", container::sha256_hex(bytes));
    if development(bytes) {
        let report = crate::legacy::recover_from_bytes(bytes).map_err(failure)?;
        if expected.is_some_and(|rom| rom != report.rom_sha256) {
            return Err(StateFileError::OtherRom);
        }
        let unfinished = matches!(
            report.cartridge,
            crate::legacy::CartridgeRecovery::UnfinishedEepromWrite
        );
        if !report.has_recoverable_media() {
            return Err(failure(report.player_summary()));
        }
        return Ok((
            report.to_media_only_archive(id, None).map_err(failure)?,
            unfinished,
        ));
    }
    let archive = container::inspect_archive(bytes, None);
    if let ArchiveStatus::NeedsNewerContainer { found_container } = archive.status {
        return Err(StateFileError::NewerVersion {
            kind: "container",
            found: found_container,
        });
    }
    let game_sha256 = archive.manifest.ok_or(Damaged)?.game.sha256;
    if expected.is_some_and(|rom| hex(rom) != game_sha256) {
        return Err(StateFileError::OtherRom);
    }
    if archive.recovered_media.is_empty() {
        return Err(failure("No intact in-game saves were found."));
    }
    let media = archive
        .recovered_media
        .into_iter()
        .map(|m| MediaItem {
            kind: m.descriptor.kind,
            port: m.descriptor.port,
            banks: m.descriptor.banks,
            active_bank: m.descriptor.active_bank,
            bytes: m.bytes,
        })
        .collect();
    let output = container::write_archive(&SaveArchiveBuilder {
        save_id: id,
        revision: 1,
        game_sha256,
        media,
        machine: None,
        session: None,
        extension_bin: None,
        card: None,
        picture: None,
    })
    .map_err(failure)?;
    Ok((output, !archive.failed_media.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    const BASIC: &[u8] =
        include_bytes!("../../../fn64-save-format/fixtures/v26_state_basic.fn64save");
    const MEDIA: &[u8] =
        include_bytes!("../../../fn64-save-format/fixtures/v26_media_only.fn64save");
    const OLDER: &[u8] =
        include_bytes!("../../../fn64-save-format/fixtures/v26_older_clock.fn64save");

    fn game() -> [u8; 32] {
        Sha256::digest(b"fn64-synthetic-test-cartridge-v1").into()
    }

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add(((i * 31) ^ (i >> 3)) as u8))
            .collect()
    }

    fn recovered_copy(input: &[u8], extension: &str, partial: bool) -> ArchiveInspection {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join(format!("test.{extension}"));
        std::fs::write(&source, input).unwrap();
        let (path, incomplete) = recover_file(&source).unwrap();
        assert_eq!(incomplete, partial);
        let output = std::fs::read(&path).unwrap();
        assert!(
            recover_file(&source).is_err(),
            "never replace earlier recovery"
        );
        assert_eq!(std::fs::read(&path).unwrap(), output);
        assert_eq!(
            Sha256::digest(std::fs::read(&source).unwrap()),
            Sha256::digest(input)
        );
        let recovered = container::inspect_archive(&output, Some(&hex(game())));
        assert_eq!(recovered.status, ArchiveStatus::ReadyMediaOnly);
        assert!(recovered.machine.is_none());
        recovered
    }

    #[test]
    fn historical_development_files_refuse_console_load_and_recover_exact_media() {
        type PakPattern = (u8, u8, usize);
        type LegacyCase<'a> = (&'a str, u8, usize, &'a [PakPattern]);
        let cases: [LegacyCase<'_>; 5] = [
            ("v1_fn64stat", 0xa1, 2048, &[(1, 0xb1, 1), (2, 0xb2, 2)]),
            ("v1_fn64sta2", 0xa2, 32768, &[(1, 0xb1, 1), (3, 0xb3, 1)]),
            ("v2_fn64sta2", 0xa3, 131072, &[(2, 0xb2, 2), (4, 0xb4, 1)]),
            ("v25_fn64sta2", 0xa4, 512, &[(1, 0xb1, 1), (2, 0xb3, 1)]),
            ("v25_unfinished_eeprom", 0, 0, &[(1, 0xb1, 1)]),
        ];
        for (name, seed, len, paks) in cases {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../fn64-save-format/fixtures/legacy")
                .join(format!("{name}.fn64state"));
            let input = std::fs::read(path).unwrap();
            assert!(matches!(
                Desktop.decode(game(), &input),
                Err(StateFileError::Development)
            ));
            let recovered = recovered_copy(&input, "fn64state", len == 0);
            let media = &recovered.recovered_media;
            assert_eq!(media.len(), paks.len() + usize::from(len != 0));
            if len != 0 {
                assert!(media
                    .iter()
                    .any(|m| m.descriptor.port.is_none() && m.bytes == pattern(seed, len)));
            }
            for &(port, seed, banks) in paks {
                let pak = media
                    .iter()
                    .find(|m| m.descriptor.port == Some(port))
                    .unwrap();
                assert!(pak.bytes == pattern(seed, 32768 * banks));
            }
        }
    }

    #[test]
    fn damaged_machine_does_not_hide_intact_media() {
        let payload = container::raw_compressed_member_slice(BASIC, "machine.bin").unwrap();
        let offset = payload.as_ptr() as usize - BASIC.as_ptr() as usize;
        let mut damaged = BASIC.to_vec();
        damaged[offset + payload.len() / 2] ^= 0x80;
        let truncated = &BASIC[..offset + payload.len() / 2];
        for input in [damaged.as_slice(), truncated] {
            assert!(matches!(
                Desktop.decode(game(), input),
                Err(StateFileError::Damaged)
            ));
            let archive = recovered_copy(input, "fn64save", false);
            assert_eq!(archive.recovered_media.len(), 2);
            assert!(archive.recovered_media[0].bytes == pattern(0x11, 512));
            assert!(archive.recovered_media[1].bytes == pattern(0x22, 32768));
        }
    }

    #[test]
    fn older_default_timing_and_card_round_trip_through_host_codec() {
        let (mut meta, owners) = Desktop.decode(game(), OLDER).unwrap();
        let (machine, _) = projection::separate(&owners).unwrap();
        assert_eq!(machine.timing.clock.as_str(), CURRENT_DEFAULT_CLOCK);
        meta.title = Some("Section 1".into());
        meta.note = Some("Before the gate".into());
        meta.play_time_secs = Some(123);
        meta.saved_at_unix_ms = Some(456);
        meta.thumbnail = SlotThumbnail::new(160, 120, pattern(0xab, 160 * 120 * 4));
        let output = Desktop.encode(game(), &meta, &owners).unwrap();
        let (read, decoded) = Desktop.decode(game(), &output).unwrap();
        assert_eq!(read, meta);
        assert!(decoded == owners);
        use fn64_cpu_runtime::cpi::{set_issue_timing, TransferPolicy};
        set_issue_timing(Some(TransferPolicy::Carry));
        let result = Desktop.decode(game(), OLDER);
        set_issue_timing(None);
        assert!(matches!(result, Err(StateFileError::Timing(_))));
    }

    #[test]
    fn malformed_archives_do_not_panic_in_host_reader() {
        let mut cases = 0;
        let mut check = |input: &[u8]| {
            let _ = Desktop.decode(game(), input);
            cases += 1;
        };
        for fixture in [BASIC, MEDIA] {
            for n in 0..128 {
                check(&fixture[..n * fixture.len() / 128]);
                check(&fixture[..fixture.len() - n - 1]);
            }
            for n in 0..64 {
                let mut changed = fixture.to_vec();
                let at = n * changed.len() / 64;
                changed[at..at + 4].fill(0xff);
                check(&changed);
            }
        }
        assert_eq!(cases, 640);
    }
}

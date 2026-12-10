use std::fs;
use std::sync::Arc;
use std::time::Duration;

use super::test_fixtures::{SYNTHETIC_SINE_FLAC, SYNTHETIC_SINE_OGG};
use super::*;
use crate::AudioPresentationControls;

fn encode_wav(
    format_tag: u16,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    data: &[u8],
) -> Vec<u8> {
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&format_tag.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn make_stereo_pcm16_wav(sample_rate: u32, pairs: &[(i16, i16)]) -> Vec<u8> {
    let mut data = Vec::with_capacity(pairs.len() * 4);
    for &(l, r) in pairs {
        data.extend_from_slice(&l.to_le_bytes());
        data.extend_from_slice(&r.to_le_bytes());
    }
    encode_wav(1, 2, sample_rate, 16, &data)
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fn64-audio-pack-test-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn decode_wav_supports_pcm8_16_24_32_float32_mono_stereo_and_rejects_corrupt() {
    // PCM16 stereo.
    let wav16 = make_stereo_pcm16_wav(44_100, &[(16_384, -16_384), (0, 32_767)]);
    let d16 = decode_audio_bytes(&wav16, Some(AudioFormat::Wav)).expect("decode PCM16 WAV");
    assert_eq!(d16.sample_rate_hz, 44_100);
    assert_eq!(d16.frame_count(), 2);
    assert!((d16.stereo_samples[0] - 0.5).abs() < 1e-4);
    assert!((d16.stereo_samples[1] + 0.5).abs() < 1e-4);

    // PCM8 mono upmixes to identical stereo channels.
    let wav8 = encode_wav(1, 1, 22_050, 8, &[128, 192, 64]);
    let d8 = decode_wav(&wav8).expect("decode PCM8 mono WAV");
    assert_eq!(d8.frame_count(), 3);
    assert!((d8.stereo_samples[0]).abs() < 1e-6);
    assert!((d8.stereo_samples[2] - 0.5).abs() < 1e-4);
    assert_eq!(d8.stereo_samples[2], d8.stereo_samples[3]);
    assert!((d8.stereo_samples[4] + 0.5).abs() < 1e-4);

    // PCM24 mono.
    let s24: i32 = 4_194_304; // +0.5
    let b24 = s24.to_le_bytes();
    let wav24 = encode_wav(1, 1, 48_000, 24, &[b24[0], b24[1], b24[2]]);
    let d24 = decode_wav(&wav24).expect("decode PCM24 WAV");
    assert!((d24.stereo_samples[0] - 0.5).abs() < 1e-5);

    // IEEE float32 stereo.
    let mut fdata = Vec::new();
    for v in [0.25f32, -0.75f32] {
        fdata.extend_from_slice(&v.to_le_bytes());
    }
    let wavf = encode_wav(3, 2, 48_000, 32, &fdata);
    let df = decode_wav(&wavf).expect("decode IEEE f32 WAV");
    assert!((df.stereo_samples[0] - 0.25).abs() < 1e-6);
    assert!((df.stereo_samples[1] + 0.75).abs() < 1e-6);

    // Non-finite IEEE float sample rejected loudly.
    let mut nan_data = Vec::new();
    nan_data.extend_from_slice(&f32::NAN.to_le_bytes());
    nan_data.extend_from_slice(&0.0f32.to_le_bytes());
    let wav_nan = encode_wav(3, 2, 48_000, 32, &nan_data);
    assert!(matches!(
        decode_wav(&wav_nan),
        Err(AudioPackError::NonFiniteSample)
    ));

    // Truncated / bogus WAV fails loudly.
    assert!(matches!(
        decode_wav(b"RIFF\x10\x00\x00\x00WAVEfmt "),
        Err(AudioPackError::InvalidWav(_))
    ));
    // Unsupported 3-channel WAV fails loudly.
    let wav3ch = encode_wav(1, 3, 48_000, 16, &[0u8; 6]);
    assert!(matches!(
        decode_wav(&wav3ch),
        Err(AudioPackError::InvalidChannelCount { channels: 3 })
    ));

    // PCM32 stereo + odd-length JUNK chunk tests RIFF even-byte padding.
    let s32_l: i32 = 1_073_741_824; // +0.5
    let s32_r: i32 = -1_073_741_824; // -0.5
    let mut wav_padded = Vec::new();
    let junk_payload = b"ODD"; // 3 bytes -> needs 1 pad byte
    let mut data32 = Vec::new();
    data32.extend_from_slice(&s32_l.to_le_bytes());
    data32.extend_from_slice(&s32_r.to_le_bytes());
    let body_len = 4 + (8 + 4) + (8 + 16) + (8 + data32.len());
    wav_padded.extend_from_slice(b"RIFF");
    wav_padded.extend_from_slice(&(body_len as u32).to_le_bytes());
    wav_padded.extend_from_slice(b"WAVE");
    wav_padded.extend_from_slice(b"JUNK");
    wav_padded.extend_from_slice(&(junk_payload.len() as u32).to_le_bytes());
    wav_padded.extend_from_slice(junk_payload);
    wav_padded.push(0); // RIFF even-byte pad
    wav_padded.extend_from_slice(b"fmt ");
    wav_padded.extend_from_slice(&16u32.to_le_bytes());
    wav_padded.extend_from_slice(&1u16.to_le_bytes());
    wav_padded.extend_from_slice(&2u16.to_le_bytes());
    wav_padded.extend_from_slice(&48_000u32.to_le_bytes());
    wav_padded.extend_from_slice(&(48_000u32 * 8).to_le_bytes());
    wav_padded.extend_from_slice(&8u16.to_le_bytes());
    wav_padded.extend_from_slice(&32u16.to_le_bytes());
    wav_padded.extend_from_slice(b"data");
    wav_padded.extend_from_slice(&(data32.len() as u32).to_le_bytes());
    wav_padded.extend_from_slice(&data32);
    let d32 = decode_wav(&wav_padded).expect("decode PCM32 WAV with odd JUNK chunk");
    assert!((d32.stereo_samples[0] - 0.5).abs() < 1e-6);
    assert!((d32.stereo_samples[1] + 0.5).abs() < 1e-6);

    // WAVE_FORMAT_EXTENSIBLE carrying IEEE float32.
    let mut ext_fmt = Vec::new();
    ext_fmt.extend_from_slice(&0xFFFEu16.to_le_bytes());
    ext_fmt.extend_from_slice(&2u16.to_le_bytes());
    ext_fmt.extend_from_slice(&48_000u32.to_le_bytes());
    ext_fmt.extend_from_slice(&(48_000u32 * 8).to_le_bytes());
    ext_fmt.extend_from_slice(&8u16.to_le_bytes());
    ext_fmt.extend_from_slice(&32u16.to_le_bytes());
    ext_fmt.extend_from_slice(&22u16.to_le_bytes()); // cbSize
    ext_fmt.extend_from_slice(&32u16.to_le_bytes()); // validBitsPerSample
    ext_fmt.extend_from_slice(&3u32.to_le_bytes()); // speaker mask L|R
    ext_fmt.extend_from_slice(&[
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B,
        0x71,
    ]);
    let mut ext_wav = Vec::new();
    let ext_body = 4 + (8 + ext_fmt.len()) + (8 + fdata.len());
    ext_wav.extend_from_slice(b"RIFF");
    ext_wav.extend_from_slice(&(ext_body as u32).to_le_bytes());
    ext_wav.extend_from_slice(b"WAVE");
    ext_wav.extend_from_slice(b"fmt ");
    ext_wav.extend_from_slice(&(ext_fmt.len() as u32).to_le_bytes());
    ext_wav.extend_from_slice(&ext_fmt);
    ext_wav.extend_from_slice(b"data");
    ext_wav.extend_from_slice(&(fdata.len() as u32).to_le_bytes());
    ext_wav.extend_from_slice(&fdata);
    let dext = decode_wav(&ext_wav).expect("decode WAVE_FORMAT_EXTENSIBLE float32");
    assert!((dext.stereo_samples[0] - 0.25).abs() < 1e-6);
    assert!((dext.stereo_samples[1] + 0.75).abs() < 1e-6);
}

#[test]
fn decode_flac_and_ogg_vorbis_fixtures_produce_expected_stereo_waveforms() {
    let flac = decode_audio_bytes(SYNTHETIC_SINE_FLAC, Some(AudioFormat::Flac))
        .expect("decode synthetic FLAC");
    assert_eq!(flac.sample_rate_hz, 22_050);
    assert_eq!(flac.frame_count(), 128);
    let flac_peak_l = flac
        .stereo_samples
        .iter()
        .step_by(2)
        .fold(0.0f32, |a, &b| a.max(b.abs()));
    let flac_peak_r = flac
        .stereo_samples
        .iter()
        .skip(1)
        .step_by(2)
        .fold(0.0f32, |a, &b| a.max(b.abs()));
    assert!((flac_peak_l - 0.5).abs() < 0.02, "FLAC L peak={flac_peak_l}");
    assert!((flac_peak_r - 0.25).abs() < 0.02, "FLAC R peak={flac_peak_r}");

    let ogg = decode_audio_bytes(SYNTHETIC_SINE_OGG, Some(AudioFormat::Ogg))
        .expect("decode synthetic Ogg Vorbis");
    assert_eq!(ogg.sample_rate_hz, 22_050);
    assert!(ogg.frame_count() >= 512, "OGG frames={}", ogg.frame_count());
    let ogg_peak_l = ogg
        .stereo_samples
        .iter()
        .step_by(2)
        .fold(0.0f32, |a, &b| a.max(b.abs()));
    let ogg_peak_r = ogg
        .stereo_samples
        .iter()
        .skip(1)
        .step_by(2)
        .fold(0.0f32, |a, &b| a.max(b.abs()));
    assert!(ogg_peak_l > 0.25, "OGG L peak={ogg_peak_l}");
    assert!(ogg_peak_r > 0.10, "OGG R peak={ogg_peak_r}");

    // Magic mismatch against expected format fails loudly.
    assert!(matches!(
        decode_audio_bytes(SYNTHETIC_SINE_FLAC, Some(AudioFormat::Ogg)),
        Err(AudioPackError::InvalidOgg(_))
    ));
    assert!(matches!(
        decode_audio_bytes(b"NOT_AUDIO_BYTES", None),
        Err(AudioPackError::UnknownFormat)
    ));
}

#[test]
fn track_id_validation_blocks_path_traversal() {
    assert!(AudioTrackId::try_new("bgm_stage_01").is_ok());
    assert!(AudioTrackId::try_new("title-theme").is_ok());
    for bad in ["", "../escape", "dir/track", "a\\b", "has space", "track.wav"] {
        assert!(
            AudioTrackId::try_new(bad).is_err(),
            "expected {bad:?} to be rejected"
        );
    }
}

#[test]
fn audio_pack_index_enforces_format_precedence_and_manifest_validation() {
    let dir = ScratchDir::new("index");
    let wav = make_stereo_pcm16_wav(48_000, &[(8000, -8000); 32]);
    // Same track id in all 3 formats -> FLAC wins over WAV and OGG.
    fs::write(dir.path().join("main_theme.ogg"), SYNTHETIC_SINE_OGG).unwrap();
    fs::write(dir.path().join("main_theme.wav"), &wav).unwrap();
    fs::write(dir.path().join("main_theme.flac"), SYNTHETIC_SINE_FLAC).unwrap();
    // WAV wins over OGG.
    fs::write(dir.path().join("menu.ogg"), SYNTHETIC_SINE_OGG).unwrap();
    fs::write(dir.path().join("menu.wav"), &wav).unwrap();
    // OGG standalone.
    fs::write(dir.path().join("victory.ogg"), SYNTHETIC_SINE_OGG).unwrap();

    // Valid pack.json adds loop points and gain.
    fs::write(
        dir.path().join("pack.json"),
        r#"{
            "schema": "fn64.audio-pack.v1",
            "tracks": {
                "main_theme": { "loop_start_frame": 16, "loop_end_frame": 120, "gain": 0.9, "guest_duck": 0.25 }
            }
        }"#,
    )
    .unwrap();

    let index = AudioPackIndex::scan(dir.path()).expect("scan valid pack");
    assert_eq!(index.len(), 3);
    let main_entry = index
        .get(&AudioTrackId::try_new("main_theme").unwrap())
        .unwrap();
    assert_eq!(main_entry.format, AudioFormat::Flac);
    assert_eq!(main_entry.loop_start_frame, Some(16));
    assert_eq!(main_entry.loop_end_frame, Some(120));
    assert!((main_entry.gain - 0.9).abs() < 1e-6);
    assert_eq!(main_entry.guest_duck, Some(0.25));
    assert_eq!(
        index.get(&AudioTrackId::try_new("menu").unwrap()).unwrap().format,
        AudioFormat::Wav
    );
    assert_eq!(
        index
            .get(&AudioTrackId::try_new("victory").unwrap())
            .unwrap()
            .format,
        AudioFormat::Ogg
    );

    // Path traversal inside pack.json fails loudly.
    let bad_dir = ScratchDir::new("bad-manifest");
    fs::write(
        bad_dir.path().join("pack.json"),
        r#"{
            "schema": "fn64.audio-pack.v1",
            "tracks": {
                "evil": { "file": "../secret.wav" }
            }
        }"#,
    )
    .unwrap();
    assert!(matches!(
        AudioPackIndex::scan(bad_dir.path()),
        Err(AudioPackError::InvalidManifest { .. })
    ));
}

#[test]
fn async_loader_decodes_resamples_and_mixes_with_music_sfx_balance() {
    let dir = ScratchDir::new("loader");
    // Constant +0.5 L / -0.5 R WAV at 24 kHz -> resampled to 48 kHz.
    let wav = make_stereo_pcm16_wav(24_000, &[(16_384, -16_384); 64]);
    fs::write(dir.path().join("arena.wav"), &wav).unwrap();
    fs::write(dir.path().join("boss.flac"), SYNTHETIC_SINE_FLAC).unwrap();
    fs::write(dir.path().join("credits.ogg"), SYNTHETIC_SINE_OGG).unwrap();

    let controls = AudioPresentationControls::new();
    controls.set_host_sample_rate_hz(HostSampleRateHz::new(48_000));
    let loader = AudioPackLoader::start(
        AudioPackConfig {
            pack_dir: dir.path().to_path_buf(),
            enabled: true,
        },
        controls.clone(),
    )
    .expect("start audio pack loader");
    assert_eq!(controls.audio_pack_tracks_indexed(), 3);
    assert_eq!(loader.tracks_indexed(), 3);

    // Request WAV track with guest_duck_gain = 0.5, music_volume = 0.4, sfx_volume = 0.5.
    controls.set_music_volume(0.4);
    controls.set_sfx_volume(0.5);
    assert!(loader.request_track(
        AudioTrackRequest::try_new(AudioTrackId::try_new("arena").unwrap(), true, 0.5).unwrap()
    ));
    assert!(loader.wait_for_pending(Duration::from_secs(5)));
    assert_eq!(loader.last_error(), None);
    assert_eq!(controls.active_music_track().as_deref(), Some("arena"));

    // Settle ramp over one buffer, then verify exact steady-state Music + SFX mix:
    // guest = (+0.4, +0.4) * (sfx 0.5 * duck 0.5 = 0.25) = (+0.10, +0.10)
    // music = (+0.5, -0.5) * (music 0.4)                 = (+0.20, -0.20)
    // total = (+0.30, -0.10)
    let mut settle = [0.4f32; 16];
    controls.process_buffer_in_place(&mut settle);
    let mut steady = [0.4f32; 8];
    controls.process_buffer_in_place(&mut steady);
    assert!(
        (steady[0] - 0.30).abs() < 0.02,
        "expected L ~0.30, got {}",
        steady[0]
    );
    assert!(
        (steady[1] - (-0.10)).abs() < 0.02,
        "expected R ~-0.10, got {}",
        steady[1]
    );
    assert!(controls.music_frames_mixed() >= 12);

    // Disabling custom audio pack silences custom music and restores un-ducked guest SFX.
    controls.set_custom_audio_pack_enabled(false);
    let mut ramp_off = [0.4f32; 8];
    controls.process_buffer_in_place(&mut ramp_off);
    let mut sfx_only = [0.4f32; 4];
    controls.process_buffer_in_place(&mut sfx_only);
    // guest = 0.4 * sfx 0.5 * duck 1.0 = 0.20
    assert!((sfx_only[0] - 0.20).abs() < 1e-5);
    assert!((sfx_only[1] - 0.20).abs() < 1e-5);

    // Switch to FLAC, then OGG, then stop.
    controls.set_custom_audio_pack_enabled(true);
    assert!(loader.request_track(AudioTrackRequest::looping(
        AudioTrackId::try_new("boss").unwrap()
    )));
    assert!(loader.wait_for_pending(Duration::from_secs(5)));
    assert_eq!(controls.active_music_track().as_deref(), Some("boss"));
    let mut flac_buf = [0.0f32; 32];
    controls.process_buffer_in_place(&mut flac_buf);
    assert!(flac_buf.iter().any(|&s| s.abs() > 0.01));

    assert!(loader.request_track(AudioTrackRequest::looping(
        AudioTrackId::try_new("credits").unwrap()
    )));
    assert!(loader.wait_for_pending(Duration::from_secs(5)));
    assert_eq!(controls.active_music_track().as_deref(), Some("credits"));
    let mut ogg_buf = [0.0f32; 64];
    controls.process_buffer_in_place(&mut ogg_buf);
    assert!(ogg_buf.iter().any(|&s| s.abs() > 0.01));

    loader.stop_track();
    assert_eq!(controls.active_music_track(), None);
    let mut stopped_ramp = [0.0f32; 8];
    controls.process_buffer_in_place(&mut stopped_ramp);
    let mut stopped_steady = [0.0f32; 8];
    controls.process_buffer_in_place(&mut stopped_steady);
    assert!(stopped_steady.iter().all(|&s| s == 0.0));
}

#[test]
fn non_looping_track_finishes_cleanly_and_reclaims_off_realtime_thread() {
    let controls = AudioPresentationControls::new();
    let decoded = DecodedAudioTrack {
        sample_rate_hz: 48_000,
        stereo_samples: vec![0.5, -0.5, 0.25, -0.25], // 2 stereo frames
    };
    let track = Arc::new(
        PreparedMusicTrack::from_decoded(
            AudioTrackId::try_new("jingle").unwrap(),
            &decoded,
            HostSampleRateHz::new(48_000),
            false,
            None,
            None,
            1.0,
            1.0,
        )
        .unwrap(),
    );
    let weak = Arc::downgrade(&track);
    controls.play_prepared_music_track(track);
    assert_eq!(controls.active_music_track().as_deref(), Some("jingle"));

    // Process 4 stereo frames -> first 2 play the jingle, last 2 are silent, track
    // moves to reclaim queue without deallocating on the audio thread!
    let mut buf = [0.0f32; 8];
    controls.process_buffer_in_place(&mut buf);
    assert!(buf[2].abs() > 0.01);
    assert_eq!(buf[4], 0.0);
    assert_eq!(buf[7], 0.0);
    // Still alive in reclaim_tracks (NOT dropped on realtime thread)!
    assert!(weak.upgrade().is_some());
    assert_eq!(controls.active_music_track(), None);
    // Control thread reclaims it.
    controls.reclaim_retired_tracks();
    assert!(weak.upgrade().is_none());
}

#[test]
fn stop_track_wins_over_in_flight_decode_via_forced_barrier() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = ScratchDir::new("race-stop");
    let wav = make_stereo_pcm16_wav(48_000, &[(16_384, -16_384); 64]);
    fs::write(dir.path().join("theme.wav"), &wav).unwrap();

    let controls = AudioPresentationControls::new();
    let loader = Arc::new(
        AudioPackLoader::start(
            AudioPackConfig {
                pack_dir: dir.path().to_path_buf(),
                enabled: true,
            },
            controls.clone(),
        )
        .expect("start loader"),
    );

    let entered_critical = Arc::new(std::sync::Barrier::new(2));
    let release_publish = Arc::new(std::sync::Barrier::new(2));
    loader.set_in_lock_publish_barriers(Some((
        Arc::clone(&entered_critical),
        Arc::clone(&release_publish),
    )));

    assert!(loader.request_track(AudioTrackRequest::looping(
        AudioTrackId::try_new("theme").unwrap()
    )));
    // Wait until the worker has ALREADY passed the generation check and is
    // paused inside `dispatch_gen` right before publishing `Play`.
    entered_critical.wait();

    // Launch `stop_track()` concurrently on a second thread. Under the old
    // unserialized check-then-publish code, `stop_track()` would complete
    // immediately and push `Stop` before the worker pushed `Play`. Under the
    // `dispatch_gen` lock, `stop_track()` MUST block until the worker finishes
    // publishing `Play`, then push `Stop` strictly afterward.
    let stop_entered = Arc::new(AtomicBool::new(false));
    let stop_finished = Arc::new(AtomicBool::new(false));
    let stopper_loader = Arc::clone(&loader);
    let stop_entered_bg = Arc::clone(&stop_entered);
    let stop_finished_bg = Arc::clone(&stop_finished);
    let stopper = std::thread::spawn(move || {
        stop_entered_bg.store(true, Ordering::Release);
        stopper_loader.stop_track();
        stop_finished_bg.store(true, Ordering::Release);
    });

    while !stop_entered.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(20));
    assert!(
        !stop_finished.load(Ordering::Acquire),
        "stop_track must block on dispatch_gen until worker finishes check-then-publish"
    );

    // Release worker to publish `Play` and drop `dispatch_gen`; `stopper` then
    // acquires `dispatch_gen` and queues `Stop` strictly after `Play`.
    release_publish.wait();
    stopper.join().expect("stopper thread");

    assert!(loader.wait_for_pending(Duration::from_secs(5)));
    assert_eq!(
        controls.active_music_track(),
        None,
        "stopped track must never be revived by a superseded decode"
    );
    let mut buf = [0.0f32; 32];
    controls.process_buffer_in_place(&mut buf);
    assert!(
        buf.iter().all(|&s| s == 0.0),
        "mixer must remain silent after stop beat in-flight decode"
    );
}

#[test]
fn stop_and_track_switch_crossfade_without_step_discontinuity() {
    let controls = AudioPresentationControls::new();
    let track_a = Arc::new(
        PreparedMusicTrack::from_decoded(
            AudioTrackId::try_new("track_a").unwrap(),
            &DecodedAudioTrack {
                sample_rate_hz: 48_000,
                stereo_samples: vec![0.5, 0.5].repeat(64),
            },
            HostSampleRateHz::new(48_000),
            true,
            None,
            None,
            1.0,
            1.0,
        )
        .unwrap(),
    );
    let track_b = Arc::new(
        PreparedMusicTrack::from_decoded(
            AudioTrackId::try_new("track_b").unwrap(),
            &DecodedAudioTrack {
                sample_rate_hz: 48_000,
                stereo_samples: vec![-0.5, -0.5].repeat(64),
            },
            HostSampleRateHz::new(48_000),
            true,
            None,
            None,
            1.0,
            1.0,
        )
        .unwrap(),
    );

    controls.play_prepared_music_track(track_a);
    let mut settle = [0.0f32; 32];
    controls.process_buffer_in_place(&mut settle);
    let mut steady_a = [0.0f32; 32];
    controls.process_buffer_in_place(&mut steady_a);
    assert!((steady_a[30] - 0.5).abs() < 1e-5);

    // Switch from +0.5 track_a to -0.5 track_b across 16 stereo frames:
    // maximum single-frame step must be bounded by the 16-frame linear crossfade
    // (1.0 / 16 = 0.0625), never a 1.0 step jump.
    controls.play_prepared_music_track(track_b);
    let mut xfade = [0.0f32; 32];
    controls.process_buffer_in_place(&mut xfade);
    let mut prev_l = steady_a[30];
    for frame in xfade.chunks_exact(2) {
        let jump = (frame[0] - prev_l).abs();
        assert!(
            jump <= 0.08,
            "track switch step jump too large: {prev_l} -> {} (delta {jump})",
            frame[0]
        );
        prev_l = frame[0];
    }
    assert!((prev_l - (-0.5)).abs() < 1e-5);

    // Stop track_b across 16 stereo frames: ramps smoothly from -0.5 to 0.0.
    controls.stop_music_track();
    let mut fade_out = [0.0f32; 32];
    controls.process_buffer_in_place(&mut fade_out);
    for frame in fade_out.chunks_exact(2) {
        let jump = (frame[0] - prev_l).abs();
        assert!(
            jump <= 0.05,
            "stop fade-out step jump too large: {prev_l} -> {} (delta {jump})",
            frame[0]
        );
        prev_l = frame[0];
    }
    assert!(prev_l.abs() < 1e-5);
}

#[test]
fn over_duration_low_rate_track_and_loop_bounds_fail_loudly() {
    // At 8 kHz, max_source_frames_for_rate is 8000 * 1200 = 9,600,000 frames (20 min).
    assert_eq!(max_source_frames_for_rate(8_000), 8_000 * 1_200);
    // Construct a minimal WAV header claiming > 20 min at 8 kHz (without allocating 10 MB):
    // test resample_stereo_to_host post-resample frame cap directly too.
    let small = DecodedAudioTrack {
        sample_rate_hz: 8_000,
        stereo_samples: vec![0.25, -0.25, 0.25, -0.25], // 2 frames
    };
    // Loop end past track length is rejected loudly instead of clamped silently.
    assert!(matches!(
        PreparedMusicTrack::from_decoded(
            AudioTrackId::try_new("bad_loop").unwrap(),
            &small,
            HostSampleRateHz::new(48_000),
            true,
            Some(0),
            Some(10),
            1.0,
            1.0,
        ),
        Err(AudioPackError::InvalidParameter {
            field: "loop_end_frame",
            ..
        })
    ));

    // Oversized 8 kHz WAV header (9,600,001 1-byte mono frames = ~9.6 MB) fails duration cap.
    let over_frames = max_source_frames_for_rate(8_000) + 1;
    let over_wav = encode_wav(1, 1, 8_000, 8, &vec![128u8; over_frames]);
    assert!(matches!(
        decode_wav(&over_wav),
        Err(AudioPackError::DecodedTrackTooLarge { .. })
    ));
}

#[test]
fn host_sample_rate_mismatch_rejected_and_mid_track_rate_change_retires_cleanly() {
    let controls = AudioPresentationControls::new();
    controls.set_host_sample_rate_hz(HostSampleRateHz::new(44_100));

    let wrong_rate_track = Arc::new(
        PreparedMusicTrack::from_decoded(
            AudioTrackId::try_new("wrong_rate").unwrap(),
            &DecodedAudioTrack {
                sample_rate_hz: 48_000,
                stereo_samples: vec![0.5, 0.5].repeat(16),
            },
            HostSampleRateHz::new(48_000),
            true,
            None,
            None,
            1.0,
            1.0,
        )
        .unwrap(),
    );
    assert!(matches!(
        controls.try_play_prepared_music_track(wrong_rate_track),
        Err(AudioPackError::SampleRateMismatch {
            track_rate_hz: 48_000,
            host_rate_hz: 44_100,
        })
    ));

    // Loader picks up live 44.1 kHz host rate automatically.
    let dir = ScratchDir::new("live-rate");
    let wav = make_stereo_pcm16_wav(48_000, &[(16_384, -16_384); 64]);
    fs::write(dir.path().join("theme.wav"), &wav).unwrap();
    let loader = AudioPackLoader::start(
        AudioPackConfig {
            pack_dir: dir.path().to_path_buf(),
            enabled: true,
        },
        controls.clone(),
    )
    .expect("start loader");
    assert!(loader.request_track(AudioTrackRequest::looping(
        AudioTrackId::try_new("theme").unwrap()
    )));
    assert!(loader.wait_for_pending(Duration::from_secs(5)));
    assert_eq!(loader.last_error(), None);
    assert_eq!(controls.active_music_track().as_deref(), Some("theme"));

    let mut settle = [0.0f32; 32];
    controls.process_buffer_in_place(&mut settle);
    assert!(!controls.take_rate_mismatch());

    // Simulate audio device-loss recovery negotiating 48 kHz mid-track: mixer
    // fades out and retires the 44.1 kHz track and latches rate_mismatch.
    controls.set_host_sample_rate_hz(HostSampleRateHz::new(48_000));
    let mut fade = [0.0f32; 32];
    controls.process_buffer_in_place(&mut fade);
    assert!(controls.take_rate_mismatch());
    assert_eq!(controls.active_music_track(), None);
    let mut silent = [0.0f32; 16];
    controls.process_buffer_in_place(&mut silent);
    assert!(silent.iter().all(|&s| s == 0.0));
}

#[test]
fn missing_or_corrupt_track_request_stops_previous_custom_track() {
    let dir = ScratchDir::new("failed-switch");
    let wav = make_stereo_pcm16_wav(48_000, &[(16_384, -16_384); 64]);
    fs::write(dir.path().join("stage1.wav"), &wav).unwrap();
    // Valid WAV magic bytes so scan indexes it, but truncated header so decode fails.
    fs::write(dir.path().join("corrupt.wav"), b"RIFF\x10\x00\x00\x00WAVEfmt ").unwrap();

    let controls = AudioPresentationControls::new();
    controls.set_host_sample_rate_hz(HostSampleRateHz::new(48_000));
    let loader = AudioPackLoader::start(
        AudioPackConfig {
            pack_dir: dir.path().to_path_buf(),
            enabled: true,
        },
        controls.clone(),
    )
    .expect("start loader");

    // 1. Start playing `stage1` with full guest ducking (`0.0`).
    let mut stage1_req = AudioTrackRequest::looping(AudioTrackId::try_new("stage1").unwrap());
    stage1_req.guest_duck_gain = 0.0;
    assert!(loader.request_track(stage1_req.clone()));
    assert!(loader.wait_for_pending(Duration::from_secs(5)));
    assert_eq!(controls.active_music_track().as_deref(), Some("stage1"));
    let mut mix = [0.4f32; 32];
    controls.process_buffer_in_place(&mut mix);

    // 2. Request a track ID missing from the pack -> returns `false` AND stops `stage1`
    //    so guest audio is restored un-ducked.
    assert!(!loader.request_track(AudioTrackRequest::looping(
        AudioTrackId::try_new("unindexed_boss").unwrap()
    )));
    assert_eq!(controls.active_music_track(), None);
    let mut fade = [0.4f32; 16];
    controls.process_buffer_in_place(&mut fade);
    let mut restored = [0.4f32; 8];
    controls.process_buffer_in_place(&mut restored);
    assert!(
        restored.iter().all(|&s| (s - 0.4).abs() < 1e-5),
        "guest audio must return un-ducked after missing track request, got {restored:?}"
    );

    // 3. Resume `stage1`, then request `corrupt` (indexed, fails decode on worker) ->
    //    worker must record `last_error` AND stop `stage1`.
    assert!(loader.request_track(stage1_req));
    assert!(loader.wait_for_pending(Duration::from_secs(5)));
    assert_eq!(controls.active_music_track().as_deref(), Some("stage1"));
    let mut mix2 = [0.4f32; 32];
    controls.process_buffer_in_place(&mut mix2);

    assert!(loader.request_track(AudioTrackRequest::looping(
        AudioTrackId::try_new("corrupt").unwrap()
    )));
    assert!(loader.wait_for_pending(Duration::from_secs(5)));
    assert!(loader.last_error().is_some());
    assert_eq!(controls.active_music_track(), None);
    let mut fade2 = [0.4f32; 16];
    controls.process_buffer_in_place(&mut fade2);
    let mut restored2 = [0.4f32; 8];
    controls.process_buffer_in_place(&mut restored2);
    assert!(
        restored2.iter().all(|&s| (s - 0.4).abs() < 1e-5),
        "guest audio must return un-ducked after worker decode failure, got {restored2:?}"
    );
}

#[test]
fn stale_non_looping_eof_cannot_clear_newer_track_label() {
    let controls = AudioPresentationControls::new();
    let short = DecodedAudioTrack {
        sample_rate_hz: 48_000,
        stereo_samples: vec![0.5, -0.5, 0.25, -0.25], // 2 stereo frames
    };
    let track1 = Arc::new(
        PreparedMusicTrack::from_decoded(
            AudioTrackId::try_new("jingle_old").unwrap(),
            &short,
            HostSampleRateHz::new(48_000),
            false,
            None,
            None,
            1.0,
            1.0,
        )
        .unwrap(),
    );
    let track2 = Arc::new(
        PreparedMusicTrack::from_decoded(
            AudioTrackId::try_new("theme_new").unwrap(),
            &short,
            HostSampleRateHz::new(48_000),
            false,
            None,
            None,
            1.0,
            1.0,
        )
        .unwrap(),
    );

    controls.play_prepared_music_track(track1);
    // Callback finishes `jingle_old` (gen 1) and writes `ended_generation = 1`.
    let mut buf = [0.0f32; 8];
    controls.process_buffer_in_place(&mut buf);

    // Before UI polls `active_music_track`, a newer track (`theme_new`, gen 2)
    // is queued — leaving `ended_generation == 1` just like the concurrent-EOF
    // interleaving where `jingle_old` hits EOF while `theme_new` is being queued.
    controls.play_prepared_music_track(track2);
    assert_eq!(
        controls.active_music_track().as_deref(),
        Some("theme_new"),
        "stale EOF from generation 1 must not clear generation 2's UI label"
    );

    // Once `theme_new` itself finishes (gen 2), `active_music_track()` clears cleanly.
    let mut buf2 = [0.0f32; 8];
    controls.process_buffer_in_place(&mut buf2);
    assert_eq!(controls.active_music_track(), None);
}

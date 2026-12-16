use super::*;

// The table is process-global; tests that arm it take this lock.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn disarmed_calls_record_nothing() {
    let _guard = serial();
    reset();
    hit(Kind::OsCall, "osRecvMesg_recomp");
    hit_words(Kind::Unmodeled, "mmio.read.shadow", &[0xA430_0000]);
    hit_with(Kind::NeverWritten, "tmem", || {
        unreachable!("detail built while disarmed")
    });
    render_mode("rdp.tri", &[1, 2, 3, 4], true);
    refusal("panic", "boom");
    assert!(snapshot().is_empty());
}

#[test]
fn armed_calls_count_per_key_and_tag() {
    let _guard = serial();
    reset();
    arm();
    hit(Kind::OsCall, "osRecvMesg_recomp");
    hit(Kind::OsCall, "osRecvMesg_recomp");
    hit_words(Kind::Unmodeled, "mmio.read.shadow", &[0xA430_0000]);
    render_mode("rdp.tri", &[0x0010_0000, 0x0f0a_4000], true);
    render_mode("rdp.tri", &[0x0010_0000, 0x0f0a_4000], true);
    render_mode("rdp.tri", &[0x0010_0000, 0x0f0a_4000], false);
    let rows = snapshot();
    reset();
    assert_eq!(
        rows,
        vec![
            Entry {
                kind: Kind::Unmodeled,
                id: "mmio.read.shadow:a4300000".into(),
                tag: Tag::Hit,
                count: 1,
            },
            Entry {
                kind: Kind::RenderMode,
                id: "rdp.tri:00100000:0f0a4000".into(),
                tag: Tag::Admitted,
                count: 2,
            },
            Entry {
                kind: Kind::RenderMode,
                id: "rdp.tri:00100000:0f0a4000".into(),
                tag: Tag::Refused,
                count: 1,
            },
            Entry {
                kind: Kind::OsCall,
                id: "osRecvMesg_recomp".into(),
                tag: Tag::Hit,
                count: 2,
            },
        ]
    );
}

#[test]
fn snapshot_json_escapes_and_names_schema() {
    let _guard = serial();
    reset();
    arm();
    hit_with(Kind::Refusal, "panic", || "a \"quoted\"\\path\nline".into());
    let json = snapshot_json();
    reset();
    assert_eq!(
        json,
        "{\"schema\":\"fn64.diag-census.v1\",\"armed\":true,\"entries\":[\
         {\"kind\":\"refusal\",\"id\":\"panic:a \\\"quoted\\\"\\\\path\\nline\",\
         \"tag\":\"hit\",\"count\":1}],\"timing\":null}"
    );
}

#[test]
#[should_panic(expected = "at most four detail words")]
fn more_than_four_words_is_a_caller_bug() {
    let _guard = serial();
    reset();
    arm();
    let result = std::panic::catch_unwind(|| hit_words(Kind::Unmodeled, "x", &[1, 2, 3, 4, 5]));
    reset();
    std::panic::resume_unwind(result.unwrap_err());
}

#[test]
fn normalize_replaces_numbers_hex_digests_and_paths() {
    assert_eq!(
        normalize_message(
            "raw MMIO read failed: unmodeled register 0xA4300004 at cycle 123456 (len 32)"
        ),
        "raw MMIO read failed: unmodeled register 0xA4300004 at cycle N (len N)"
    );
    assert_eq!(
        normalize_message("digest 3f2a9c0e11aa77b0 mismatch"),
        "digest N mismatch"
    );
    assert_eq!(
        normalize_message("opened /Users/someone/roms/x.z64 failed"),
        "opened <path> failed"
    );
    assert_eq!(
        normalize_message("at /home/u/fn64/crates/fn64-abi/src/pi.rs:12:5"),
        "at <path>/pi.rs"
    );
}

#[test]
fn normalize_keeps_identifiers_that_contain_digits() {
    assert_eq!(
        normalize_message("u32 overflow in fn64_abi::rgba32 tile 7"),
        "u32 overflow in fn64_abi::rgba32 tile N"
    );
    assert_eq!(
        normalize_message("G_AC_DITHER with 2cyc"),
        "G_AC_DITHER with 2cyc"
    );
    assert_eq!(normalize_message("cafe face"), "cafe face");
    assert_eq!(
        normalize_message("stopped after 12 fields."),
        "stopped after N fields."
    );
    assert_eq!(normalize_message("scale 1.5x of 2.25"), "scale 1.5x of N");
}

#[test]
fn normalize_takes_first_line_collapses_space_and_truncates() {
    assert_eq!(normalize_message("a   b\nsecond line"), "a b");
    let long = "x".repeat(MAX_MESSAGE_CHARS + 100);
    assert_eq!(normalize_message(&long).chars().count(), MAX_MESSAGE_CHARS);
}

#[test]
fn normalize_location_is_repo_relative_and_lineless() {
    assert_eq!(
        normalize_location("/Volumes/x/fn64/crates/fn64-abi/src/pi/timing.rs"),
        "crates/fn64-abi/src/pi/timing.rs"
    );
    assert_eq!(
        normalize_location("/Users/u/.cargo/registry/src/foo-1.0/src/lib.rs"),
        "<dep>/lib.rs"
    );
    assert_eq!(normalize_location("src/main.rs"), "src/main.rs");
    assert_eq!(
        normalize_location("/Users/u/fn64/tools/corpus-reel/src/main.rs"),
        "tools/corpus-reel/src/main.rs"
    );
    assert_eq!(normalize_location("/opt/build/x/src/lib.rs"), "<path>/lib.rs");
    assert_eq!(
        normalize_location("/home/u/devtools/private/project/src/main.rs"),
        "<path>/main.rs"
    );
    assert_eq!(normalize_location("C:\\build\\x\\lib.rs"), "<path>/lib.rs");
}

#[test]
fn normalize_merges_volatile_values_consistently() {
    let same = |a: &str, b: &str| assert_eq!(normalize_message(a), normalize_message(b), "{a} / {b}");
    same("timeout at cycle 9999999", "timeout at cycle 10000000");
    same("bad addr deadbeef", "bad addr deadbee1");
    same("bad addr 80001234", "bad addr 8000abcd");
    same("open roms/a.z64 failed", "open roms/b.z64 failed");
    same("open C:\\games\\a.z64 failed", "open C:\\games\\b.z64 failed");
    same("delta -12 frames", "delta -7 frames");
    assert_eq!(normalize_message("open roms/a.z64 failed"), "open <path> failed");
}

#[test]
fn normalize_keeps_numbers_that_name_what_failed() {
    let differ = |a: &str, b: &str| assert_ne!(normalize_message(a), normalize_message(b), "{a} / {b}");
    differ(
        "unsupported MFC0 from COP0 register 17",
        "unsupported MFC0 from COP0 register 21",
    );
    differ("unknown opcode 0x3f", "unknown opcode 0x2e");
    assert_eq!(normalize_message("read/write mismatch"), "read/write mismatch");
    assert_eq!(normalize_message("ratio 1/2 then 3/4"), "ratio N/N then N/N");
}

// The reason follows a long shared stream-location prefix; two refusal
// classes from one stream position must keep distinct ids.
#[test]
fn normalize_keeps_the_reason_after_a_raw_dpc_location() {
    let location = "raw DPC decode failed for workload 7: workload 7 stream 3 (index 1) chunk 12 \
                    source byte offset 0x1a40 stream byte offset 0x340 wire opcode 0x36";
    let copy = normalize_message(&format!(
        "{location}: state-invalid command: G_FILLRECT in copy cycle has no guaranteed public result; use G_TEXRECT"
    ));
    let image = normalize_message(&format!(
        "{location}: state-invalid command: FillRectangle requires staged SetColorImage"
    ));
    assert_ne!(copy, image);
    assert!(copy.ends_with("G_FILLRECT in copy cycle has no guaranteed public result; use G_TEXRECT"));
}

#[test]
fn render_mode_tags_each_draw_by_its_own_plan_verdict() {
    let _guard = serial();
    reset();
    arm();
    render_mode("rdp.draw", &[1], true);
    render_mode("rdp.draw", &[2], false);
    let rows = snapshot();
    reset();
    let tags: Vec<_> = rows.iter().map(|row| (row.id.as_str(), row.tag)).collect();
    assert_eq!(
        tags,
        vec![("rdp.draw:00000001", Tag::Admitted), ("rdp.draw:00000002", Tag::Refused)]
    );
}

#[test]
fn normalize_is_safe_on_multibyte_text_before_numbers() {
    assert_eq!(normalize_message("é 1"), "é N");
    assert_eq!(normalize_message("レジスタ 0x10 と 12"), "レジスタ 0x# と N");
    assert_eq!(normalize_message("register— 17"), "register— N");
    assert_eq!(normalize_message("ü register 17"), "ü register 17");
}

#[test]
fn normalize_drops_command_positions_but_keeps_opcodes() {
    let same = |a: &str, b: &str| assert_eq!(normalize_message(a), normalize_message(b), "{a} / {b}");
    same(
        "standard audio command 7: unknown standard audio ABI opcode 0x10",
        "standard audio command 19: unknown standard audio ABI opcode 0x10",
    );
    assert_ne!(
        normalize_message("standard audio command 7: unknown standard audio ABI opcode 0x10"),
        normalize_message("standard audio command 7: unknown standard audio ABI opcode 0x11"),
    );
    assert_ne!(
        normalize_message("FlashRAM: unsupported command 0x99000000"),
        normalize_message("FlashRAM: unsupported command 0xAA000000"),
    );
}

#[test]
fn normalize_hides_titles_in_quoted_and_redacted_paths() {
    let _guard = serial();
    assert_eq!(
        normalize_message("open \"/Users/u/roms/Some Title (USA).z64\" failed"),
        "open \"<path>\" failed"
    );
    assert_eq!(
        normalize_message("open \"C:\\roms\\Some Title (USA).z64\" failed"),
        "open \"<path>\" failed"
    );
    assert_eq!(
        normalize_message("open \"/roms/Title \\\"Quoted\\\" (USA).z64\" failed"),
        "open \"<path>\" failed"
    );
    redact("/Volumes/roms/Other Title (Europe) (En,Fr).z64");
    let id = normalize_message("bad header in /Volumes/roms/Other Title (Europe) (En,Fr).z64 at 0x40");
    reset();
    assert_eq!(id, "bad header in <rom> at 0x#");
    assert!(REDACTIONS.lock().unwrap().is_empty(), "reset drops redactions");
    assert_eq!(
        normalize_message("open \"C:\\\\roms\\\\Some Title (USA).z64\" failed"),
        "open \"<path>\" failed"
    );
    assert_eq!(
        normalize_message("expected \"foo \\\"bar\\\"\" got \"a\\nb\""),
        "expected \"foo \\\"bar\\\"\" got \"a\\nb\""
    );
}

#[test]
fn counter_reads_tag_each_read_against_the_previous_one() {
    let _guard = serial();
    reset();
    counter_read(0x0410_0010, 7, 100);
    assert!(snapshot().is_empty(), "disarmed reads record nothing");
    arm();
    counter_read(0x0410_0010, 7, 100); // first read
    counter_read(0x0410_0010, 7, 100); // same device time
    counter_read(0x0410_0010, 9, 160); // moved
    counter_read(0x0440_0010, 0, 160); // first read of another register
    counter_read(0x0440_0010, 0, 220); // time moved, value did not
    counter_read(0x0440_0010, 0, 300);
    let rows = snapshot();
    reset();
    let got: Vec<(String, Tag, u64)> = rows.into_iter().map(|e| (e.id, e.tag, e.count)).collect();
    assert_eq!(
        got,
        [
            ("counter.read:04100010".to_owned(), Tag::Hit, 2),
            ("counter.read:04100010".to_owned(), Tag::Advanced, 1),
            ("counter.read:04400010".to_owned(), Tag::Hit, 1),
            ("counter.read:04400010".to_owned(), Tag::Stale, 2),
        ]
    );
    arm();
    counter_read(0x0440_0010, 0, 400);
    let rows = snapshot();
    reset();
    assert_eq!(rows[0].tag, Tag::Hit, "reset forgets the previous reads");
}

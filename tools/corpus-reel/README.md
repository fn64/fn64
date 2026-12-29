# corpus-reel

Private proof of concept: boot each ROM headlessly in emulated time and keep
the evidence: a poster, an MP4 (H.264 + AAC) of the first 1800 fields by default, and a JSON
record, then gather them into one static gallery.

Nothing here names a title or holds a ROM, frame, or video. Outputs go outside
git (default `~/.local/state/pm/fn64-corpus-reel/poc`, dirs 0700, files 0600)
and are for local viewing only.

## Pieces

- `src/` is the Rust capture bin `fn64-corpus-reel`. It cold-boots one ROM
  through the dynamic-mapped runtime (same wiring as the corpus K10 probe),
  steps it unpaced in virtual time, and records one frame per VI field. Host
  audio is replaced by a capturing backend, so no audio device is used.
  The boot destination selects nominal 50 Hz for PAL or 60 Hz for NTSC and
  M-PAL. The video rate, PCM length, mux duration, poster cutoff and record
  `fps` use that same rate. Thus 1800 fields cover 36 s or 30 s respectively.
  A failure before boot has no video rate and reports `fps` zero.
  Library shots retain their original field number and seek by the recorded
  video rate. Legacy videos missing a positive rate use 60 Hz. Stage D
  snapshots retain their 60-field units.
- `input/*.toml` are declarative controller scripts clocked in emulated VI
  fields (`fn64.corpus-reel.input.v1`). One script second remains 60 fields
  for reproducible field indices, or 1.2 nominal PAL seconds.
  `standard.toml` is title-agnostic:
  idle 8 s, then START, A, START, A, then A and stick holds in four
  directions. `attract.toml` is an empty script. Input goes through
  `fn64_abi::set_controller_state`, the same seam the probe uses.
- `reel.py` selects ROMs from a sweep JSONL and an index JSON, runs at most two
  captures at a time under `nice -n 10`, writes `record.json` per run, and
  builds `index.html`, `summary.json`, and `attract-vs-play.json`.

## Run

    python3 tools/corpus-reel/reel.py build
    python3 tools/corpus-reel/reel.py select --sweep SWEEP.jsonl --index INDEX.json
    python3 tools/corpus-reel/reel.py run          # all selected ROMs, plus one attract-only run
    # then open <out>/index.html in any browser (default out: ~/.local/state/pm/fn64-corpus-reel/poc)

`Cargo.lock` is a copy of the workspace lock so versions match; the crate is its
own workspace to keep `dynamic-mapped-runtime` out of root feature unification.

On the Studio each capture runs inside a slot of the `run` pool
(`build-slot.mjs exec --pool run`, admitted by load), found via `FN64_BUILD_SLOT_CLI`,
`~/.config/pm/bin` or the pm checkout; `FN64_REEL_RUN_SLOT=off` skips it. The wall
backstop starts at the capture's first log line, so queue time never counts against
it, and each record carries `run_slot_wait_secs`.

## Grid

A private browser view of the whole corpus for spot-checking and labelling: one tile per
distinct ROM (the ledger's normalized sha256, shown as its 12-hex prefix) with a first
non-uniform frame, a steady-screen frame at about 25 to 30 s, stage badges (A, B, C, NU, D tier),
filters, a sort, a click-to-enlarge view with a frame strip, and a flag button.

    python3 tools/corpus-reel/grid.py build            # frames from earlier captures + library.json; reruns skip finished frames
    python3 tools/corpus-reel/grid.py capture-missing --bin CACHED-BIN   # live-VI ROMs no earlier run has a frame for
    python3 tools/corpus-reel/grid.py serve --lan      # prints redacted URLs; read the token from <root>/token
    python3 tools/corpus-reel/grid.py status

- `library.py` is the data layer and `grid.py` is the web UI over it. The index,
  `<root>/library.json` (`fn64.corpus-library.v9`; older indexes still read), holds per ROM: the key, a local display name,
  stage badges, the Stage D tier, the blocker, and frame paths relative to the root. A launcher
  reads that file and `flags.jsonl`; it needs nothing from the grid.
- Stage badges and the blocker come from the corpus ledger, opened read-only (`mode=ro`); the grid
  never records anything. Rerun `build` to pick up new ledger runs.
- Frames come only from earlier captures: the full runs here, Stage D snapshots, and the
  `capture-missing` and `refresh` passes. `build` reads the Stage D snapshots of every night
  whose `stage-d` job finished (`nightly/<date>/stage-d/runs/<id>/driven`), newest first, then the
  wave2 `stageD-<sha>` runs. A ROM takes all its snapshots from the first of those that has any,
  and the tile's source names the night and its commit. `--stage-d-root` replaces that list with
  the directories it names, in either layout.
- `refresh` is the nightly `reel-missing-tiles` job. It builds, so tonight's Stage D snapshots
  count first. Then it captures, with the night's binary (`FN64_NIGHTLY_BIN_CORPUS_REEL`), every
  live-VI ROM that still has no usable frame (none, or only black ones), or whose frame carries a
  render-blaming auto flag (`bottom_half_blank`, `static`, `lopsided`) that an older binary measured
  (a renderer fix makes such a flag stale; only a new capture can clear it), and no capture by that
  commit yet. The least recently captured go first, so a pass the window stops is picked up the
  next night. It runs `FN64_NIGHTLY_SLOTS` captures at once (the run pool's size), and builds again
  if it captured anything. Its job log has the tile counts before, after the Stage D build, and
  after. `build` pulls them out with ffmpeg at `nice 10`, one at a time, and waits
  while the load average is over 24. `capture-missing` uses a cached capture binary
  (`scripts/probe-at-main.sh --tool corpus-reel --no-fetch --ref SHA`, never a build), at most two
  captures at once, each in a `run` pool slot through `reel.capture_one`.
- A flag click appends one event to `<root>/flags.jsonl` (`fn64.corpus-reel.flag.v1`): the ROM key,
  `set` or `clear`, tags from `wrong-colors`, `garbage`, `title-ok`, `not-title`, `frozen`, an
  optional note, and the stage context the labeller saw. The latest event per ROM wins. These are
  the human labels for the Stage D accuracy calibration.
- Private. The root is `~/.local/state/pm/fn64-corpus-audit/reel/` (dirs 0700, files 0600). The
  server binds 127.0.0.1 unless `--lan`, every request needs the token stored in `<root>/token`
  (sent as a strict cookie; startup prints redacted URLs only), and frames, titles and ROM paths never enter git.

The server logs to `<root>/serve.log` (0600): one line per request without its query, and a full traceback
for any handler that raises, which also answers 500 with the error's name instead of dropping the connection;
startup prints redacted URLs to stdout so redirecting stdout/stderr into `serve.log` never writes the raw token. The code is read once at start, so restart it after each landing; run it
from a copy no checkout change can touch:
`git archive <sha> tools/corpus-reel tools/corpus-ledger | tar -x -C DIR`, then
`cd DIR/tools/corpus-reel && python3 grid.py serve --lan >> <root>/serve.log 2>&1`.
`library.json` carries a schema version (`v3` now; `v1` and `v2` files still read), and an index the running code
cannot parse is a 500 that says to restart the server or rerun `build`.

### Families

The grid shows one tile per game family, keyed by the three-character game code in the ROM header
(`families.py`; the code, country and revision are read from the first 64 bytes in any byte order and
exist only in the private index). A tile carries a "×N variants" badge; it expands into a row of
the other variants, each a full tile with its own frame, stages, pins, approvals and flag. "Show all
variants" in the header lists every ROM as its own tile again. A search or filter that only a variant
matches shows that variant in place of the family's head, the review queue still walks every ROM, and
pins and approvals stay per ROM sha. The modal lists the family and jumps between variants.
Every change to a ROM (approve, revoke, pin, flag, title label) filters the grid again, so an approved tile
leaves "unapproved" at once; an expanded family row lists only the variants that pass the filters. The modal's
next and previous walk the list it was opened from, not the shrinking filtered one. `test_grid_browser.py`
drives this in headless Chrome through `browser_check.mjs` (skipped, loudly, when Chrome or node is missing).

Each ROM gets one role, from the header plus a byte comparison of the normalized dumps:
`primary` (the lowest revision of the USA release, one per family), `padded` (the same image as another
ROM, only longer: the shorter dump is an exact prefix and the rest is a repeated byte, a repeat of
the image, or other trailing data), `region` (another country code), `revision` (the same country, another
revision) and `modified` (the same header version, different bytes: a hack, a patch, a bad dump or a
decompilation build, with the number of differing bytes in the note). Which of several images with one
header version is stock is not knowable from bytes; the reference is the only one with a verified-dump
marker (`[!]` or `(!)`) in its file name, else the only shortest one, and when neither exists the note says
the stock image is not identifiable.

`python3 tools/corpus-reel/grid.py families [--hash]` writes `<root>/triage/families.json` (private): counts
per role, every family with more than one ROM, the ROMs the ledger already folded from several index
entries (a byte-order twin or a copy), and with `--hash` the normalized-hash collisions between ledger keys.
It never writes to the ledger; deduplicating the corpus counts is the ledger lane's.

### Clean titles, region, revision and dump status

Index names carry dump-naming tags. `titletags.py` (tables in `title_tags.json`) splits each name into a clean
`title` and typed fields; `title_raw` keeps the name as written. All of it stays in the private library.

- Stripped from the title: regions `(U)` `(USA)` `(Japan)` `(Europe)` `(World)` `(Japan, USA)`, revisions
  `(Rev A)` `(Rev 1)` `(V1.1)`, language lists `(En,Fr,De)`, `(M3)`, a bare `(1)`, dump flags `[!]` `(!)` `[b1]`
  `[o1]` `[h1C]` `[a1]` `[f1]` `[p1]` `[t1]` `[x]` `[T+...]` `[Trad-...]`, and a ROM file extension. A group it does
  not recognise (`(Proto)`, `(Unlocked)`) stays in the title.
- `region` (US, JP, EU, AU, DE, FR, IT, ES, BR, CA, CN, KR, NL, SE, AS, WORLD, MULTI) comes from the header
  country byte, the authority; `region_source` says `header`. Only a byte that is not a country (Gateway 64,
  beta, unreadable) falls back to the name's tag (`name`). The two tables differ on purpose: header `U` is
  Australia, a name's `(U)` is the USA. `region_tag` keeps the name's own regions so a header that disagrees
  shows (the tile chip turns dashed amber; `build` prints how many and which ids).
- `revision` stays the header version byte. `revision_tag` is the name's (`Rev A`, `v1.1`) and `revision_label`
  is what the chip shows: the tag, else `v1.N` when the header version is above 0.
- `dump_status` is `good` (`[!]`), `bad` (`[b]`, `[x]`), `overdump` (`[o]`), `hack` (`[h]`, `[p]`, `[t]`,
  translations) or `unknown` (no flag, or only `[a]` and `[f]`). With several flags the worst wins:
  bad, overdump, hack, good. `dump_tags` holds the flags as written.
- Grid: tiles show the clean title (the raw name is its tooltip), a flag and code chip, a revision chip and
  a dump chip. Variants in a family row and the modal's family list carry their own chips. Country and Dump
  filters count each option; search also matches the raw name, so `[!]` finds the verified dumps.

### Cohort view

A cohort is a small set of ROMs the ledger is taking to a full checklist. The ledger lane writes
`<audit dir>/cohort/cohort-<N>.json` (`fn64.corpus-cohort.v1`) and the nightly's `<audit dir>/nightly/impact-queue.json`
(`fn64.corpus-impact-queue.v1`; `cohort/impact-queue.json` is read when that one is absent), the grid only reads them (`cohort.py` has the schema; `FN64_COHORT_DIR` overrides the directory, default is `cohort/`
beside the reel root). They are re-read on every request and when the tab regains focus, so a nightly's new file shows
without a restart. A file that does not parse is named in a red line in the header and left out; it is never half read.

- Filters: Cohort (any, in a cohort, not in a cohort, or one cohort) and Checklist (Manually verified, not verified yet,
  something failing, something unknown).
- Checklist chips on a cohort ROM's tile and in its frame view: boots, in-game, 10-minute play without a hang, full speed
  (VI rate of 100% or more), audio correct, saves persist. Each is pass, fail or unknown (dashed); a check the file leaves
  out or sets to null is unknown. `full_speed` is derived from `vi_rate_pct` only when the ledger left it null, and the
  frame view says so. The frame view also shows the ledger's short evidence text per check.
- Manually verified is a person's whole-ROM verdict, not a ledger fact. The toggle appends `verify` / `unverify` events to
  `approvals.jsonl` (ROM id and time only, local). `ApprovalStore.current()` skips them, so approvals and the nightly's
  reading of them are unchanged; `verified()` is the latest verdict per ROM.
- Blocking signatures: each one a cohort ROM lists (a string, or an object the ledger fills with its own rank) is shown with
  its impact-queue rank (`#3`): the live queue's, else the rank the cohort file carries as of its writing, else "unranked". Clicking one filters the grid to cohort ROMs with that signature; click again to clear.

### Title hunt (L1) and trace clustering

`grid.py title-hunt --bin <cached corpus-reel binary>` boots each live-VI ROM once per commit for 120 s of game time
(7200 fields, four times a normal capture, so run it in the nightly window and not in daytime bulk) under one
title-agnostic schedule from `titletrace.schedule_toml()`: idle 10 s, then every 3 s a START tap, an up tap and an A tap.
The up tap is there because a yes/no prompt opens on its default answer: START and A alone answer it again and loop,
while up then A answers the other one; on a title screen an up tap does nothing. The capture lands under
`<root>/captures/roms/<id>/hunt/` (private) with a `trace.json` beside it, and nothing about a ROM is scripted by name.

The trace is read from the bin's per-field frame hashes and the input script, not from pictures (`titletrace.py`):
when the ROM first drew, which press first changed a screen that was holding still (still for the 20 fields before,
changed within 60 after; a screen already moving gives "unknown", never a pass), how many presses that took, how the
run ended, and the stable stretches (one non-black picture for at least a second). `build` adds one `h-` frame per
stable picture, at most 12, to the tile, so the existing title scoring ranks them and keeps the top three candidates;
a ROM's `hunt` field holds the trace summary. OCR only scores those frames; no signal gates on reading text.

`grid.py trace-report` clusters the hunted ROMs (writes `<root>/triage/title-hunt.json`): how many reached a title with
no input (shown before the first press), START taps only, or the full schedule, and how many did not; which input first
changed the screen; and the stalls of those that did not: `crash`, `never_rendered`, `static_no_response` (three or
more presses, none answered), `cycling` (presses answered but no picture in the last minute it had not shown before,
joined to the tile's screen label, e.g. `cycling:pak_error`; or `settled` when the last 10 s is one still picture, a menu that
ignores the remaining presses), `animating_no_response`, `no_title_found`. A stall shared
by three or more ROMs is marked as a candidate for a generic policy step; the rest is listed for a person, never scripted.
The layers line counts L1 (reached by the generic schedule), L2 (per-ROM recipes, none yet) and L3 (unresolved).

Not built yet: recipes (L2), record mode, blink detection and the OCR and diff precision numbers. "Title reached" is the
analysis finding a title on a hunt frame, so it is only as good as that detector.

### Pins, approvals, review queue

Click a tile for its frame at native size (640 by 480) with the capture it came from and the frame
strip beneath it; click the frame to drop a typed pin. Everything here is local: nothing is uploaded,
and none of it is for git (a pin can hold on-screen text and titles).

- Pins (`<root>/pins.jsonl`, `fn64.corpus-reel.pin.v1`, append-only create/update/delete events, parsed
  into typed records at load). Kinds: `press` (a button, optionally after N seconds or when a screen
  shows), `expect` (text; drag a box to keep a region crop under `<root>/pins/crops/`, cut by the
  server), `visual_bug` (category and severity) and `note`. A pin has the ROM's 12-hex id, the capture
  and field the frame came from, a normalized x, y, and a status of open, routed or resolved. Tiles
  show a pin count; the header filters on has-pins and on kind.
- `python3 tools/corpus-reel/reel.py pins export --kind visual_bug --status open` writes
  `<root>/triage/pins-visual_bug-open.json` (`fn64.corpus-reel.triage-queue.v1`): the matching pins with
  frame and crop paths, the fn64 commit, the ledger stages, tier and blocker, and ROMs by id only. Use the
  [ledger](../../docs/CORPUS-LEDGER.md) to locate the failure and
  [Stage D](../../docs/STAGE-D.md) to replay it. Press and expect pins are test-harness hints for a later "hinted"
  arm; nothing feeds them to Stage D yet.
- Approvals (`<root>/approvals.jsonl`, `fn64.corpus-reel.approval.v1`, append-only approve/revoke
  events). Approve in the frame view, or tick tiles and "Approve selected". An approval records the
  ROM id, capture, fn64 commit, frame, the sha256 of the exact image bytes, a 64-bit difference hash,
  the Stage D tier and the time, and keeps a copy under `<root>/approvals/`. A later approval of the
  same frame supersedes it; revoking appends. When the library's frame no longer matches the approved
  bytes the tile shows "changed", with the approved and current frames side by side, and two actions:
  re-approve or pin a visual_bug. Filters: approved, unapproved, changed since approved.
- Review queue (header "Review queue"): one frame at a time, in the order changed since approved,
  Stage D tier changed in the latest run (latest measurement against the one before), newly
  non-uniform, unapproved D1 and D2, the rest. Keys: A approve, B visual_bug pin, P press pin, E
  expect box, N note, J or right arrow next, K or left arrow previous, S skip. Progress is kept in the
  browser. The layout works from a phone on the LAN.

### Frame analysis

`grid.py build` also reads every frame once, locally, and writes the result into `library.json`
(`fn64.corpus-library.v10`). Nothing leaves the machine and the grid starts no capture. Gray 64 by 48
thumbnails and recognised text are cached under `<root>/analysis/` (private, never for git: the text is
what is on the games' screens); a frame is read again only if its file changed. `build --no-ocr` skips
the text pass and leaves `title_detected` unset (null), never false.

- Tile frame: `rep_frame`, `rep_reason` and the ranked `title_candidates` (the top three, best first,
  each with a `score`, the `text` score and the `stable` and `rich` look scores). Never a uniform (black,
  white or flat) frame while any frame is not uniform. Each non-uniform frame is scored 70% from its
  recognized text and 30% from how a title screen looks: it holds still (little change against its
  neighbours in the strip), it is rich (histogram entropy and edge strength, so a small logo on black is
  not) and it comes after the first frames. Frames that repeat one screen count once. The top candidate
  is the tile's picture; a frame you confirmed replaces it. The tile chip names the frame and why; the
  frame view stars it and numbers the candidates in the strip.
- `title_confidence` is high, medium or low for the top candidate. High: the text reads as a title
  (score 0.6 or more), the frame is not a bare logo, and the text is strong (0.9 or more) or the frame
  holds still. Medium: the text reads as a title but not that firmly, or weaker text with a title-like
  look. Low: a guess from the look alone. Null: no content frame.
- Auto flags, in `auto_flags` and in the pin feed as `source: "auto"`, kind `auto`. They are not in
  `pins.jsonl`, `build` recomputes them, the server refuses to update or delete them, and the grid draws
  them dashed with an A (in the empty part of the frame) and "auto" on the pill, so they are never
  mistaken for a person's pin.
  - `bottom_half_blank`: on at least two frames and a third of the strip, either the picture stops at 40
    to 62% of the frame height over one flat level with real contrast above, or Vision's attention
    saliency puts at most 5% of its weight in the lower half of a frame that is not uniform.
  - `static`: the last half of the strip (at least three frames) is one picture: the largest
    feature-print distance between neighbours is at most 0.3. Neighbour pairs fall in two groups, under
    0.3 (the same screen) and over 0.3, so the cut sits in the gap. Without Vision the pixel rule stands
    in (mean absolute gray difference of at most 1.0 of 255).
  - `lopsided`: Vision's attention sits in one half of the picture (85% or more) on at least 70% of the
    non-uniform frames, for ROMs that are not `bottom_half_blank`. On the corpus it finds text prompts that
    fill only the top of the screen (a missing controller-pak prompt).
- Vision (`vision.swift`, compiled like `ocr.swift`; `build --no-vision` skips it): an image feature print,
  a 16 by 16 attention-saliency grid and the aesthetics and utility scores per frame, cached in
  `<root>/analysis/vision.json`. Uses beyond the flags: frames at feature-print distance 0.3 or less are one
  screen (`near_duplicates` per ROM, shown as "≈ frame" badges in the strip, and counted once among title
  candidates); aesthetics break ties between title candidates whose scores are within 0.03, a utility
  image counting against; `analysis/similar.json` lists each frame's nearest frames in other games (within
  0.9), shown in the frame view as "Looks like, in other games" with a marker where that frame has a pin
  or an auto flag; a frame that changed since it was approved also gets its feature-print distance
  (`look_distance`, and `look_same` at 0.3 or less, meaning a re-encoded copy of the same picture), which
  does not change the "changed" status.
- `python3 tools/corpus-reel/grid.py bug-groups` writes `<root>/triage/bug-groups.json`: the frames that
  are visual_bug pins, "bottom half" notes or `bottom_half_blank` and `lopsided` flags, grouped by feature
  print across games (distance 0.9 or less, linked). Frames and ROM ids only.
- Logo frames, in `logo_frames` (frame, number of games, why, cluster): boot, publisher and studio logos and
  legal screens. They are never the tile's picture or a title candidate (a ROM whose only content is a
  logo shows it, chip "logo only", with no candidates). Nothing is matched against stored logo images; the
  references are the corpus itself, computed on each `build`. A frame is a logo when
  1. its feature print is within 0.6 of frames of at least two other games (three with its own) and the text or
     the layout supports it, or
  2. logo-ish text and the layout agree with no recurrence.

  Three precision rules sit on top. (a) Recurrence counts games, never ROMs: the region and revision variants of
  one game share its title logo, so ROMs with the same header game code, or the same name (header name or display
  title without its region and language tags), are one game. (b) A frame whose big lettering matches the ROM's own
  name, or any alias of it (the other names its game goes by), is a title candidate and never a logo, whatever
  else it looks like; the aliases also count toward the title score. (c) A picture shared only by the variants of
  its own game, with fewer than three games in all, is never a logo, even with logo text and the right layout.

  Text supports a logo when it has logo words (`logo_phrases.json`: "nintendo", "licensed by", "presents",
  "all rights reserved", ...) on six lines or fewer, or is one or two short lines (a lone studio name); a
  title phrase, a dialog phrase (controller pak) or most of the game's own name in big letters rules it out.
  Layout supports it when one compact object sits near the middle of a mostly plain frame (the background
  fills 55% or more, the rest is 2 to 45% and spans at most 85% of each side) and Vision's attention is mostly
  in the central half. Recurrence alone is not enough: shared blank, white and dark frames and a shared HUD
  recur too. `grid.py build` writes the clusters (frames that match one another across games) to
  `<root>/triage/logo-clusters.json` (ROM ids and frame names only); the grid has a `logo` pill, a `logo` badge on
  strip frames and a Logo filter (has one, the tile shows one, only logos, none). `grid.py calibrate` adds
  `logos`: how many, the clusters, any frame a person pinned as a logo (a note mentioning "logo") found or
  missed, any frame a person called the title screen that was flagged (must be none) and the overlap with the
  on-device model's `logo` label.
- Title screens: `title_detected`, `title_frame`, `title_score`, `title_why` (null when not analysed).
  The text comes from macOS Vision through `ocr.swift`, compiled by the system `swiftc` into
  `<root>/bin/` on first use (no installs; if it cannot compile, `build` says so and goes on without
  titles). A frame scores from `title_phrases.json` (generic phrases only, weighted, grouped strong, menu,
  legal and negative) and from the ROM header's internal name, which counts only in big lettering.
  Menu phrases must stand on their own line, legal lines only lift a score that is already there, a
  screen full of text never scores, and "controller pak" style dialogs cap a frame below the line
  (0.6). The ROM is detected when its best frame reaches it. The grid has a "title screen ✓" pill with
  the confidence, and a "Title frame" filter.
- Title review (`<root>/titles.jsonl`, `fn64.corpus-reel.title-label.v1`, append-only, private). In the
  review queue a high-confidence ROM shows its top frame with the one-key action **T**, confirm title,
  which labels the frame and also approves it (an unchanged earlier approval is reused). A medium ROM
  offers T and the top three side by side; a low one offers only the three, picked with **1**, **2** or
  **3**; **0** says none of them is the title screen. A label moves the queue on and makes that frame the
  tile's picture; "Clear title label" withdraws it (the approval stays, revoke it separately). Within a
  queue class the ROMs come high confidence first. Each label records the confidence, score and
  candidate list the person saw, and `grid.py calibrate` turns them into top-1 and top-3 hit counts per
  confidence level (`title_frames`), together with the "title" pin notes. A ledger lane can read
  `titles.jsonl` for "reached a title screen, confirmed".
- `python3 tools/corpus-reel/grid.py calibrate` compares the auto results with the person's pins (a pin
  saying "bottom half" or "title") and approvals (an approved ROM counts as a negative for the cut) and
  prints recall, precision on the labelled ROMs, the missed ROMs and the unlabelled hits.

Measured on the 198 ROMs with frames (15 Dec 2026 corpus): `bottom_half_blank` flagged 24 ROMs, all 7
labelled, 0 of the 19 other approved ROMs (the attention rule's 5% was set against those 7 labels, which
is what recovered the one the pixel rule missed, so the recall is a fit, not a held-out result);
`static` 44 ROMs, 42 of them also static by the old pixel rule (2 new, 1 dropped), and the one ROM a
person called static is static under both; `lopsided` 4 ROMs; near-duplicate frames in 118 ROMs;
761 frames with a look-alike in another game; 4 groups among 32 bug frames. `title_detected` held
64 ROMs and caught 4 of the 8 labelled; by eye 54 of 64 were real title or start screens and the rest were
legal, logo or dialog screens. Title text that is a stylised logo is not read. Title confidence over all
341 ROMs: 33 high, 36 medium, 121 low, 151 with no content frame (143 never captured a frame, 8 only
uniform ones). Against the 8 labelled title frames the top candidate is the person's frame for 4 and
one of the top three for 7; high-confidence ROMs hit 2 of 3 at the top and 3 of 3 in the top three. By
eye 30 of the first 32 high-confidence frames were title or start screens. The review labels will
replace these small numbers.

Logo frames, measured on the 341 ROMs (16 Dec 2026): 102 frames in 67 ROMs and 5 clusters (22 frames across
10 games, 17 across 11, 9 across 3, 7 across 6, 3 across 3): the Nintendo 64 logo and four publisher logos.
Another 50 frames are logos without recurrence (logo words or a lone name over a centred object). By eye on 24
random ones (18 of those 50 and 6 recurring) 22 were logos and legal or studio screens; the 2 wrong ones were
level-intro cards, a small picture with a one-line caption. 13 ROMs had a logo as their tile picture: 5 now show
another frame and 8 have nothing else, so they show the logo with the chip "logo only" and no title candidates
(ROMs with no title candidate went from 151 to 159). The three precision rules then dropped 6 frames in 4 ROMs
(two games, each with two releases; both are real studio logos shared only by the variants, so under rule (c)
their tiles show a logo again) and left 4 logo-only tiles. 341 ROMs are 297 games against 308 header families; the
name aliases raised title detection from 64 to 66 ROMs (one real title screen, and one
story-crawl frame that is a false hit) and moved one ROM's title frame to a better one. None of the 8 frames a
person called the title screen is flagged and the top-1 and top-3 counts against them are unchanged (4 and 7). No one has pinned a
logo, so there is no recall to report; the on-device screen model calls 142 frames a logo, of which the
detector also has 55 (the model also calls legal notices and plain text screens a logo). Known gap: a logo
whose picture differs per game (an animated logo mid-turn) can miss the 0.6 distance.

### Audio and screen labels

Two more local passes in `grid.py build` (Apple frameworks through Swift scripts compiled with the
system `swiftc` into `<root>/bin/`; no installs, no capture work, nothing leaves the machine). Each
skips itself with a message when it cannot run, and `build --no-audio` / `--no-screens` turn them off.
Both are slow the first time and cached after (`<root>/analysis/audio.json`, `screens.json`).

- Audio (`audio.py`, `audio.swift`, `audio_classes.json`): ffmpeg decodes the AAC track of each ROM's best
  `video.mp4` capture to a scratch WAV, and SoundAnalysis's built-in classifier returns labels per 1.5 s
  window next to the half-second RMS loudness. A window is `silence` when no half-second in it reaches
  -55 dBFS, `music` or `speech` when a label of that group (`audio_classes.json`) scores 0.3 or more and
  beats the other group, and `sfx` otherwise. `audio_alive` is true when at least 2 audible seconds exist
  and null when there is no capture or no audio track; `audio_class` is `silence` or the commonest
  audible class; `audio_detail` holds the seconds, the audible seconds and each class's share. A capture
  that makes a short sound and then goes quiet is not alive but its `audible_seconds` shows it. The cache
  keeps the raw classifier output, so changing a threshold needs no new classification. Nobody has
  labelled any audio, so there is no precision or recall: `grid.py calibrate` prints the distribution
  (`audio`). The tiles show 🔊 or 🔇 and the grid has an Audio filter.
- Screen labels (`screens.py`, `screens.swift`): Apple's on-device language model (Foundation Models)
  answers into a typed enum, `title`, `menu`, `pak_error`, `game_pak_error`, `attract_demo`, `gameplay`,
  `logo`, `error_or_crash` or `unknown`, with its own 0 to 100 confidence. The model gets text, never
  the picture: the ROM header's internal name, the frame's place in the capture, the OCR lines with
  their sizes, where Vision's attention sits, its aesthetics score and how many other frames look the
  same. Greedy sampling and a fresh session per frame, so the same prompt gives the same label; the
  cache key holds hashes of the prompt text and of `screens.swift` (the label definitions live there),
  so editing either relabels. A frame the model refuses (its guardrails) is `unknown` with confidence 0
  and the error kept in the cache. Every frame with OCR gets a label (`screen_labels`, frame to
  [label, confidence]); `screen_label` and `screen_confidence` are the tile frame's. A label under 50
  counts as `unknown` wherever the grid uses it. If the model is not available (older macOS, Apple
  Intelligence off) `build` says so and writes no labels. About 0.7 s per frame.
- Grid: the Screen filter takes the tile frame's label, "Any frame" takes any frame of the strip, and
  Audio takes sound, silent, music, sound effects, speech or no audio capture. The review queue still
  orders by class (changed since approved, tier changed, newly non-uniform, unapproved D1/D2, the rest)
  but inside a class it now goes by the tile frame's screen label, the likeliest problems first:
  `error_or_crash`, `game_pak_error`, `pak_error`, `unknown`, `gameplay`, `attract_demo`, `menu`,
  `logo`, `title`; title confidence and D tier break ties as before. The queue header shows the label.
- `grid.py calibrate` adds `screens` (the label of each frame a person called the title screen, the
  labels of the frames pinned as visual bugs, and the label counts) and `audio`.

Measured on the 341 ROMs (16 Dec 2026). Audio: 308 have a capture with an audio track and 33 have no
capture; of the 308, 197 are digital silence all the way through (nothing between -90 and -55 dBFS, so
the split is clean), 99 are audible for 2 seconds or more (89 music, 6 sfx, 4 speech) and 12 made 0.5 to
1.5 audible seconds and then went quiet. The class mix is unlabelled: it is a classifier trained on
everyday sound reading game audio, so treat `audio_alive` as a screen for the D2 audio criterion and
the class as a hint. Screens: 1,211 frames labelled in 14.5 minutes, 2 refused
by the model's guardrails. Tile frames (190 ROMs have a labelled tile frame): 62 title, 42 unknown, 37 pak_error, 21 logo, 15 gameplay, 11
menu, 1 game_pak_error, 1 error_or_crash. All frames: 446 unknown, 283 pak_error, 152 title, 142 logo,
130 gameplay, 52 menu, 4 error_or_crash, 1 attract_demo, 1 game_pak_error. Against the person's labels:
of the 8 frames called the title screen the model says title for 6 and unknown for 2 (one with no text
at all, one the OCR read as a few garbled letters); the 6 frames pinned as visual bugs are bottom-half
cuts, not a screen type, so they say nothing about the labels. Without human labels for the other
classes the check is a keyword search of the OCR text, which is not a ground truth: of the 299 frames
whose text names a pak, a rumble pak, or says the game "cannot be saved" or "will not be saved", 277 are
pak_error (the rest: 9 menu, 5 unknown, 4 gameplay, 3 logo, 1 error_or_crash), and 6 frames without
those words are pak_error too. The first pass labelled 16 frames error_or_crash, 14 of them Controller Pak
warnings by their text; sharpening the label definitions fixed most of that (4 error_or_crash now),
and a "Press Start" with a large name was read as gameplay until the title definition said so (title
hits among "Press Start" frames went from 42 to 53). Still wrong by their text: one title-logo frame is
attract_demo, and a few pak warnings with garbled OCR are error_or_crash. No frame has text about a Game
Pak problem, so `game_pak_error` is used once, for a cartridge's own "save data has been corrupted"
message. The model sees no picture, so a frame without text is gameplay, logo or unknown only by the
measurements, and `gameplay` is the weakest label.

Not there yet: a Play button. `fn64-shell` (the `fn64` binary) is the windowed runner, but it
plays a game only when one is linked at build time (`build.rs` reads `ROM` plus `RECOMPILED_DIR`,
or an emitted Rust crate with `FN64_RECOMP=rs`); an unlinked build runs `--demo` and `--settings`
only. The dynamic runtime that boots an arbitrary ROM at run time is headless (`k10-probe`,
`corpus-reel`, `stage-d`). A Play button needs a windowed dynamic boot that takes `--rom PATH`,
with window input feeding `fn64_abi::set_controller_state` and audio out. The library index already
carries the tier, so the button can key off D1 and D2 once that exists.

## Portability

No platform APIs: `std::path`/`pathlib` throughout, `ffmpeg`/`ffprobe` found on
PATH (`--ffmpeg` on the capture bin, `FN64_REEL_FFMPEG` / `FN64_REEL_FFPROBE` for the driver), `nice` and process-group kill only on POSIX. The
capture bin depends on the dynamic-mapped runtime and `FN64_MPROTECT_BARRIER`,
so it runs only where that runtime does; Linux is untested here, Windows is
unknown. `--out` should be given explicitly on Windows.

## Crashes

A panic hook finalizes the outputs itself and exits (code 3) before unwinding.
Without it, several ROMs hit a second panic in a destructor during unwinding
and the process aborts with nothing written. The hook records the first panic
message, location, and the field in progress; the last frame written is the
one before. The abort-on-unwind is itself a runtime bug and is reported, not
fixed here.

## Full run

`full.py` runs the ROMs that reach live VI in the sweep: Stage C candidates
first, then an attract-only baseline for each survivor, then Stage B. ROMs
that do not reach live VI are listed in `deferred.json` for a later pass. Output is
`<root>/full-<commit>/`; the run is resumable (a ROM with a `record.json` is
skipped) and rewrites `index.html`, `summary.json`, and `progress.json` after
every ROM. Captures run at `nice -n 15`. It starts one only while the 1-minute
load average is under `--load-ceiling` (default 12), one start per 5 s tick, up
to `--base-parallel` (3); after the load has stayed under `--widen-load` (8) for
`--widen-secs` (600) the limit widens to `--max-parallel` (6) until the load
reaches the ceiling again. It always keeps `--min-parallel` (1) running. Running captures are never
killed for load. The per-ROM cap is `--cap-secs` (120) of whole-process
CPU time (render worker included), so a ROM starved by host load is not scored
as a timeout. The driver also kills a capture at 10x the cap in wall time and
records that as `timed_out` with `cap_kind: wall_backstop` (progress from the
last stderr marker, no video, stage a lower bound). Where there is no process CPU
clock (non-Unix) the cap falls back to wall time and the driver uses `--fixed-parallel`. A new distinct crash signature
(normalized panic site plus message) is filed as a GitHub issue; use
`--no-issues` to disable.

### Re-running after a stage

`full.py --only-from <earlier full-dir> --only-results crashed --inherit-signatures <earlier>/signatures.json --bin-target-dir <dir> --tag recheck --close-fixed`
re-runs just those ROMs on the current checkout. The bin is built into its own
target dir, so a driver that is still running keeps its binary. Signatures keep
their issue numbers (nothing is refiled). An issue is closed, with a comment
naming the checkout sha, only when every ROM that hit it was re-run, none
reproduces it, and each ran past the field where it used to fail; the close is
read back from GitHub and reported (`closed.json`, and a `[close] FAILED` line)
if it did not take. A ROM that now fails elsewhere is deduplicated or filed under
its own reason. That is "no longer reproduces at that sha", not a bisect.
Signatures are the panic file plus the normalized message, with no line number,
and each has a stable `R-xxxxxxxx` reason ID. Public issue text is built from an
allowlist (`PUBLIC_FIELDS` in `full.py`): sha prefix, reason ID, signature, site,
field, frame count, stage. Cart IDs, paths and raw messages never go in.
`--only-results timed_out --min-frames 1400 --cap-secs 180` re-runs the near-finishers
with a longer CPU cap. Without `--close-fixed` the closing step is a dry run
(`closed.json` lists what would close).

## Stages

- A: no live VI interrupts (crash or hang before the first field).
- B: live VI, but no non-black rendered field.
- C: at least one non-black, non-uniform rendered field. "Audio" means the
  guest delivered nonzero PCM.

A card also shows a crash badge and the panic location and message when the
run panicked, plus the last field written before it.

## Nonclaims

- Audio is the guest's AI buffers laid end to end in delivery order at 32 kHz,
  padded or trimmed to the video length. It is not placed by AI DMA start
  time, so A/V sync is approximate.
- Fields are scaled to 640x480 with nearest-neighbour; the video does not show
  the original VI geometry.
- "Non-black" means at least 1% of pixels have a channel at or above 16/255.
- Poster: the last non-black field at or before 10 s, else the last non-black
  field after it, else the last field captured.

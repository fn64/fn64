"""SQLite store for the corpus ledger. Runs and results are append-only."""
from __future__ import annotations

import hashlib
import json
import os
import re
import sqlite3
import tempfile
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass, fields
from pathlib import Path

HEX64 = re.compile(r"[0-9a-f]{64}")
HEX40 = re.compile(r"[0-9a-f]{40}")

DEFAULT_DIR = Path.home() / ".local/state/pm/fn64-corpus-ledger"

KINDS = (
    "discover",
    "aot-gate",
    "boot-capture",
    "sweep-60f",
    "sweep-180f",
    "census-600f",
    "census-1800f",
    "aot-60f",
    "aot-600f",
    "reel",
    "stage-d",
    "diag",
    "perf-aot",
)
# Lane 8's AOT field harness: the same probe fields as sweep-60f/census-600f,
# run by an AOT binary. Separate kinds, so AOT and dynamic results never form
# one series (regressions, diff and the matrix compare a kind with itself).
AOT_KINDS = ("aot-60f", "aot-600f")
# The nightly perf job: an AOT binary's host CPU per VI field (ms/VI) on a
# fixed field replay, one row per perf rank, with its self-time hotspots in raw.
PERF_KINDS = ("perf-aot",)
SCOPES = ("main", "candidate")
# How a run executed guest code: the dynamic runtime, or an AOT-recompiled binary.
EXEC_MODES = ("dynamic", "aot")
# Build identity, added after the first ingest: NULL means not recorded (unknown).
BUILD_COLUMNS = {"exec_mode": "TEXT", "binary_sha256": "TEXT", "flags": "TEXT", "policy": "TEXT", "seed": "TEXT",
                 "build_key": "TEXT", "run_key": "TEXT", "identity": "TEXT"}
# RSP task starts from a raw SP_STATUS kick rather than osSpTaskLoad (#363);
# NULL in a row whose source predates the count.
RAW_KICK_COLUMNS = {"raw_kick_gfx": "INTEGER", "raw_kick_audio": "INTEGER", "raw_kick_other": "INTEGER"}
# results columns added after databases existed, in the order they were added.
RESULT_ADDED_COLUMNS = {"index_row": "TEXT", **RAW_KICK_COLUMNS, "counters_from": "TEXT", "gate_input": "TEXT",
                        "ms_per_vi": "REAL", "result_key": "TEXT"}
# What an aot-gate compiled from: the cold ROM, or a boot-capture receipt.
GATE_INPUTS = ("cold", "capture")
# counters_from of a row whose counters the sweep probe's panic hook printed
# after the guest booted and then panicked.
PANIC_HOOK = "panic_hook"
# How the fn64 sha of a run is known, strongest first.
SHA_CONFIDENCE = ("recorded", "filename", "report", "landed-pr", "worktree-base", "mtime-main", "unknown")
# The classes that name the measured tree itself; the rest are attributions.
EXACT_SHA = ("recorded", "filename", "report")

SCHEMA = """
CREATE TABLE IF NOT EXISTS runs (
  run_id INTEGER PRIMARY KEY,
  fn64_sha TEXT,
  sha_confidence TEXT NOT NULL,
  sha_note TEXT,
  kind TEXT NOT NULL,
  scope TEXT NOT NULL,
  label TEXT NOT NULL,
  knobs TEXT,
  host TEXT,
  started_at TEXT,
  recorded_at TEXT NOT NULL,
  source_file TEXT NOT NULL,
  source_digest TEXT NOT NULL,
  owner_lane TEXT,
  rom_count INTEGER NOT NULL,
  commit_time INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS runs_source ON runs(source_digest, kind, IFNULL(fn64_sha, ''));
CREATE TABLE IF NOT EXISTS results (
  run_id INTEGER NOT NULL REFERENCES runs(run_id),
  rom_sha256 TEXT NOT NULL,
  stage_a TEXT,
  stage_a_reason TEXT,
  rc INTEGER,
  timed_out INTEGER,
  vi_irqs INTEGER,
  vi_fields INTEGER,
  pi_dma INTEGER,
  gfx_tasks INTEGER,
  audio_tasks INTEGER,
  audio_nonzero INTEGER,
  non_uniform INTEGER,
  fields_per_sec REAL,
  cpu_s REAL,
  d_tier TEXT,
  d_blocker TEXT,
  signature TEXT,
  signature_class TEXT,
  panic_site TEXT,
  raw TEXT,
  index_row TEXT,
  raw_kick_gfx INTEGER,
  raw_kick_audio INTEGER,
  raw_kick_other INTEGER,
  counters_from TEXT,
  PRIMARY KEY (run_id, rom_sha256)
);
CREATE INDEX IF NOT EXISTS results_rom ON results(rom_sha256);
CREATE INDEX IF NOT EXISTS results_sig ON results(signature);
CREATE TABLE IF NOT EXISTS signature_meta (
  signature TEXT PRIMARY KEY,
  issue INTEGER,
  owner_lane TEXT,
  source TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rom_alias (
  raw_sha256 TEXT PRIMARY KEY,
  rom_key TEXT NOT NULL,
  source TEXT NOT NULL,
  recorded_at TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS rom_alias_append_only_u BEFORE UPDATE ON rom_alias
  BEGIN SELECT RAISE(ABORT, 'rom aliases are append-only'); END;
CREATE TRIGGER IF NOT EXISTS rom_alias_append_only_d BEFORE DELETE ON rom_alias
  BEGIN SELECT RAISE(ABORT, 'rom aliases are append-only'); END;
CREATE TRIGGER IF NOT EXISTS rom_alias_no_replace BEFORE INSERT ON rom_alias
  WHEN EXISTS (SELECT 1 FROM rom_alias WHERE raw_sha256 = NEW.raw_sha256)
  BEGIN SELECT RAISE(ABORT, 'rom aliases are append-only'); END;
CREATE TRIGGER IF NOT EXISTS results_no_replace BEFORE INSERT ON results
  WHEN EXISTS (SELECT 1 FROM results WHERE run_id = NEW.run_id AND rom_sha256 = NEW.rom_sha256)
  BEGIN SELECT RAISE(ABORT, 'results are append-only'); END;
CREATE TRIGGER IF NOT EXISTS runs_append_only_u BEFORE UPDATE ON runs
  BEGIN SELECT RAISE(ABORT, 'runs are append-only'); END;
CREATE TRIGGER IF NOT EXISTS runs_append_only_d BEFORE DELETE ON runs
  BEGIN SELECT RAISE(ABORT, 'runs are append-only'); END;
CREATE TRIGGER IF NOT EXISTS results_append_only_u BEFORE UPDATE ON results
  BEGIN SELECT RAISE(ABORT, 'results are append-only'); END;
CREATE TRIGGER IF NOT EXISTS results_append_only_d BEFORE DELETE ON results
  BEGIN SELECT RAISE(ABORT, 'results are append-only'); END;
-- A later signature for a stored result, from its own stored text or a lane's
-- evidence, when the signing rule outgrew what was stored. The latest wins.
CREATE TABLE IF NOT EXISTS resign (
  resign_id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL REFERENCES runs(run_id),
  rom_sha256 TEXT NOT NULL,
  signature TEXT NOT NULL,
  source TEXT NOT NULL,
  recorded_at TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS resign_append_only_u BEFORE UPDATE ON resign
  BEGIN SELECT RAISE(ABORT, 'resigns are append-only'); END;
CREATE TRIGGER IF NOT EXISTS resign_append_only_d BEFORE DELETE ON resign
  BEGIN SELECT RAISE(ABORT, 'resigns are append-only'); END;
-- A later kind for a stored run that was recorded under the wrong one. The
-- latest wins; runs.kind keeps what the lane recorded.
CREATE TABLE IF NOT EXISTS rekind (
  rekind_id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL REFERENCES runs(run_id),
  kind TEXT NOT NULL,
  reason TEXT NOT NULL,
  recorded_at TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS rekind_append_only_u BEFORE UPDATE ON rekind
  BEGIN SELECT RAISE(ABORT, 'rekinds are append-only'); END;
CREATE TRIGGER IF NOT EXISTS rekind_append_only_d BEFORE DELETE ON rekind
  BEGIN SELECT RAISE(ABORT, 'rekinds are append-only'); END;
-- A later scope for a stored run that was recorded under the wrong one (a
-- lane's sweep at an old commit recorded as main). The latest wins;
-- runs.scope keeps what the lane recorded.
CREATE TABLE IF NOT EXISTS rescope (
  rescope_id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL REFERENCES runs(run_id),
  scope TEXT NOT NULL,
  reason TEXT NOT NULL,
  recorded_at TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS rescope_append_only_u BEFORE UPDATE ON rescope
  BEGIN SELECT RAISE(ABORT, 'rescopes are append-only'); END;
CREATE TRIGGER IF NOT EXISTS rescope_append_only_d BEFORE DELETE ON rescope
  BEGIN SELECT RAISE(ABORT, 'rescopes are append-only'); END;
-- A lane's later word on what a stored aot-gate result compiled from, for
-- rows recorded before gate rows carried gate_input. rom_sha256 NULL covers
-- the whole run; a per-ROM entry beats it, and the latest entry for a key wins.
CREATE TABLE IF NOT EXISTS gate_input_attr (
  attr_id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL REFERENCES runs(run_id),
  rom_sha256 TEXT,
  gate_input TEXT NOT NULL,
  source TEXT NOT NULL,
  recorded_at TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS gate_input_attr_append_only_u BEFORE UPDATE ON gate_input_attr
  BEGIN SELECT RAISE(ABORT, 'gate input attributions are append-only'); END;
CREATE TRIGGER IF NOT EXISTS gate_input_attr_append_only_d BEFORE DELETE ON gate_input_attr
  BEGIN SELECT RAISE(ABORT, 'gate input attributions are append-only'); END;
"""

SCHEMA_VERSION = 10
APPEND_ONLY_TABLES = ("runs", "results", "rom_alias", "resign", "rekind", "rescope", "gate_input_attr")
# Guards whose definitions changed after databases existed: CREATE TRIGGER IF
# NOT EXISTS keeps an old definition, so connect() replaces these by version.
# INSERT OR REPLACE deletes the old row without firing a DELETE trigger unless
# recursive_triggers is on, so refuse any insert that would replace one: by key,
# or by an explicit rowid. In a BEFORE trigger an automatic rowid reads as -1,
# so the rowid guard looks only at positive rowids, and the AFTER triggers keep
# every stored rowid positive, so a nonpositive rowid never names a row.
GUARDS = {
    "runs_no_replace": """CREATE TRIGGER runs_no_replace BEFORE INSERT ON runs
  WHEN EXISTS (SELECT 1 FROM runs WHERE (NEW.run_id > 0 AND run_id = NEW.run_id)
               OR (source_digest = NEW.source_digest AND kind = NEW.kind AND IFNULL(fn64_sha, '') = IFNULL(NEW.fn64_sha, '')))
  BEGIN SELECT RAISE(ABORT, 'runs are append-only'); END""",
    "results_no_rowid_replace": """CREATE TRIGGER results_no_rowid_replace BEFORE INSERT ON results
  WHEN NEW.rowid > 0 AND EXISTS (SELECT 1 FROM results WHERE rowid = NEW.rowid)
  BEGIN SELECT RAISE(ABORT, 'results are append-only'); END""",
    "rom_alias_no_rowid_replace": """CREATE TRIGGER rom_alias_no_rowid_replace BEFORE INSERT ON rom_alias
  WHEN NEW.rowid > 0 AND EXISTS (SELECT 1 FROM rom_alias WHERE rowid = NEW.rowid)
  BEGIN SELECT RAISE(ABORT, 'rom aliases are append-only'); END""",
    "resign_no_rowid_replace": """CREATE TRIGGER resign_no_rowid_replace BEFORE INSERT ON resign
  WHEN NEW.rowid > 0 AND EXISTS (SELECT 1 FROM resign WHERE rowid = NEW.rowid)
  BEGIN SELECT RAISE(ABORT, 'resigns are append-only'); END""",
    "rekind_no_rowid_replace": """CREATE TRIGGER rekind_no_rowid_replace BEFORE INSERT ON rekind
  WHEN NEW.rowid > 0 AND EXISTS (SELECT 1 FROM rekind WHERE rowid = NEW.rowid)
  BEGIN SELECT RAISE(ABORT, 'rekinds are append-only'); END""",
    "rescope_no_rowid_replace": """CREATE TRIGGER rescope_no_rowid_replace BEFORE INSERT ON rescope
  WHEN NEW.rowid > 0 AND EXISTS (SELECT 1 FROM rescope WHERE rowid = NEW.rowid)
  BEGIN SELECT RAISE(ABORT, 'rescopes are append-only'); END""",
    "gate_input_attr_no_rowid_replace": """CREATE TRIGGER gate_input_attr_no_rowid_replace BEFORE INSERT ON gate_input_attr
  WHEN NEW.rowid > 0 AND EXISTS (SELECT 1 FROM gate_input_attr WHERE rowid = NEW.rowid)
  BEGIN SELECT RAISE(ABORT, 'gate input attributions are append-only'); END""",
    **{f"{t}_positive_rowid": f"""CREATE TRIGGER {t}_positive_rowid AFTER INSERT ON {t}
  WHEN NEW.rowid <= 0 BEGIN SELECT RAISE(ABORT, '{t} rowids are assigned by the ledger'); END"""
       for t in APPEND_ONLY_TABLES},
}


class StoreError(Exception):
    """A ledger database the tool refuses to open or upgrade."""


@dataclass
class Result:
    rom_sha256: str
    stage_a: str | None = None
    stage_a_reason: str | None = None
    rc: int | None = None
    timed_out: bool | None = None
    vi_irqs: int | None = None
    vi_fields: int | None = None
    pi_dma: int | None = None
    gfx_tasks: int | None = None
    audio_tasks: int | None = None
    audio_nonzero: bool | None = None
    non_uniform: bool | None = None
    fields_per_sec: float | None = None
    cpu_s: float | None = None
    d_tier: str | None = None
    d_blocker: str | None = None
    signature: str | None = None
    signature_class: str | None = None
    panic_site: str | None = None
    raw: str | None = None
    # The index row a result written under a ROM key that is not itself an
    # index entry counts as, fixed when recorded; None: the written key.
    index_row: str | None = None
    raw_kick_gfx: int | None = None
    raw_kick_audio: int | None = None
    raw_kick_other: int | None = None
    counters_from: str | None = None
    gate_input: str | None = None
    ms_per_vi: float | None = None
    # `result_key` of the run's identity and this ROM; set by insert_run.
    result_key: str | None = None


RESULT_COLUMNS = [f.name for f in fields(Result)]


@dataclass
class Run:
    fn64_sha: str | None
    sha_confidence: str
    kind: str
    scope: str
    label: str
    source_file: str
    source_digest: str
    recorded_at: str
    sha_note: str | None = None
    knobs: str | None = None
    host: str | None = None
    started_at: str | None = None
    owner_lane: str | None = None
    commit_time: int | None = None
    exec_mode: str | None = None
    binary_sha256: str | None = None
    flags: str | None = None
    policy: str | None = None
    seed: str | None = None
    build_key: str | None = None
    run_key: str | None = None
    # What else a result depends on (see parse_identity), as canonical JSON.
    identity: str | None = None

    def __post_init__(self) -> None:
        if self.kind in AOT_KINDS or self.kind in PERF_KINDS:
            if self.exec_mode == "dynamic":
                raise ValueError(f"{self.kind} is an AOT run; --mode dynamic contradicts it")
            self.exec_mode = "aot"
        if self.exec_mode is not None and self.exec_mode not in EXEC_MODES:
            raise ValueError(f"unknown exec mode {self.exec_mode!r}; expected one of {', '.join(EXEC_MODES)}")
        if self.binary_sha256 is not None and not HEX64.fullmatch(self.binary_sha256):
            raise ValueError("binary_sha256 must be a lowercase 64-hex sha256")
        for name in ("policy", "seed"):
            if getattr(self, name) is not None and not getattr(self, name).strip():
                raise ValueError(f"{name} is blank; omit it when unknown (seed: \"none\" when the run has none)")
        self.build_key = build_key(self.fn64_sha, self.exec_mode, self.binary_sha256, self.flags)
        self.run_key = run_key(self.build_key, self.kind, self.policy, self.seed)
        if self.identity is not None:
            ident = parse_identity(self.identity)
            if self.scope == "main" and ident["base"] != self.fn64_sha:
                raise ValueError(f"identity base {ident['base'][:10]} is not the main run's own commit "
                                 f"{(self.fn64_sha or '?')[:10]}")
            self.identity = canonical(ident)
        if self.kind not in KINDS:
            raise ValueError(f"unknown run kind {self.kind!r}; expected one of {', '.join(KINDS)}")
        if self.scope not in SCOPES:
            raise ValueError(f"unknown scope {self.scope!r}; expected one of {', '.join(SCOPES)}")
        if self.sha_confidence not in SHA_CONFIDENCE:
            raise ValueError(f"unknown sha confidence {self.sha_confidence!r}")
        if (self.fn64_sha is None) != (self.sha_confidence == "unknown"):
            raise ValueError("fn64_sha is missing exactly when sha_confidence is 'unknown'")


def _key(*parts: str) -> str:
    return hashlib.sha256("\x1f".join(parts).encode()).hexdigest()


def build_key(fn64_sha: str | None, exec_mode: str | None, binary_sha256: str | None, flags: str | None) -> str | None:
    """One build: the commit, how it ran, the exact binary and its flags. Unknown
    (None) unless all four are recorded; an empty flags string is "no flags"."""
    if None in (fn64_sha, exec_mode, binary_sha256, flags):
        return None
    return _key("build", fn64_sha, exec_mode, binary_sha256, flags)


def run_key(build: str | None, kind: str, policy: str | None, seed: str | None) -> str | None:
    """One logical run: a build, a run kind, an input policy and a seed. Results
    recorded under one run key are segments of one resumable run."""
    if None in (build, policy, seed):
        return None
    return _key("run", build, kind, policy, seed)


# Everything besides the run key a correctness result depends on. A result is
# comparable with another, and reusable for it, only when every field matches.
IDENTITY_FIELDS = {"base": str, "horizon_fields": int, "timeout_s": (int, float), "knobs": list,
                   "instrumentation": list, "env": dict, "schema": str}


def canonical(value) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def parse_identity(text: str) -> dict:
    """A run identity: the exact main merge base (EXACT_SHA), the horizon in VI
    fields, the per-ROM timeout, the runner's knobs (argv, ROM and output
    paths left out), the instrumentation armed, the environment the runner
    set, and the row schema. Refused unless complete."""
    try:
        ident = json.loads(text)
    except ValueError as err:
        raise ValueError(f"identity is not JSON: {err}") from None
    if not isinstance(ident, dict) or set(ident) != set(IDENTITY_FIELDS):
        got = sorted(ident) if isinstance(ident, dict) else type(ident).__name__
        raise ValueError(f"identity needs exactly {', '.join(sorted(IDENTITY_FIELDS))}; got {got}")
    for name, typ in IDENTITY_FIELDS.items():
        v = ident[name]
        if not isinstance(v, typ) or isinstance(v, bool):
            raise ValueError(f"identity {name} must be {getattr(typ, '__name__', 'a number')}")
    if not HEX40.fullmatch(ident["base"]):
        raise ValueError("identity base must be a full 40-hex commit")
    if ident["horizon_fields"] <= 0 or ident["timeout_s"] <= 0 or not ident["schema"].strip():
        raise ValueError("identity horizon_fields and timeout_s must be positive and schema non-empty")
    if not all(isinstance(x, str) for x in ident["knobs"] + ident["instrumentation"]) or \
            not all(isinstance(k, str) and isinstance(v, str) for k, v in ident["env"].items()):
        raise ValueError("identity knobs and instrumentation are strings, env maps strings to strings")
    return {**ident, "instrumentation": sorted(set(ident["instrumentation"]))}


def result_key(run_key_: str | None, identity: str | None, rom: str) -> str | None:
    """One comparable result: a complete run key and identity, and the ROM.
    None when either is unknown, so an incompletely described run is never
    matched with anything."""
    if run_key_ is None or identity is None:
        return None
    return _key("result", run_key_, identity, rom)


class DuplicateRun(Exception):
    def __init__(self, run_id: int):
        super().__init__(f"this source was already recorded as run {run_id}")
        self.run_id = run_id


def private_dir(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(path, 0o700)
    return path


def write_private(path: Path, text: str) -> None:
    # mkstemp creates a new 0600 file exclusively; a stale temp file left by
    # an earlier run (whatever its mode) is never reused.
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def append_private(path: Path, line: str) -> None:
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    os.fchmod(fd, 0o600)
    with os.fdopen(fd, "a", encoding="utf-8") as handle:
        handle.write(line + "\n")


def connect(ledger_dir: Path) -> sqlite3.Connection:
    private_dir(ledger_dir)
    db = ledger_dir / "ledger.sqlite"
    if not db.exists():
        os.close(os.open(db, os.O_WRONLY | os.O_CREAT, 0o600))
    os.chmod(db, 0o600)
    conn = sqlite3.connect(db, timeout=120)
    conn.row_factory = sqlite3.Row
    # REPLACE's implicit deletes fire the append-only DELETE triggers only with this on.
    conn.execute("PRAGMA recursive_triggers = ON")
    conn.executescript(SCHEMA)
    if conn.execute("PRAGMA user_version").fetchone()[0] < SCHEMA_VERSION:
        _upgrade(conn)
    return conn


def _upgrade(conn: sqlite3.Connection) -> None:
    # Re-read under the write lock: two first connects after an upgrade both see the old version.
    with write_txn(conn):
        if conn.execute("PRAGMA user_version").fetchone()[0] >= SCHEMA_VERSION:
            return
        bad = [t for t in APPEND_ONLY_TABLES if conn.execute(f"SELECT 1 FROM {t} WHERE rowid <= 0 LIMIT 1").fetchone()]
        if bad:
            raise StoreError(f"{', '.join(bad)} hold rows with rowid <= 0, which the ledger never writes; "
                             "inspect them by hand before this tool opens the database")
        have = {r[1] for r in conn.execute("PRAGMA table_info(results)")}
        for col, decl in RESULT_ADDED_COLUMNS.items():
            if col not in have:
                conn.execute(f"ALTER TABLE results ADD COLUMN {col} {decl}")
        have = {r[1] for r in conn.execute("PRAGMA table_info(runs)")}
        for col, decl in BUILD_COLUMNS.items():
            if col not in have:
                conn.execute(f"ALTER TABLE runs ADD COLUMN {col} {decl}")
        conn.execute("CREATE INDEX IF NOT EXISTS results_key ON results(result_key)")
        for name, sql in GUARDS.items():
            conn.execute(f"DROP TRIGGER IF EXISTS {name}")
            conn.execute(sql)
        conn.execute(f"PRAGMA user_version = {SCHEMA_VERSION}")


@contextmanager
def write_txn(conn: sqlite3.Connection) -> Iterator[sqlite3.Connection]:
    """One write transaction, holding SQLite's write lock from the start, so
    every read inside it sees what the writes will commit against."""
    conn.execute("BEGIN IMMEDIATE")
    try:
        yield conn
        conn.commit()
    except BaseException:
        conn.rollback()
        raise


def insert_run(conn: sqlite3.Connection, run: Run, results: list[Result]) -> int:
    """Insert one run and its results. Call inside write_txn: the duplicate
    check and the insert must share the write lock, or two lanes recording one
    source both pass the check and the second trips runs_source."""
    if not conn.in_transaction:
        raise RuntimeError("insert_run needs write_txn")
    seen: set[str] = set()
    for r in results:
        if r.rom_sha256 in seen:
            raise ValueError(f"ROM {r.rom_sha256[:12]} appears twice in one run")
        seen.add(r.rom_sha256)
    dup = conn.execute(
        "SELECT run_id FROM runs WHERE source_digest=? AND kind=? AND IFNULL(fn64_sha,'')=IFNULL(?, '')",
        (run.source_digest, run.kind, run.fn64_sha),
    ).fetchone()
    if dup:
        raise DuplicateRun(dup["run_id"])
    for r in results:
        r.result_key = result_key(run.run_key, run.identity, r.rom_sha256)
    cols = [f.name for f in fields(Run)] + ["rom_count"]
    vals = [getattr(run, c) for c in cols[:-1]] + [len(results)]
    cur = conn.execute(f"INSERT INTO runs ({','.join(cols)}) VALUES ({','.join('?' * len(cols))})", vals)
    run_id = cur.lastrowid
    conn.executemany(
        f"INSERT INTO results (run_id,{','.join(RESULT_COLUMNS)}) VALUES (?,{','.join('?' * len(RESULT_COLUMNS))})",
        [(run_id, *[_db(getattr(r, c)) for c in RESULT_COLUMNS]) for r in results],
    )
    return run_id


def _db(value):
    if isinstance(value, bool):
        return int(value)
    return value


MAX_ISSUE = 10**7


def set_signature_meta(conn: sqlite3.Connection, signature: str, issue: int | None, owner_lane: str | None, source: str) -> None:
    """Upsert one signature's issue/owner. Call inside write_txn."""
    if not conn.in_transaction:
        raise RuntimeError("set_signature_meta needs write_txn")
    if issue is not None and (isinstance(issue, bool) or not isinstance(issue, int) or not 0 < issue < MAX_ISSUE):
        raise ValueError(f"issue number {issue} is out of range")
    conn.execute(
        "INSERT INTO signature_meta(signature,issue,owner_lane,source) VALUES(?,?,?,?) "
        "ON CONFLICT(signature) DO UPDATE SET "
        "issue=CASE WHEN source='manual' AND issue IS NOT NULL AND excluded.source<>'manual' THEN issue "
        "ELSE COALESCE(excluded.issue, issue) END, "
        "owner_lane=COALESCE(excluded.owner_lane, owner_lane), "
        "source=CASE WHEN source='manual' AND issue IS NOT NULL AND excluded.source<>'manual' THEN source "
        "WHEN excluded.issue IS NOT NULL THEN excluded.source ELSE source END",
        (signature, issue, owner_lane, source),
    )


class AliasConflict(Exception):
    pass


def add_aliases(conn: sqlite3.Connection, mapping: dict[str, str], index_keys: set[str], source: str, recorded_at: str) -> tuple[int, int]:
    """Record raw index key -> ROM key aliases. Returns (added, already
    recorded). Refuses the whole batch if a raw key is not an index key, already
    aliases a different ROM key, or the result would chain (a ROM key that is
    itself an index key aliasing elsewhere)."""
    bad = [k for pair in mapping.items() for k in pair if not (isinstance(k, str) and HEX64.fullmatch(k))]
    if bad:
        raise AliasConflict(f"{len(bad)} alias keys are not lowercase 64-hex sha256")
    stray = sorted(set(mapping) - index_keys)
    if stray:
        raise AliasConflict(f"{len(stray)} raw keys are not in the ROM index, e.g. {stray[0][:12]}")
    with write_txn(conn):
        have = {r[0]: r[1] for r in conn.execute("SELECT raw_sha256, rom_key FROM rom_alias")}
        clash = sorted((raw, have[raw], key) for raw, key in mapping.items() if raw in have and have[raw] != key)
        if clash:
            raise AliasConflict(f"{len(clash)} raw keys already alias a different ROM key, e.g. "
                                f"{clash[0][0][:12]}: recorded {clash[0][1][:12]}, now {clash[0][2][:12]}")
        merged = {**have, **mapping}
        chains = sorted(raw for raw, key in merged.items() if key in merged and merged[key] != key)
        if chains:
            raise AliasConflict(f"{len(chains)} aliases would chain (their ROM key aliases elsewhere), e.g. {chains[0][:12]}")
        new = [(raw, key, source, recorded_at) for raw, key in sorted(mapping.items()) if raw not in have]
        conn.executemany("INSERT INTO rom_alias(raw_sha256, rom_key, source, recorded_at) VALUES (?,?,?,?)", new)
    return len(new), len(mapping) - len(new)


def runs(conn: sqlite3.Connection) -> list[sqlite3.Row]:
    return conn.execute("SELECT * FROM runs ORDER BY run_id").fetchall()


def results_for(conn: sqlite3.Connection, run_id: int) -> dict[str, sqlite3.Row]:
    return {r["rom_sha256"]: r for r in conn.execute("SELECT * FROM results WHERE run_id=?", (run_id,))}


def raw_json(row: sqlite3.Row) -> dict:
    return json.loads(row["raw"]) if row["raw"] else {}


def add_rekind(conn: sqlite3.Connection, run_id: int, kind: str, reason: str, recorded_at: str) -> None:
    """Inside the caller's write_txn."""
    if kind not in KINDS:
        raise ValueError(f"unknown kind {kind!r}")
    conn.execute("INSERT INTO rekind (run_id, kind, reason, recorded_at) VALUES (?,?,?,?)", (run_id, kind, reason, recorded_at))


def add_rescope(conn: sqlite3.Connection, run_id: int, scope: str, reason: str, recorded_at: str) -> None:
    """Inside the caller's write_txn."""
    if scope not in SCOPES:
        raise ValueError(f"unknown scope {scope!r}")
    conn.execute("INSERT INTO rescope (run_id, scope, reason, recorded_at) VALUES (?,?,?,?)", (run_id, scope, reason, recorded_at))


def add_gate_inputs(conn: sqlite3.Connection, attrs: list[tuple[int, str | None, str]], source: str, recorded_at: str) -> None:
    """(run_id, rom_sha256 or None for the whole run, gate_input) rows, inside the caller's write_txn."""
    for _, _, value in attrs:
        if value not in GATE_INPUTS:
            raise ValueError(f"gate_input {value!r} is not one of {', '.join(GATE_INPUTS)}")
    conn.executemany("INSERT INTO gate_input_attr (run_id, rom_sha256, gate_input, source, recorded_at) VALUES (?,?,?,?,?)",
                     [(*a, source, recorded_at) for a in attrs])


def add_resigns(conn: sqlite3.Connection, resigns: list[tuple[int, str, str, str]], recorded_at: str) -> None:
    """(run_id, rom_sha256, signature, source) rows, inside the caller's write_txn."""
    conn.executemany("INSERT INTO resign (run_id, rom_sha256, signature, source, recorded_at) VALUES (?,?,?,?,?)",
                     [(*r, recorded_at) for r in resigns])

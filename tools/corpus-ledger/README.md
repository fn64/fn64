# corpus-ledger

Every ROM's stage status and failure signature at every fn64 sha measured, in
one private SQLite store with a static dashboard. `docs/CORPUS-LEDGER.md` is
the full reference; the one line every lane runs after a corpus run is:

    python3 tools/corpus-ledger/ledger.py record --kind sweep-60f --sha <fn64 sha> results.jsonl

On another host (the MacBook), copy the results to the Studio and record them
there; see "Recording from another host" in the doc.

Stdlib Python only. Nothing here names a title or holds a ROM hash or path;
the store, `ledger.html` and `regressions.jsonl` live under
`~/.local/state/pm/fn64-corpus-ledger/`.

- `ledger.py`: the CLI (`record`, `ingest-legacy`, `render`, `diff`, `sig`,
  `rom`, `funnel`, `issue`, `owner`, `alias`, `reconcile`, `chain`,
  `scoreboard`)
- `signature.py`: the failure-signature normalizer, shared with
  `tools/corpus-reel`
- `normalize.py`: lane outputs to ledger rows
- `store.py`: schema (append-only)
- `romkey.py`: ROM keys, the normalized-byte-order sha256 rom.rs computes
- `views.py` and `dashboard.html`: matrix, diff, signatures, history, funnel
- `owners.json`: signature-to-owner-lane rules
- `legacy-sources.json`: outputs from before the ledger, with how each fn64 sha is known
- `reconcile.py`: ledger counts against the numbers lanes reported

Tests: `python3 tools/corpus-ledger/test_ledger.py`

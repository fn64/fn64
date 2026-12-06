import importlib.util
import pathlib
import sys
import tempfile
import unittest


MODULE_PATH = pathlib.Path(__file__).with_name("summarize_xctrace_display_frames.py")
SPEC = importlib.util.spec_from_file_location("summarize_xctrace_display_frames", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MODULE
SPEC.loader.exec_module(MODULE)

VSYNC = 16_666_583


def table(schema, columns, rows):
    cols = "".join(f"<col><mnemonic>{c}</mnemonic></col>" for c in columns)
    body = "".join(f"<row>{r}</row>" for r in rows)
    return (
        f'<trace-query-result><node><schema name="{schema}">{cols}</schema>'
        f"{body}</node></trace-query-result>"
    )


def fixture(app_frames, swaps, extra_requests=()):
    """app_frames: (request_ns, cmdbuffer, [(block, in, out)]); swaps: (t_ns, swap_id)."""
    requests = [
        f'<event-time>{t}</event-time><uint64>{cb}</uint64><uint64>1</uint64>'
        + (f'<process id="p" fmt="probe (42)"/>' if i == 0 else '<process ref="p"/>')
        for i, (t, cb, _) in enumerate(app_frames)
    ]
    requests += [
        f'<event-time>{t}</event-time><uint64>{cb}</uint64><uint64>1</uint64>'
        f'<process fmt="other (7)"/>'
        for t, cb in extra_requests
    ]
    highlight, chain, seen = [], [], set()
    for _, cb, blocks in app_frames:
        for block, t_in, t_out in blocks:
            highlight.append(f"<event-time>{t_in}</event-time><uint64>{cb}</uint64><uint64>{block}</uint64>")
            if block not in seen:
                seen.add(block)
                chain.append(f"<event-time>{t_in}</event-time><uint64>{block}</uint64><uint64>{t_out}</uint64>")
    vsyncs = [f"<event-time>{i * VSYNC}</event-time>" for i in range(40)]
    return {
        "time-info": table(
            "time-info", ["mabs-epoch", "timebase-info"],
            ['<uint64>24000000</uint64><timebase-info fmt="125/3"/>'],
        ),
        "ca-client-present-request": table(
            "ca-client-present-request", ["timestamp", "cmdbuffer-id", "surface-id", "process"], requests
        ),
        "metal-visual-highlight-chain-display": table(
            "metal-visual-highlight-chain-display", ["timestamp", "root-id", "block-id"], highlight
        ),
        "metal-object-dependency-chain-display": table(
            "metal-object-dependency-chain-display", ["in-time", "block-id", "out-time"], chain
        ),
        "display-surface-swap": table(
            "display-surface-swap", ["timestamp", "swap-id"],
            [f"<event-time>{t}</event-time><uint64>{s}</uint64>" for t, s in swaps],
        ),
        "display-vsyncs-interval": table("display-vsyncs-interval", ["timestamp"], vsyncs),
    }


def run(files):
    tables = {name: MODULE.parse_table(xml) for name, xml in files.items()}
    return MODULE.summarize(tables, 42)


def v(n):
    return n * VSYNC


EPOCH, NUMER, DENOM = 24_000_000, 125, 3


def handler_at_time(presented_trace_ns):
    host_ns = presented_trace_ns + EPOCH * NUMER / DENOM
    return round((host_ns - EPOCH) * NUMER / DENOM)


def wgpu_fixture(requests, roots, submissions, handlers, swaps, pid=42):
    """Present-only command buffers: request cbs never equal a display root.

    requests: (request_ns, cb); roots: (root, block, in, out);
    submissions: (cb, process fmt); handlers: (callback_ns, drawable_id, presented_ns, status, pid).
    """
    files = fixture([], swaps)
    files["ca-client-present-request"] = table(
        "ca-client-present-request", ["timestamp", "cmdbuffer-id", "surface-id", "process"],
        [f'<event-time>{t}</event-time><uint64>{cb}</uint64><uint64>1</uint64><process fmt="probe ({pid})"/>'
         for t, cb in requests],
    )
    files["metal-visual-highlight-chain-display"] = table(
        "metal-visual-highlight-chain-display", ["timestamp", "root-id", "block-id"],
        [f"<event-time>{t_in}</event-time><uint64>{root}</uint64><uint64>{block}</uint64>"
         for root, block, t_in, _ in roots],
    )
    seen, chain = set(), []
    for _, block, t_in, t_out in roots:
        if block not in seen:
            seen.add(block)
            chain.append(f"<event-time>{t_in}</event-time><uint64>{block}</uint64><uint64>{t_out}</uint64>")
    files["metal-object-dependency-chain-display"] = table(
        "metal-object-dependency-chain-display", ["in-time", "block-id", "out-time"], chain
    )
    files["metal-application-command-buffer-submissions"] = table(
        "metal-application-command-buffer-submissions", ["cmdbuffer-id", "process"],
        [f'<uint64>{cb}</uint64><process fmt="{proc}"/>' for cb, proc in submissions],
    )
    files["ca-client-presented-handler"] = table(
        "ca-client-presented-handler", ["timestamp", "drawable-id", "status", "at-time", "process"],
        [f"<event-time>{cb_t}</event-time><uint64>{d}</uint64><uint64>{st}</uint64>"
         f'<event-time>{handler_at_time(p)}</event-time><process fmt="x ({hp})"/>'
         for cb_t, d, p, st, hp in handlers],
    )
    return files


def wgpu_case(frames=3, drop_handlers=(), extra_roots=(), extra_submissions=(), extra_handlers=(),
              handler_shift=None, swaps=None, leading_handlers=0):
    """Request i at v(2i+1) with cb 1000+10i; its root is cb-6 shown v(2i+3)..v(2i+5)."""
    requests = [(v(2 * i + 1), 1000 + 10 * i) for i in range(frames)]
    roots = [(cb - 6, 50 + i, v(2 * i + 3), v(2 * i + 5)) for i, (_, cb) in enumerate(requests)]
    roots += list(extra_roots)
    submissions = [(cb, "probe (42)") for _, cb in requests] + [(cb - 6, "probe (42)") for _, cb in requests]
    submissions += list(extra_submissions)
    handlers = [(v(1) - 900_000 + i, 300 + i, v(1) - 1_000_000 + i * 1000, 2, 42) for i in range(leading_handlers)]
    for i in range(frames):
        if i in drop_handlers:
            continue
        presented = v(2 * i + 3) + (handler_shift or {}).get(i, 0)
        handlers.append((presented + 700_000, 300 + len(handlers), presented, 2, 42))
    handlers += list(extra_handlers)
    swaps = swaps or [(v(2 * i + 3), 10 + i) for i in range(frames + 1)]
    return wgpu_fixture(requests, roots, submissions, handlers, swaps)


class DisplayFramesTest(unittest.TestCase):
    def test_links_frames_to_display_intervals_and_host_time(self):
        files = fixture(
            [
                (v(1), 100, [(1, v(2), v(3))]),
                (v(2), 101, [(2, v(3), v(5))]),
                (v(4), 102, [(3, v(5), v(6))]),
                (v(5), 103, []),
            ],
            [(v(2), 10), (v(3), 11), (v(5), 12), (v(6), 13)],
            extra_requests=[(v(2), 900)],
        )
        summary, frames = run(files)
        self.assertEqual(summary["present_requests"], 4)
        self.assertEqual(summary["status_counts"], {"displayed": 3, "no_display_link": 1})
        self.assertEqual(summary["displayed_on_gap_vsyncs"], {"1": 1, "2": 1})
        self.assertEqual(summary["swap_ids_missing"], 0)
        self.assertEqual(frames[1].display_on_ns, v(3))
        self.assertEqual(frames[1].display_off_ns, v(5))
        self.assertAlmostEqual(frames[0].display_on_host_s, (v(2) + 24_000_000 * 125 / 3) / 1e9)
        self.assertEqual(frames[3].status, "no_display_link")

    def test_swap_id_gap_marks_spanning_frames_unverified(self):
        files = fixture(
            [
                (v(1), 100, [(1, v(2), v(3))]),
                (v(2), 101, [(2, v(3), v(8))]),
                (v(9), 102, [(3, v(10), v(11))]),
            ],
            [(v(2), 10), (v(3), 11), (v(8), 14), (v(10), 15), (v(11), 16)],
        )
        summary, frames = run(files)
        self.assertEqual(summary["swap_id_loss_windows"], 1)
        self.assertEqual(summary["swap_ids_missing"], 2)
        self.assertEqual([f.status for f in frames], ["displayed", "unverified_trace_loss", "displayed"])

    def test_shared_display_block_is_never_reported_displayed(self):
        files = fixture(
            [
                (v(1), 100, [(1, v(2), v(3))]),
                (v(2), 101, [(2, v(4), v(5))]),
                (v(3), 102, [(2, v(4), v(5))]),
            ],
            [(v(2), 10), (v(3), 11), (v(4), 12), (v(5), 13)],
        )
        summary, frames = run(files)
        self.assertEqual([f.status for f in frames], ["displayed", "unverified_shared_link", "unverified_shared_link"])
        self.assertEqual(summary["duplicate_displayed_on_times"], 0)

    def test_oracle_agreement_counts_drops_and_errors(self):
        files = fixture(
            [(v(1), 100, [(1, v(2), v(3))]), (v(2), 101, [])],
            [(v(2), 10), (v(3), 11)],
        )
        tables = {name: MODULE.parse_table(xml) for name, xml in files.items()}
        _, frames = MODULE.summarize(tables, 42)
        clock = MODULE.host_clock(tables)
        with tempfile.TemporaryDirectory() as tmp:
            oracle = pathlib.Path(tmp) / "oracle.csv"
            oracle.write_text(f"seq,presented_s\n0,{clock.trace_ns_to_host_s(v(2) + 500):.9f}\n1,0\n")
            result = MODULE.oracle_agreement(frames, clock, oracle)
        self.assertEqual(result["displayed_compared"], 1)
        self.assertEqual(result["drops_agree"], 1)
        self.assertLess(abs(result["abs_error_us_max"] - 0.5), 0.01)
        self.assertEqual(result["disagreements"], [])

    def test_missing_reference_is_loud(self):
        xml = table("time-info", ["mabs-epoch", "timebase-info"], ['<uint64 ref="nope"/><timebase-info fmt="1/1"/>'])
        with self.assertRaisesRegex(ValueError, "missing id"):
            MODULE.parse_table(xml)


    def test_present_only_cmdbuffer_links_through_corroborated_window_root(self):
        summary, frames = run(wgpu_case(frames=4, leading_handlers=2))
        self.assertEqual([f.link for f in frames], ["none", "inferred", "inferred", "inferred"])
        self.assertEqual([f.status for f in frames], ["no_display_link", "displayed", "displayed", "displayed"])
        self.assertEqual(frames[2].display_on_ns, v(7))
        self.assertLess(frames[2].handler_error_ns, 1.0)
        self.assertEqual(summary["inference"]["corroborated_inferred"], 3)

    def test_handler_rows_are_matched_by_presented_time_not_row_order(self):
        _, frames = run(wgpu_case(frames=5, leading_handlers=2, handler_shift={}))
        self.assertTrue(all(f.status == "displayed" for f in frames[1:]))
        _, frames = run(wgpu_case(frames=5, handler_shift={3: VSYNC}))
        self.assertEqual(frames[3].status, "unverified_trace_loss")
        self.assertIsNone(frames[3].handler_error_ns)
        self.assertEqual([f.status for f in frames[1:3]], ["displayed", "displayed"])

    def test_missing_handler_leaves_inferred_link_uncorroborated(self):
        _, frames = run(wgpu_case(frames=4, drop_handlers={2}))
        self.assertEqual([f.status for f in frames[1:]], ["displayed", "unverified_uncorroborated", "displayed"])

    def test_handler_from_another_process_does_not_corroborate(self):
        files = wgpu_case(frames=3, drop_handlers={1},
                          extra_handlers=[(v(5) + 700_000, 900, v(5), 2, 7)])
        _, frames = run(files)
        self.assertEqual(frames[1].status, "unverified_uncorroborated")

    def test_two_handlers_at_one_block_time_are_ambiguous(self):
        files = wgpu_case(frames=3, extra_handlers=[(v(5) + 800_000, 303, v(5) + 200, 2, 42)])
        _, frames = run(files)
        self.assertEqual(frames[1].status, "unverified_uncorroborated")
        self.assertEqual(frames[2].status, "displayed")

    def test_unrelated_process_root_in_window_is_ignored(self):
        files = wgpu_case(frames=3, extra_roots=[(1012, 90, v(30), v(31))],
                          extra_submissions=[(1012, "other (7)")])
        summary, frames = run(files)
        self.assertEqual(frames[2].status, "displayed")
        self.assertEqual(frames[2].display_on_ns, v(7))
        self.assertEqual(summary["inference"]["foreign_roots_in_windows"], 1)

    def test_root_without_recorded_submitter_makes_window_ambiguous(self):
        files = wgpu_case(frames=3, extra_roots=[(1012, 90, v(30), v(31))])
        summary, frames = run(files)
        self.assertEqual(frames[2].status, "unverified_ambiguous_link")
        self.assertEqual(frames[2].link, "ambiguous")
        self.assertIsNone(frames[2].display_on_ns)
        self.assertEqual(summary["inference"]["unattributed_roots_in_windows"], 1)

    def test_two_same_pid_roots_in_window_are_ambiguous(self):
        files = wgpu_case(frames=3, extra_roots=[(1012, 90, v(30), v(31))],
                          extra_submissions=[(1012, "probe (42)")])
        _, frames = run(files)
        self.assertEqual(frames[2].status, "unverified_ambiguous_link")
        self.assertEqual(frames[1].status, "displayed")

    def test_request_cmdbuffer_ids_out_of_time_order_are_ambiguous(self):
        files = wgpu_fixture(
            [(v(1), 1000), (v(3), 990)],
            [(994, 50, v(5), v(7)), (984, 51, v(7), v(9))],
            [(994, "probe (42)"), (984, "probe (42)")],
            [(v(5) + 700_000, 1, v(5), 2, 42), (v(7) + 700_000, 2, v(7), 2, 42)],
            [(v(5), 10), (v(7), 11), (v(9), 12)],
        )
        _, frames = run(files)
        self.assertEqual(frames[1].status, "unverified_ambiguous_link")

    def test_block_shown_before_its_request_is_rejected(self):
        files = wgpu_fixture(
            [(v(1), 1000), (v(10), 1010)],
            [(994, 50, v(3), v(5)), (1005, 51, v(6), v(12))],
            [(994, "probe (42)"), (1005, "probe (42)")],
            [(v(6) + 700_000, 1, v(6), 2, 42)],
            [(v(3), 10), (v(6), 11), (v(12), 12)],
        )
        _, frames = run(files)
        self.assertEqual(frames[1].status, "unverified_ambiguous_link")

    def test_handler_present_inside_on_screen_interval_marks_trace_loss(self):
        files = wgpu_case(frames=4, extra_handlers=[(v(6) + 700_000, 299, v(6), 2, 42)])
        _, frames = run(files)
        self.assertEqual(frames[1].status, "unverified_trace_loss")
        self.assertEqual([f.status for f in frames[2:]], ["displayed", "displayed"])

    def test_handler_drawable_id_gap_marks_overlapping_inferred_frames(self):
        files = wgpu_case(frames=4)
        files["ca-client-presented-handler"] = files["ca-client-presented-handler"].replace(
            "<uint64>303</uint64>", "<uint64>309</uint64>")
        summary, frames = run(files)
        self.assertEqual(summary["inference"]["drawable_id_gaps"], 1)
        self.assertEqual(frames[2].status, "unverified_trace_loss")

    def test_missing_inference_tables_keep_direct_only_behaviour(self):
        files = wgpu_case(frames=3)
        del files["ca-client-presented-handler"]
        summary, frames = run(files)
        self.assertEqual(summary["status_counts"], {"no_display_link": 3})
        self.assertFalse(summary["inference"]["available"])
        self.assertEqual(summary["inference"]["missing_schemas"], ["ca-client-presented-handler"])

    def test_direct_links_do_not_require_handlers(self):
        files = fixture([(v(1), 100, [(1, v(2), v(3))]), (v(2), 101, [(2, v(3), v(5))])],
                        [(v(2), 10), (v(3), 11), (v(5), 12)])
        files["metal-application-command-buffer-submissions"] = table(
            "metal-application-command-buffer-submissions", ["cmdbuffer-id", "process"], [])
        files["ca-client-presented-handler"] = table(
            "ca-client-presented-handler", ["timestamp", "drawable-id", "status", "at-time", "process"], [])
        summary, frames = run(files)
        self.assertEqual([(f.link, f.status) for f in frames], [("direct", "displayed")] * 2)
        self.assertEqual(summary["inference"]["corroborated_direct"], 0)


if __name__ == "__main__":
    unittest.main()

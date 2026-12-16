import contextlib
import hashlib
import http.client
import io
import json
import socket
import stat
import sys
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import grid  # noqa: E402
import library  # noqa: E402

A, B = "a" * 64, "b" * 64  # synthetic keys, not ROM hashes

FAKE_FFMPEG = """#!/usr/bin/env python3
import hashlib, pathlib, sys
args = sys.argv[1:]
if "rawvideo" in args:
    seed = hashlib.sha256(pathlib.Path(args[args.index("-i") + 1]).read_bytes()).digest()
    sys.stdout.buffer.write((seed * 3)[:72])
else:
    pathlib.Path(args[-1]).write_bytes(b"\\xff\\xd8crop")
"""


class ServerCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        tmp = Path(self.tmp.name)
        root = tmp / "reel"
        (root / "thumbs" / A[:12]).mkdir(parents=True)
        (root / "thumbs" / A[:12] / "d-0030.jpg").write_bytes(b"\xff\xd8jpeg")
        ref = library.FrameRef("d-0030", "stage D 30 s", f"thumbs/{A[:12]}/d-0030.jpg", "s")
        library.write_library(root, [
            library.LibraryEntry(A, A[:12], "Title A", {"A": True, "B": True, "C": True, "NU": True}, "D1", "late", "frame", None, "d-0030", [ref]),
            library.LibraryEntry(B, B[:12], "Title B", {"A": False, "B": False, "C": None, "NU": None}, None, None, "none", None, None, [])])
        self.app = grid.App(root)
        fake = tmp / "ffmpeg"
        fake.write_text(FAKE_FFMPEG)
        fake.chmod(0o755)
        self.app.ffmpeg = str(fake)
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), grid.make_handler(self.app))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.cookie = f"reel_k={self.app.token}"

    def call(self, method, path, body=None, cookie=True, headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.server.server_port)
        hdrs = {"Cookie": self.cookie} if cookie else {}
        hdrs.update(headers or {})
        conn.request(method, path, body=body, headers=hdrs)
        resp = conn.getresponse()
        data = resp.read()
        conn.close()
        return resp, data

    def post_flag(self, **payload):
        return self.call("POST", "/api/flag", json.dumps({"rom": A, **payload}), headers={"Content-Type": "application/json"})


class ServerTests(ServerCase):
    def test_every_route_needs_the_token(self):
        for path in ("/", "/api/tiles", f"/img/{A[:12]}/d-0030.jpg"):
            self.assertEqual(self.call("GET", path, cookie=False)[0].status, 403, path)
        self.assertEqual(self.call("POST", "/api/flag", "{}", cookie=False, headers={"Content-Type": "application/json"})[0].status, 403)
        self.assertEqual(self.call("GET", "/", headers={"Cookie": "reel_k=wrong"}, cookie=False)[0].status, 403)

    def test_token_in_the_url_sets_a_strict_http_only_cookie_and_redirects(self):
        resp, _ = self.call("GET", f"/?k={self.app.token}", cookie=False)
        self.assertEqual((resp.status, resp.getheader("Location")), (302, "/"))
        self.assertIn("HttpOnly", resp.getheader("Set-Cookie"))
        self.assertIn("SameSite=Strict", resp.getheader("Set-Cookie"))

    def test_pal_route_uses_recorded_frame_instead_of_legacy_thumbnail(self):
        entries = self.app.entries()
        folder = self.app.root / "thumbs" / A[:12]
        (folder / "r-first.jpg").write_bytes(b"legacy")
        (folder / "r-first-50hz.jpg").write_bytes(b"pal")
        entry = next(e for e in entries if e.id == A[:12])
        entry.frames.append(library.FrameRef("r-first", "first", f"thumbs/{A[:12]}/r-first-50hz.jpg",
                                             "full", 92, fps=50))
        library.write_library(self.app.root, entries)
        response, data = self.call("GET", f"/img/{A[:12]}/r-first.jpg")
        self.assertEqual((response.status, data), (200, b"pal"))

    def test_tiles_page_and_image(self):
        self.assertEqual(self.call("GET", "/")[0].status, 200)
        resp, data = self.call("GET", "/api/tiles")
        tiles = {t["key"]: t for t in json.loads(data)["tiles"]}
        self.assertEqual(tiles[A]["steady"], "d-0030")
        self.assertEqual(tiles[B]["frame_state"], "none")
        resp, data = self.call("GET", f"/img/{A[:12]}/d-0030.jpg")
        self.assertEqual((resp.status, resp.getheader("Content-Type"), data[:2]), (200, "image/jpeg", b"\xff\xd8"))
        self.assertEqual(self.call("GET", f"/img/{A[:12]}/d-0090.jpg")[0].status, 404)

    def test_image_paths_cannot_leave_the_thumbnail_directory(self):
        for path in ("/img/../frames.json", f"/img/{A[:12]}/../../token", "/img/%2e%2e/%2e%2e/token", f"/img/{A[:12]}/..%2ftoken.jpg"):
            self.assertEqual(self.call("GET", path)[0].status, 404, path)

    def test_flag_round_trip_persists_to_the_jsonl(self):
        resp, data = self.post_flag(tags=["title-ok"], note="looks right")
        self.assertEqual(resp.status, 200)
        tiles = {t["key"]: t for t in json.loads(self.call("GET", "/api/tiles")[1])["tiles"]}
        self.assertEqual(tiles[A]["flag"]["tags"], ["title-ok"])
        line = json.loads((self.app.root / "flags.jsonl").read_text().splitlines()[0])
        self.assertEqual((line["rom"], line["context"]["d_tier"], line["context"]["frames"], line["context"]["blocker"]),
                         (A, "D1", ["d-0030"], "late"))
        self.assertEqual(self.post_flag(action="clear")[0].status, 200)
        tiles = {t["key"]: t for t in json.loads(self.call("GET", "/api/tiles")[1])["tiles"]}
        self.assertIsNone(tiles[A]["flag"])

    def test_bad_flags_are_400_and_a_non_json_post_is_415(self):
        self.assertEqual(self.post_flag(tags=["nope"])[0].status, 400)
        self.assertEqual(self.post_flag(rom="d" * 64)[0].status, 400)
        self.assertEqual(self.call("POST", "/api/flag", "x", headers={"Content-Type": "text/plain"})[0].status, 415)
        self.assertEqual(self.call("POST", "/api/flag", "[1]", headers={"Content-Type": "application/json"})[0].status, 400)
        self.assertFalse((self.app.root / "flags.jsonl").exists())

    def test_the_page_reads_a_rebuilt_index_without_a_restart(self):
        self.assertEqual(len(json.loads(self.call("GET", "/api/tiles")[1])["tiles"]), 2)
        library.write_library(self.app.root, [library.read_library(self.app.root)[0]])
        self.assertEqual(len(json.loads(self.call("GET", "/api/tiles")[1])["tiles"]), 1)

    def test_a_missing_index_is_a_500_that_says_what_to_run(self):
        (self.app.root / "library.json").unlink()
        resp, data = self.call("GET", "/api/tiles")
        self.assertEqual(resp.status, 500)
        self.assertIn("build", json.loads(data)["error"])


JSON = {"Content-Type": "application/json"}
REGION = {"x0": 0.1, "y0": 0.1, "x1": 0.5, "y1": 0.4}


class PinAndApprovalTests(ServerCase):
    def post(self, path, **body):
        resp, data = self.call("POST", path, json.dumps(body), headers=JSON)
        return resp.status, json.loads(data)

    def pin(self, kind="note", payload=None, **over):
        payload = payload or {"text": "hi"}
        return self.post("/api/pin", op="create", rom=A, frame="d-0030", x=0.3, y=0.6, kind=kind, payload=payload, **over)

    def pins(self):
        return json.loads(self.call("GET", "/api/pins")[1])

    def approvals(self):
        return {a["id"]: a for a in json.loads(self.call("GET", "/api/approvals")[1])["approvals"]}

    def test_tiles_carry_the_family_fields_and_a_v2_index_still_loads(self):
        tile = json.loads(self.call("GET", "/api/tiles")[1])["tiles"][0]
        self.assertEqual((tile["variant_role"], tile["game_code"], tile["variant_of"]), ("primary", "", None))
        path = self.app.root / "library.json"
        doc = json.loads(path.read_text())
        doc["schema"] = "fn64.corpus-library.v2"
        path.write_text(json.dumps(doc))
        self.assertEqual(self.call("GET", "/api/tiles")[0].status, 200)

    def test_the_new_routes_need_the_token(self):
        for method, path in (("GET", "/api/pins"), ("GET", "/api/approvals"), ("GET", "/crop/pin-00000000.jpg"),
                             ("GET", "/approved/appr-00000000.jpg"), ("POST", "/api/pin"), ("POST", "/api/approve"), ("POST", "/api/revoke")):
            self.assertEqual(self.call(method, path, "{}" if method == "POST" else None, cookie=False, headers=JSON)[0].status, 403, path)

    def test_a_pin_is_created_with_the_capture_and_field_the_server_knows(self):
        status, out = self.pin("visual_bug", {"category": "wrong-colour", "severity": "low", "note": "blue"})
        self.assertEqual(status, 200)
        pin = out["pin"]
        self.assertEqual((pin["rom_sha12"], pin["capture"], pin["frame"], pin["field"], pin["status"]), (A[:12], "s", "d-0030", -1, "open"))
        self.assertEqual(self.pins()["pins"], [pin])
        self.assertEqual(stat_mode(self.app.root / "pins.jsonl"), 0o600)

    def test_the_client_cannot_name_the_capture_or_the_field(self):
        status, _ = self.pin(capture="evil", field=5)
        self.assertEqual(status, 200)
        pin = self.pins()["pins"][0]
        self.assertEqual((pin["capture"], pin["field"]), ("s", -1))

    def test_bad_pins_are_400_and_write_nothing(self):
        bad = [dict(kind="nope"), dict(x=2), dict(payload={"text": ""}), dict(frame="d-9999"), dict(rom="d" * 64), dict(rom="x")]
        for over in bad:
            body = dict(op="create", rom=A, frame="d-0030", x=0.3, y=0.6, kind="note", payload={"text": "hi"})
            body.update(over)
            self.assertEqual(self.post("/api/pin", **body)[0], 400, str(over))
        self.assertEqual(self.post("/api/pin", op="explode")[0], 400)
        self.assertFalse((self.app.root / "pins.jsonl").exists())

    def test_an_expect_pin_with_a_region_gets_a_server_made_crop_and_ignores_a_client_one(self):
        status, out = self.pin("expect", {"text": "PRESS START", "region": REGION, "crop": "../../token"})
        self.assertEqual(status, 200)
        crop = out["pin"]["payload"]["crop"]
        self.assertEqual(crop, f"pins/crops/{out['pin']['id']}.jpg")
        resp, data = self.call("GET", f"/crop/{out['pin']['id']}.jpg")
        self.assertEqual((resp.status, resp.getheader("Content-Type"), data), (200, "image/jpeg", b"\xff\xd8crop"))
        self.assertEqual(stat_mode(self.app.root / crop), 0o600)

    def test_an_expect_pin_without_a_region_has_no_crop(self):
        _, out = self.pin("expect", {"text": "GAME OVER", "region": None, "crop": "pins/crops/pin-00000000.jpg"})
        self.assertIsNone(out["pin"]["payload"]["crop"])

    def test_crop_and_approved_image_paths_are_bound_to_their_id_shapes(self):
        for path in ("/crop/../token", "/crop/pin-1.jpg", "/crop/%2e%2e/token", "/approved/../token", "/approved/appr-zz.jpg"):
            self.assertEqual(self.call("GET", path)[0].status, 404, path)

    def test_pins_update_and_delete(self):
        pid = self.pin()[1]["pin"]["id"]
        status, out = self.post("/api/pin", op="update", id=pid, changes={"status": "routed", "payload": {"text": "later"}})
        self.assertEqual((status, out["pin"]["status"], out["pin"]["payload"]["text"]), (200, "routed", "later"))
        self.assertEqual(self.post("/api/pin", op="update", id=pid, changes={"kind": "press"})[0], 400)
        self.assertEqual(self.post("/api/pin", op="update", id="pin-00000000", changes={"status": "open"})[0], 400)
        self.assertEqual(self.post("/api/pin", op="delete", id=pid)[0], 200)
        self.assertEqual(self.pins()["pins"], [])

    def test_approve_records_the_bytes_the_hash_the_tier_and_a_private_copy(self):
        status, out = self.post("/api/approve", items=[{"rom": A, "frame": "d-0030"}])
        self.assertEqual(status, 200)
        a = out["approvals"][0]
        data = b"\xff\xd8jpeg"
        self.assertEqual((a["content_sha256"], a["d_tier"], a["capture"], a["frame"], a["status"]),
                         (hashlib.sha256(data).hexdigest(), "D1", "s", "d-0030", "approved"))
        self.assertRegex(a["phash"], r"^[0-9a-f]{16}$")
        resp, body = self.call("GET", f"/approved/{a['id']}.jpg")
        self.assertEqual((resp.status, body), (200, data))
        self.assertEqual(stat_mode(self.app.root / "approvals" / f"{a['id']}.jpg"), 0o600)
        self.assertFalse(self.approvals()[a["id"]]["changed"])

    def test_a_frame_that_changes_after_approval_is_reported_changed_until_reapproved(self):
        first = self.post("/api/approve", items=[{"rom": A, "frame": "d-0030"}])[1]["approvals"][0]
        (self.app.root / "thumbs" / A[:12] / "d-0030.jpg").write_bytes(b"\xff\xd8different")
        row = self.approvals()[first["id"]]
        self.assertTrue(row["changed"])
        self.assertIsInstance(row["phash_distance"], int)
        second = self.post("/api/approve", items=[{"rom": A, "frame": "d-0030"}])[1]["approvals"][0]
        rows = self.approvals()
        self.assertEqual((rows[first["id"]]["status"], rows[second["id"]]["status"], rows[second["id"]]["changed"]),
                         ("superseded", "approved", False))
        self.assertEqual(rows[first["id"]]["content_sha256"], first["content_sha256"])

    def test_a_vanished_frame_counts_as_changed(self):
        first = self.post("/api/approve", items=[{"rom": A, "frame": "d-0030"}])[1]["approvals"][0]
        library.write_library(self.app.root, [library.read_library(self.app.root)[1]])
        self.assertTrue(self.approvals()[first["id"]]["changed"])

    def test_bulk_approve_is_all_or_nothing(self):
        bad = self.post("/api/approve", items=[{"rom": A, "frame": "d-0030"}, {"rom": B, "frame": "d-0030"}])
        self.assertEqual(bad[0], 400)
        self.assertEqual(self.approvals(), {})
        for items in ([], "x", [1], [{"rom": A}]):
            self.assertEqual(self.post("/api/approve", items=items)[0], 400, str(items))
        many = [{"rom": A, "frame": "d-0030"}] * (grid.MAX_BATCH + 1)
        self.assertEqual(self.post("/api/approve", items=many)[0], 400)

    def test_revoke_appends_and_a_second_revoke_is_400(self):
        a = self.post("/api/approve", items=[{"rom": A, "frame": "d-0030"}])[1]["approvals"][0]
        self.assertEqual(self.post("/api/revoke", id=a["id"])[0], 200)
        self.assertEqual(self.approvals()[a["id"]]["status"], "revoked")
        self.assertEqual(self.post("/api/revoke", id=a["id"])[0], 400)
        self.assertEqual(len((self.app.root / "approvals.jsonl").read_text().splitlines()), 2)

    def test_tiles_carry_the_review_queue_fields(self):
        tile = json.loads(self.call("GET", "/api/tiles")[1])["tiles"][0]
        for field in ("tier_changed", "newly_nu", "d_tier"):
            self.assertIn(field, tile)

    def test_a_missing_unknown_post_path_is_404(self):
        self.assertEqual(self.call("POST", "/api/nope", "{}", headers=JSON)[0].status, 404)


class CohortRouteTests(ServerCase):
    def post(self, path, **body):
        resp, data = self.call("POST", path, json.dumps(body), headers=JSON)
        return resp.status, json.loads(data)

    def test_the_cohort_routes_need_the_token(self):
        self.assertEqual(self.call("GET", "/api/cohort", cookie=False)[0].status, 403)
        self.assertEqual(self.call("POST", "/api/verify", "{}", cookie=False, headers=JSON)[0].status, 403)

    def test_no_cohort_directory_serves_an_empty_view_and_nobody_verified(self):
        resp, data = self.call("GET", "/api/cohort")
        out = json.loads(data)
        self.assertEqual((resp.status, out["cohorts"], out["queue"], out["problems"], out["verified"]), (200, [], None, [], {}))
        self.assertEqual([c["id"] for c in out["checks"]], ["boots", "in_game", "play_10min", "full_speed", "audio_correct", "saves_persist"])

    def test_verify_toggles_one_rom_and_is_kept_in_approvals_jsonl_beside_real_approvals(self):
        self.assertEqual(self.post("/api/verify", rom=A[:12], verified=True)[0], 200)
        self.assertEqual(set(json.loads(self.call("GET", "/api/cohort")[1])["verified"]), {A[:12]})
        self.assertEqual(json.loads(self.call("GET", "/api/approvals")[1])["approvals"], [])
        self.assertEqual(self.post("/api/verify", rom=A[:12], verified=False)[0], 200)
        self.assertEqual(json.loads(self.call("GET", "/api/cohort")[1])["verified"], {})
        ops = [json.loads(line)["op"] for line in (self.app.root / "approvals.jsonl").read_text().splitlines()]
        self.assertEqual(ops, ["verify", "unverify"])

    def test_verify_refuses_an_unknown_rom_and_a_non_boolean(self):
        for body in ({"rom": "f" * 12, "verified": True}, {"rom": A[:12], "verified": "yes"}, {"rom": A, "verified": True}, {"verified": True}):
            with self.subTest(body):
                self.assertEqual(self.post("/api/verify", **body)[0], 400)
        self.assertFalse((self.app.root / "approvals.jsonl").exists())

    def test_a_cohort_file_is_served_with_its_queue_and_a_broken_one_is_a_problem(self):
        d = self.app.cohort_dir
        d.mkdir(parents=True)
        (d / "cohort-1.json").write_text(json.dumps({"schema": "fn64.corpus-cohort.v1", "roms": [{"rom": A, "checks": {"boots": True}, "signatures": [{"signature": "stall:x", "impact_rank": 9}]}]}))
        (d / "cohort-2.json").write_text("nope")
        (d / "impact-queue.json").write_text(json.dumps({"schema": "fn64.corpus-impact-queue.v1", "queue": [{"rank": 3, "signature": "stall:x", "roms": 2}]}))
        out = json.loads(self.call("GET", "/api/cohort")[1])
        self.assertEqual(out["cohorts"][0]["roms"][A[:12]]["checks"]["boots"], True)
        self.assertEqual(out["cohorts"][0]["roms"][A[:12]]["signatures"][0]["rank"], 9)
        self.assertEqual(out["queue"]["ranks"]["stall:x"], {"rank": 3, "roms": 2})
        self.assertEqual([p["file"] for p in out["problems"]], ["cohort-2.json"])


class AutoFlagTests(ServerCase):
    post, pin, pins = PinAndApprovalTests.post, PinAndApprovalTests.pin, PinAndApprovalTests.pins

    def with_flags(self):
        doc = json.loads((self.app.root / "library.json").read_text())
        doc["roms"][0]["auto_flags"] = [{"flag": "bottom_half_blank", "frame": "d-0030", "score": 0.5, "note": "2 of 4 frames end near the middle"}]
        doc["roms"][0].update(rep_frame="d-0030", rep_reason="most detail", title_detected=True, title_frame="d-0030", title_score=0.9, title_why="press start")
        (self.app.root / "library.json").write_text(json.dumps(doc))

    def test_tiles_carry_the_analysis_and_a_pin_free_rom_has_an_auto_pin_in_the_pin_feed(self):
        self.with_flags()
        tile = json.loads(self.call("GET", "/api/tiles")[1])["tiles"][0]
        self.assertEqual((tile["rep_frame"], tile["rep_reason"], tile["title_detected"], tile["title_why"]), ("d-0030", "most detail", True, "press start"))
        (auto,) = self.pins()["pins"]
        self.assertEqual((auto["source"], auto["kind"], auto["frame"], auto["payload"]["flag"], auto["rom_sha12"]), ("auto", "auto", "d-0030", "bottom_half_blank", A[:12]))
        self.assertFalse((self.app.root / "pins.jsonl").exists() and (self.app.root / "pins.jsonl").read_text())

    def test_the_auto_pin_sits_where_the_flag_says_and_an_older_flag_falls_back_to_the_lower_half(self):
        self.with_flags()
        self.assertEqual((self.pins()["pins"][0]["x"], self.pins()["pins"][0]["y"]), (0.5, 0.75))
        doc = json.loads((self.app.root / "library.json").read_text())
        doc["roms"][0]["auto_flags"] = [{"flag": "lopsided", "frame": "d-0030", "score": 1, "note": "n", "at": [0.75, 0.5]}]
        (self.app.root / "library.json").write_text(json.dumps(doc))
        self.assertEqual((self.pins()["pins"][0]["x"], self.pins()["pins"][0]["y"]), (0.75, 0.5))

    def test_a_person_s_pins_stay_human_and_sit_beside_the_auto_one(self):
        self.with_flags()
        self.pin()
        sources = sorted(p["source"] for p in self.pins()["pins"])
        self.assertEqual(sources, ["auto", "human"])

    def test_an_auto_pin_cannot_be_changed_or_deleted_and_the_refusal_touches_nothing(self):
        self.with_flags()
        auto_id = self.pins()["pins"][0]["id"]
        self.pin()
        before = (self.app.root / "pins.jsonl").read_text()
        for op in ({"op": "update", "id": auto_id, "changes": {"status": "resolved"}}, {"op": "delete", "id": auto_id}):
            status, out = self.post("/api/pin", **op)
            self.assertEqual(status, 400)
            self.assertIn("read-only", out["error"])
        self.assertEqual((self.app.root / "pins.jsonl").read_text(), before)

    def test_a_rebuild_that_clears_the_flag_removes_the_auto_pin_and_leaves_the_human_pin(self):
        self.with_flags()
        self.pin()
        doc = json.loads((self.app.root / "library.json").read_text())
        doc["roms"][0]["auto_flags"] = []
        (self.app.root / "library.json").write_text(json.dumps(doc))
        self.assertEqual([p["source"] for p in self.pins()["pins"]], ["human"])

    def test_a_v3_index_without_the_analysis_serves_unset_fields(self):
        path = self.app.root / "library.json"
        doc = json.loads(path.read_text())
        doc["schema"] = "fn64.corpus-library.v3"
        for r in doc["roms"]:
            for k in ("rep_frame", "rep_reason", "title_detected", "title_frame", "title_score", "title_why", "auto_flags", "header_name"):
                r.pop(k, None)
        path.write_text(json.dumps(doc))
        tile = json.loads(self.call("GET", "/api/tiles")[1])["tiles"][0]
        self.assertEqual((tile["rep_frame"], tile["title_detected"], tile["auto_flags"]), (None, None, []))
        self.assertEqual(self.pins()["pins"], [])


class TitleLabelTests(ServerCase):
    post, approvals = PinAndApprovalTests.post, PinAndApprovalTests.approvals

    def setUp(self):
        super().setUp()
        (self.app.root / "thumbs" / A[:12] / "r-0010.jpg").write_bytes(b"\xff\xd8second")
        doc = json.loads((self.app.root / "library.json").read_text())
        rom = doc["roms"][0]
        rom["frames"].append({**rom["frames"][0], "name": "r-0010", "label": "reel 10 s", "path": f"thumbs/{A[:12]}/r-0010.jpg"})
        rom["title_candidates"] = [{"frame": "d-0030", "score": 0.9, "text": 1.0, "stable": 0, "rich": 1},
                                   {"frame": "r-0010", "score": 0.4, "text": 0, "stable": 0, "rich": 1}]
        rom["title_confidence"] = "high"
        (self.app.root / "library.json").write_text(json.dumps(doc))

    def set_confidence(self, level):
        doc = json.loads((self.app.root / "library.json").read_text())
        doc["roms"][0]["title_confidence"] = level
        (self.app.root / "library.json").write_text(json.dumps(doc))

    def titles(self):
        return json.loads(self.call("GET", "/api/titles")[1])["titles"]

    def title(self, **body):
        return self.post("/api/title", rom=A, **body)

    def test_the_title_routes_need_the_token(self):
        self.assertEqual(self.call("GET", "/api/titles", cookie=False)[0].status, 403)
        self.assertEqual(self.call("POST", "/api/title", "{}", cookie=False, headers=JSON)[0].status, 403)

    def test_confirming_the_top_candidate_labels_it_and_approves_the_frame(self):
        status, out = self.title(action="confirm", rank=1, frame="d-0030")
        self.assertEqual(status, 200)
        label = out["label"]
        self.assertEqual((label["result"], label["frame"], label["rank"], label["confidence"], label["score"], label["candidates"]),
                         ("confirmed", "d-0030", 1, "high", 0.9, ["d-0030", "r-0010"]))
        self.assertEqual(self.titles(), [label])
        approvals = self.approvals()
        self.assertEqual([(a["frame"], a["status"]) for a in approvals.values()], [("d-0030", "approved")])
        self.assertEqual(label["approval_id"], next(iter(approvals)))
        self.assertEqual(stat_mode(self.app.root / "titles.jsonl"), 0o600)

    def test_picking_another_candidate_labels_that_frame(self):
        status, out = self.title(action="pick", rank=2, frame="r-0010")
        self.assertEqual((status, out["label"]["result"], out["label"]["frame"], out["label"]["rank"]), (200, "picked", "r-0010", 2))
        self.assertEqual([a["frame"] for a in self.approvals().values()], ["r-0010"])

    def test_confirming_a_frame_that_is_already_approved_reuses_the_approval(self):
        self.post("/api/approve", items=[{"rom": A, "frame": "d-0030"}])
        _, out = self.title(action="confirm", rank=1, frame="d-0030")
        self.assertEqual(len(self.approvals()), 1)
        self.assertEqual(out["label"]["approval_id"], next(iter(self.approvals())))

    def test_none_of_these_labels_without_a_frame_and_approves_nothing(self):
        _, out = self.title(action="none")
        self.assertEqual((out["label"]["result"], out["label"]["frame"], out["label"]["approval_id"]), ("none", None, None))
        self.assertEqual(self.approvals(), {})

    def test_a_low_confidence_title_cannot_be_confirmed_only_picked(self):
        self.set_confidence("low")
        status, out = self.title(action="confirm", rank=1, frame="d-0030")
        self.assertEqual(status, 400)
        self.assertIn("picked", out["error"])
        self.assertEqual((self.titles(), self.approvals()), ([], {}))
        self.assertEqual(self.title(action="pick", rank=1, frame="d-0030")[0], 200)
        self.assertEqual(self.titles()[0]["confidence"], "low")

    def test_a_label_on_a_frame_the_server_no_longer_offers_is_refused(self):
        for body in ({"action": "confirm", "rank": 1, "frame": "r-0010"}, {"action": "pick", "rank": 3, "frame": "d-0030"},
                     {"action": "pick", "rank": 0, "frame": "d-0030"}, {"action": "pick", "rank": True, "frame": "d-0030"},
                     {"action": "dance"}):
            self.assertEqual(self.title(**body)[0], 400, body)
        self.assertEqual((self.titles(), self.approvals()), ([], {}))

    def test_clear_withdraws_the_label_and_leaves_the_approval(self):
        self.title(action="confirm", rank=1, frame="d-0030")
        self.assertEqual(self.title(action="clear")[0], 200)
        self.assertEqual(self.titles(), [])
        self.assertEqual(len(self.approvals()), 1)
        self.assertEqual(self.title(action="clear")[0], 400)

    def test_an_unknown_rom_is_400(self):
        self.assertEqual(self.post("/api/title", rom="z" * 64, action="none")[0], 400)

    def test_the_tiles_carry_the_confidence_and_candidates(self):
        tile = json.loads(self.call("GET", "/api/tiles")[1])["tiles"][0]
        self.assertEqual((tile["title_confidence"], [c["frame"] for c in tile["title_candidates"]]), ("high", ["d-0030", "r-0010"]))


    def test_the_tiles_carry_the_audio_and_screen_fields(self):
        doc = json.loads((self.app.root / "library.json").read_text())
        doc["roms"][0].update({"audio_alive": True, "audio_class": "music", "audio_detail": {"seconds": 9.0, "audible_seconds": 8.5},
                               "screen_label": "title", "screen_confidence": 90, "screen_labels": {"d-0030": ["title", 90]}})
        (self.app.root / "library.json").write_text(json.dumps(doc))
        tile = json.loads(self.call("GET", "/api/tiles")[1])["tiles"][0]
        self.assertEqual((tile["audio_alive"], tile["audio_class"], tile["screen_label"], tile["screen_labels"]), (True, "music", "title", {"d-0030": ["title", 90]}))

    def test_the_tiles_carry_the_logo_frames(self):
        doc = json.loads((self.app.root / "library.json").read_text())
        doc["roms"][0].update({"logo_frames": [{"frame": "d-0030", "games": 3, "why": "in 3 games", "cluster": 0}], "rep_reason": "logo only"})
        (self.app.root / "library.json").write_text(json.dumps(doc))
        tile = json.loads(self.call("GET", "/api/tiles")[1])["tiles"][0]
        self.assertEqual((tile["logo_frames"][0]["frame"], tile["rep_reason"]), ("d-0030", "logo only"))


FAKE_VISION_DISTANCE = """#!/usr/bin/env python3
import pathlib, sys
a, b = (pathlib.Path(p).read_bytes() for p in sys.argv[2:4])
print(0.1 if a[:3] == b[:3] else 1.2)
"""


class LookTests(ServerCase):
    def test_the_similar_route_needs_the_token_and_checks_its_arguments(self):
        self.assertEqual(self.call("GET", f"/api/similar?rom={A[:12]}&frame=d-0030", cookie=False)[0].status, 403)
        for q in ("", f"?rom={A[:12]}", "?rom=zz&frame=d-0030", f"?rom={A[:12]}&frame=../x"):
            self.assertEqual(self.call("GET", "/api/similar" + q)[0].status, 400, q)

    def test_the_similar_route_lists_the_other_games_frames_nearest_first(self):
        analysis_dir = self.app.root / "analysis"
        analysis_dir.mkdir(mode=0o700)
        (analysis_dir / "similar.json").write_text(json.dumps({f"{A[:12]}/d-0030": [[f"{B[:12]}/r-0005", 0.4], [f"{B[:12]}/r-0010", 0.8]]}))
        out = json.loads(self.call("GET", f"/api/similar?rom={A[:12]}&frame=d-0030")[1])
        self.assertEqual(out["similar"], [{"rom_sha12": B[:12], "frame": "r-0005", "distance": 0.4}, {"rom_sha12": B[:12], "frame": "r-0010", "distance": 0.8}])
        self.assertEqual(json.loads(self.call("GET", f"/api/similar?rom={B[:12]}&frame=r-0005")[1])["similar"], [])

    def test_no_similar_file_is_an_empty_answer(self):
        self.assertEqual(json.loads(self.call("GET", f"/api/similar?rom={A[:12]}&frame=d-0030")[1]), {"similar": []})

    def approve_then_change(self, new_bytes):
        status, _ = PinAndApprovalTests.post(self, "/api/approve", items=[{"rom": A, "frame": "d-0030"}])
        self.assertEqual(status, 200)
        (self.app.root / "thumbs" / A[:12] / "d-0030.jpg").write_bytes(new_bytes)
        fake = Path(self.tmp.name) / "vision"
        fake.write_text(FAKE_VISION_DISTANCE)
        fake.chmod(0o755)
        self.app._vision, self.app._vision_tried = fake, True
        return next(iter(json.loads(self.call("GET", "/api/approvals")[1])["approvals"]))

    def test_a_changed_frame_reports_its_feature_print_distance_and_whether_it_still_looks_the_same(self):
        same = self.approve_then_change(b"\xff\xd8jpeg2")
        self.assertEqual((same["changed"], same["look_distance"], same["look_same"]), (True, 0.1, True))

    def test_a_different_picture_is_not_the_same_look(self):
        different = self.approve_then_change(b"other")
        self.assertEqual((different["changed"], different["look_distance"], different["look_same"]), (True, 1.2, False))

    def test_an_unchanged_frame_has_no_distance_to_report(self):
        PinAndApprovalTests.post(self, "/api/approve", items=[{"rom": A, "frame": "d-0030"}])
        approval = next(iter(json.loads(self.call("GET", "/api/approvals")[1])["approvals"]))
        self.assertNotIn("look_distance", approval)

    def test_without_a_vision_binary_the_distance_is_null_and_the_page_still_loads(self):
        PinAndApprovalTests.post(self, "/api/approve", items=[{"rom": A, "frame": "d-0030"}])
        (self.app.root / "thumbs" / A[:12] / "d-0030.jpg").write_bytes(b"changed")
        self.app._vision, self.app._vision_tried = None, True
        approval = next(iter(json.loads(self.call("GET", "/api/approvals")[1])["approvals"]))
        self.assertEqual((approval["changed"], approval["look_distance"], approval["look_same"]), (True, None, False))


class ServerFailureTests(ServerCase):
    def serve_log(self):
        return (self.app.root / "serve.log").read_text()

    def test_a_crashing_handler_answers_500_and_logs_the_traceback_without_the_token(self):
        def boom():
            raise TypeError("unexpected keyword argument 'field'")
        self.app.payload = boom
        resp, data = self.call("GET", "/api/tiles")
        self.assertEqual(resp.status, 500)
        self.assertIn("TypeError", json.loads(data)["error"])
        log = self.serve_log()
        self.assertIn("Traceback", log)
        self.assertIn("unexpected keyword argument", log)
        self.assertNotIn(self.app.token, log)

    def test_a_crashing_post_answers_500_too(self):
        self.app.post = lambda path, body: 1 / 0
        resp, data = self.call("POST", "/api/flag", "{}", headers=JSON)
        self.assertEqual((resp.status, "ZeroDivisionError" in json.loads(data)["error"]), (500, True))
        self.assertIn("ZeroDivisionError", self.serve_log())

    def test_the_server_keeps_answering_after_a_crash(self):
        self.app.payload = lambda: 1 / 0
        self.assertEqual(self.call("GET", "/api/tiles")[0].status, 500)
        self.assertEqual(self.call("GET", "/api/pins")[0].status, 200)

    def test_requests_are_logged_without_their_query_and_the_log_is_private(self):
        self.call("GET", f"/?k={self.app.token}", cookie=False)
        self.call("GET", f"/img/{A[:12]}/d-0030.jpg")
        log = self.serve_log()
        self.assertIn("GET / 302", log)
        self.assertNotIn(self.app.token, log)
        self.assertNotIn("d-0030", log)
        self.assertEqual(stat_mode(self.app.root / "serve.log"), 0o600)

    def test_a_request_line_the_parser_rejects_is_logged_not_raised(self):
        err = io.StringIO()
        with contextlib.redirect_stderr(err), socket.create_connection(("127.0.0.1", self.server.server_port)) as s:
            s.sendall(b"one two three four\r\n\r\n")
            self.assertIn(b"400", s.recv(4096))
            self.assertEqual(self.call("GET", "/api/tiles")[0].status, 200)
        self.assertNotIn("AttributeError", err.getvalue())
        self.assertRegex(self.serve_log(), r"None  400")

    def test_the_token_never_reaches_the_log_even_from_a_malformed_request(self):
        with socket.create_connection(("127.0.0.1", self.server.server_port)) as s:
            s.sendall(f"GET /?k={self.app.token} one two HTTP/1.1\r\n\r\n".encode())
            s.recv(4096)
        log = self.serve_log()
        self.assertIn("k=<token>", log)
        self.assertNotIn(self.app.token, log)

    def test_cmd_serve_prints_redacted_urls_and_never_the_raw_token(self):
        class FakeServer:
            def __init__(self, addr, handler):
                self.addr = addr
            def serve_forever(self):
                raise KeyboardInterrupt()
            def server_close(self):
                pass

        out, err = io.StringIO(), io.StringIO()
        args = grid.parser().parse_args(["--root", str(self.app.root), "serve", "--port", "8764", "--lan"])
        with mock.patch.object(grid.http.server, "ThreadingHTTPServer", FakeServer), \
                mock.patch.object(grid, "lan_address", return_value="10.0.0.5"), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = grid.cmd_serve(args)
        self.assertEqual(rc, 0)
        stdout, stderr, log = out.getvalue(), err.getvalue(), self.serve_log()
        self.assertIn("http://127.0.0.1:8764/?k=<token>", stdout)
        self.assertIn("http://10.0.0.5:8764/?k=<token>", stdout)
        self.assertNotIn(self.app.token, stdout)
        self.assertNotIn(self.app.token, stderr)
        self.assertNotIn(self.app.token, log)

    def test_app_log_scrubs_raw_token_even_without_query_prefix(self):
        self.app.log(f"oops raw token {self.app.token} leaked check=True")
        log = self.serve_log()
        self.assertNotIn(self.app.token, log)
        self.assertIn("<token>", log)
        self.assertIn("check=True", log)

    def test_error_responses_redact_the_token(self):
        def boom():
            raise RuntimeError(f"bad token {self.app.token}")
        self.app.payload = boom
        resp, data = self.call("GET", "/api/tiles")
        self.assertEqual(resp.status, 500)
        self.assertNotIn(self.app.token, data.decode())
        self.assertNotIn(self.app.token, self.serve_log())
        self.app.payload = lambda: (_ for _ in ()).throw(ValueError(f"bad ?k={self.app.token}"))
        resp, data = self.call("GET", "/api/tiles")
        self.assertEqual(resp.status, 500)
        self.assertNotIn(self.app.token, data.decode())
        self.app.post = lambda path, body: (_ for _ in ()).throw(ValueError(f"bad {self.app.token}"))
        resp, data = self.call("POST", "/api/flag", "{}", headers=JSON)
        self.assertEqual(resp.status, 400)
        self.assertNotIn(self.app.token, data.decode())

    def test_an_index_a_newer_build_wrote_is_a_500_that_says_to_restart_or_rebuild(self):
        path = self.app.root / "library.json"
        doc = json.loads(path.read_text())
        doc["roms"][0]["frames"][0]["from_a_newer_build"] = 1
        path.write_text(json.dumps(doc))
        resp, data = self.call("GET", "/api/tiles")
        self.assertEqual(resp.status, 500)
        self.assertRegex(json.loads(data)["error"], "from_a_newer_build.*(Restart|rerun)")

    def test_a_v1_index_still_reads_and_an_unknown_schema_is_refused(self):
        path = self.app.root / "library.json"
        doc = json.loads(path.read_text())
        doc["schema"] = "fn64.corpus-library.v1"
        path.write_text(json.dumps(doc))
        self.assertEqual(self.call("GET", "/api/tiles")[0].status, 200)
        doc["schema"] = "fn64.corpus-library.v11"
        path.write_text(json.dumps(doc))
        resp, data = self.call("GET", "/api/tiles")
        self.assertEqual(resp.status, 500)
        self.assertIn("v11", json.loads(data)["error"])


class RefreshTests(unittest.TestCase):
    def test_refresh_builds_captures_the_frameless_by_the_binary_s_commit_then_builds_again(self):
        commit = "e" * 40
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "reel"
            binary = Path(tmp) / commit / "fn64-corpus-reel"
            binary.parent.mkdir()
            binary.write_text("")
            builds, captured = [], []

            def build(args):
                builds.append(args.stage_d_root)
                state = "frame" if len(builds) > 1 else "none"
                library.write_library(store_dir(root), [library.LibraryEntry(A, A[:12], "T", {"A": True, "B": True, "C": None, "NU": None},
                                                                             None, None, state, None, None, [])])
                return 0

            def capture(todo, binary_, table, out_root, jobs):
                captured.append(([e.id for e in todo], binary_, jobs))

            out = io.StringIO()
            with mock.patch.object(grid, "cmd_build", build), mock.patch.object(grid, "capture", capture), \
                    mock.patch.object(library, "rom_table", return_value=None), contextlib.redirect_stdout(out):
                grid.main(["--root", str(root), "refresh", "--bin", str(binary), "--jobs", "12"])
            self.assertEqual(builds, [None, None])
            self.assertEqual(captured, [([A[:12]], binary, 12)])
            self.assertIn("after: 1 tiles; 1 with a frame", out.getvalue())
            with self.assertRaises(SystemExit):
                grid.main(["--root", str(root), "refresh", "--bin", str(Path(tmp) / "nope")])


def store_dir(root):
    root.mkdir(exist_ok=True, mode=0o700)
    return root


def stat_mode(path):
    return stat.S_IMODE(path.stat().st_mode)


if __name__ == "__main__":
    unittest.main()

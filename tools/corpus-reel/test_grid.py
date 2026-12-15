import http.client
import json
import sys
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import grid  # noqa: E402
import library  # noqa: E402

A, B = "a" * 64, "b" * 64  # synthetic keys, not ROM hashes


class ServerTests(unittest.TestCase):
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


if __name__ == "__main__":
    unittest.main()

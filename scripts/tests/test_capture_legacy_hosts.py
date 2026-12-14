"""Offline regression tests for scripts/capture-legacy-hosts.py.

Run with: python3 -m unittest discover -s scripts/tests
"""

import http.server
import importlib.util
import json
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "capture-legacy-hosts.py"


def load_script():
    spec = importlib.util.spec_from_file_location("capture_legacy_hosts", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class RecordingHandler(http.server.BaseHTTPRequestHandler):
    seen = []

    def do_GET(self):
        RecordingHandler.seen.append(self.path)
        body = b"ok"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class ResumeAfterThrottleTest(unittest.TestCase):
    def test_resume_resends_non_gif_case_that_was_throttled(self):
        """Plan step 3: stop on throttling, preserve *completed* cases and
        resume without repeating them. A non-GIF 429 is not a completed
        observation and carries no render budget, so an explicit resume must
        send it again instead of freezing the throttle as its final answer.
        """
        mod = load_script()
        RecordingHandler.seen = []
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), RecordingHandler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        base = f"http://127.0.0.1:{server.server_address[1]}"
        try:
            with tempfile.TemporaryDirectory() as tmp:
                tmp = Path(tmp)
                listing = tmp / "list"
                listing.write_text(
                    "\n".join(
                        f"  100  2026-01-01T00:00:00Z  gs://tf-media/snakes/{kind}s/{name}.svg"
                        for kind in ("head", "tail")
                        for name in ("a", "b", "c", "d")
                    )
                    + "\n"
                )
                native = "04e473b4-a40b-4c59-9c90-3557bc889db1"
                play = "addedb91-93ef-4889-a936-d0caef728a8c"
                args = mock.Mock(
                    out=tmp / "out",
                    source=None,
                    inventory=listing,
                    native=native,
                    play=play,
                    base_url=base,
                    resolve=None,
                    insecure=False,
                    include_gifs=False,
                )
                meta = mod.bootstrap(args)[mod.EXPORTER]
                throttled = mod.matrix(mod.EXPORTER, meta)["custom--head--plain"]
                folder = args.out / "exporter"
                folder.mkdir(parents=True)
                (folder / "custom--head--plain.txt").write_bytes(b"Rate exceeded.")
                prior = dict(
                    **throttled,
                    status=429,
                    response_headers={"content-type": ["text/html"]},
                    **mod.cache({"content-type": ["text/html"]}),
                    size=14,
                    sha256=mod.digest(b"Rate exceeded."),
                    body_file="custom--head--plain.txt",
                    gif=None,
                    incomplete="transient 429",
                )
                mod.save(
                    folder / "manifest.json",
                    dict(
                        run=dict(insecure=False, base_url=base, resolve=None),
                        inventory=meta,
                        cases=[prior],
                    ),
                )

                mod.capture(args, mod.EXPORTER, meta)

                self.assertIn(
                    throttled["path"],
                    RecordingHandler.seen,
                    "resume never re-sent the throttled non-GIF case",
                )
                rows = mod.index(mod.read(folder / "manifest.json"))
                self.assertEqual(rows["custom--head--plain"]["status"], 200)
                self.assertIsNone(rows["custom--head--plain"]["incomplete"])
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    sys.exit(unittest.main())

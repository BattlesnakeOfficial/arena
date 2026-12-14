"""Offline checks for the legacy host capture policy."""

import contextlib
import io
import itertools
import shutil
import ssl
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from test_capture_legacy_hosts import load_script


class CapturePolicyTest(unittest.TestCase):
    def setUp(self):
        self.mod = load_script()
        self.goldens = self.mod.ROOT / "server/tests/fixtures/legacy_hosts"
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.mod.BUDGET = self.root / "attempts.json"

    def test_only_matrix_errors_get_separate_reservations(self):
        mod = self.mod
        meta = mod.read(self.goldens / "exporter/manifest.json")["inventory"]
        rows = {
            name: {"incomplete": "transient 429"}
            for name in ("native--frame", "play--whole-sized")
        }
        rows.update({name + "--replacement": {} for name in list(rows)})
        cases = mod.attempts(mod.EXPORTER, meta, rows)
        with self.assertRaisesRegex(ValueError, "unknown GIF path"):
            mod.reserve("/games/" + meta["play"] + "/bad.gif", cases)
        paths = [c["path"] for c in cases.values() if c["slot"]]
        for path in paths:
            mod.reserve(path, cases)
            with self.assertRaisesRegex(ValueError, "already spent"):
                mod.reserve(path, cases)
        self.assertEqual(len(mod.read(mod.BUDGET)), 12)
        other = mod.matrix(mod.EXPORTER, {**meta, "play": "a" * 8 + meta["play"][8:]})
        with self.assertRaisesRegex(ValueError, "exhausted"):
            mod.reserve(other["play--whole"]["path"], other)
        swapped = mod.matrix(
            mod.EXPORTER, {**meta, "native": meta["play"], "play": meta["native"]}
        )
        with self.assertRaisesRegex(ValueError, "already spent"):
            mod.reserve(swapped["gif--bad-size"]["path"], swapped)

    def test_resume_skips_charged_gif_and_completed_case(self):
        mod = self.mod
        meta = mod.read(self.goldens / "exporter/manifest.json")["inventory"]
        cases = mod.matrix(mod.EXPORTER, meta)
        selected = {
            i: cases[i] for i in ("system--alive", "native--whole", "play--whole")
        }
        args = SimpleNamespace(
            out=self.root,
            source=None,
            base_url=None,
            resolve=None,
            insecure=False,
            include_gifs=True,
        )
        conn = mock.Mock()
        response = conn.getresponse.return_value
        response.getheaders.return_value = []
        response.read.return_value = b"Rate exceeded."
        response.status = 429
        folder = self.root / "exporter"
        folder.mkdir()
        mod.save(
            folder / "manifest.json",
            dict(
                run=dict(insecure=False, base_url=None, resolve=None),
                inventory=meta,
                preflight={},
                cases=[dict(cases["system--alive"], incomplete=None)],
            ),
        )
        with (
            mock.patch.object(mod, "attempts", return_value=selected),
            mock.patch.object(mod.time, "monotonic", side_effect=[0, 21, 22, 43]),
            mock.patch.object(mod.socket, "create_connection"),
            mock.patch.object(mod.ssl, "create_default_context"),
            mock.patch.object(mod.http.client, "HTTPConnection", return_value=conn),
        ):
            for name in ("native--whole", "play--whole"):
                with self.assertRaisesRegex(ValueError, "stopped " + name):
                    mod.capture(args, mod.EXPORTER, meta)
        self.assertEqual(
            [call.args[1] for call in conn.request.call_args_list],
            [cases[name]["path"] for name in ("native--whole", "play--whole")],
        )

    def test_insecure_requires_pin_or_different_origin(self):
        host = self.mod.EXPORTER
        for base in (None, "https://" + host.upper() + ".:443/"):
            args = SimpleNamespace(insecure=True, base_url=base, resolve=None)
            with self.assertRaisesRegex(ValueError, "unsafe insecure origin"):
                self.mod.destination(args, host)
            args.resolve = self.mod.MEDIA + ":443:192.0.2.1"
            with self.assertRaisesRegex(ValueError, "unmatched pin"):
                self.mod.destination(args, host)

    def test_tls_replay_routes_and_verifies_each_request(self):
        host = self.mod.EXPORTER
        pin = ["--resolve", f"{host}:443:192.0.2.1"]
        base = ["--base-url", "https://arena.test:8443"]
        for label, flags, address, sni, insecure in (
            ("default", [], (host, 443), host, False),
            ("pinned", pin, ("192.0.2.1", 443), host, False),
            ("base", base, ("arena.test", 8443), "arena.test", False),
            ("insecure-pin", [*pin, "--insecure"], ("192.0.2.1", 443), host, True),
            ("insecure-base", [*base, "--insecure"], ("arena.test", 8443), host, True),
        ):
            with self.subTest(label=label):
                self.assert_tls_replay(self.root / label, flags, address, sni, insecure)

    def assert_tls_replay(self, out, flags, address, sni, insecure):
        mod = self.mod
        host = mod.EXPORTER
        argv = [
            "capture-legacy-hosts.py",
            "capture",
            "--from",
            str(self.goldens),
            "--host",
            host,
            "--out",
            str(out),
            *flags,
        ]
        stderr = io.StringIO()
        requests = []

        # Keep the real SSLContext and HTTPConnection up to the wire.
        def wrap_socket(ctx, sock, *, server_hostname):
            self.assertIs(sock, connect.return_value)
            self.assertEqual(server_hostname, sni)
            self.assertIs(ctx.check_hostname, not insecure)
            self.assertEqual(
                ctx.verify_mode, ssl.CERT_NONE if insecure else ssl.CERT_REQUIRED
            )
            tls = mock.Mock()
            tls.sendall.side_effect = requests.append
            tls.makefile.return_value = io.BytesIO(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
            )
            return tls

        with (
            mock.patch.object(mod.sys, "argv", argv),
            mock.patch.object(mod.socket, "create_connection") as connect,
            mock.patch.object(ssl.SSLContext, "wrap_socket", wrap_socket),
            mock.patch.object(
                mod.time, "monotonic", side_effect=itertools.count(step=21)
            ),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(stderr),
        ):
            mod.main()

        doc = mod.read(out / "exporter/manifest.json")
        self.assertIs(doc["run"]["insecure"], insecure)
        self.assertEqual(
            stderr.getvalue().splitlines(),
            ["WARNING: TLS verification disabled"] if insecure else [],
        )
        rows = [r for r in doc["cases"] if not r["slot"]]
        self.assertGreater(len(rows), 1)
        self.assertTrue(all(r["status"] == 200 and not r["incomplete"] for r in rows))
        self.assertEqual(
            [call.args[0] for call in connect.call_args_list], [address] * len(rows)
        )
        self.assertEqual(len(requests), len(rows))
        for request in requests:
            hosts = [
                line
                for line in request.splitlines()
                if line.lower().startswith(b"host:")
            ]
            self.assertEqual(hosts, [f"Host: {host}".encode()])

    def test_gif_truncation_and_delay_reset(self):
        header = bytes.fromhex("474946383961 0100 0100 800000 000000 ffffff")
        image = bytes.fromhex("2c 0000 0000 0100 0100 00 02 02 4401 00")
        data = header + bytes.fromhex("21f904 00 0800 00 00") + image * 2 + b";"
        self.assertEqual(self.mod.gif_metadata(data)["delays_cs"], [8, 0])
        for end in range(len(data)):
            with self.assertRaises(ValueError):
                self.mod.gif_metadata(data[:end])

    def test_replay_resume_uses_source_for_replacement_history(self):
        mod = self.mod
        source = mod.read(self.goldens / "exporter/manifest.json")
        args = SimpleNamespace(
            out=self.root,
            source=self.goldens,
            base_url="http://localhost:3000",
            resolve=None,
            insecure=False,
            include_gifs=False,
        )
        folder = self.root / "exporter"
        with contextlib.redirect_stdout(io.StringIO()), mock.patch.object(
            mod.socket,
            "create_connection",
            side_effect=AssertionError("unexpected request"),
        ):
            folder.mkdir()
            mod.save(
                folder / "manifest.json",
                dict(
                    run=dict(insecure=False, base_url=args.base_url, resolve=None),
                    inventory=source["inventory"],
                    cases=[
                        c
                        for c in source["cases"]
                        if not c["incomplete"] and not c["slot"]
                    ],
                ),
            )
            for _ in range(2):
                mod.capture(args, mod.EXPORTER, source["inventory"])
        saved = mod.index(mod.read(folder / "manifest.json"))
        self.assertEqual(saved["native--frame--replacement"]["incomplete"], "unsent")
        self.assertNotIn("native--frame", saved)

    def test_check_rejects_incomplete_non_gif(self):
        mod = self.mod
        out = shutil.copytree(self.goldens, self.root / "actual")
        file = out / "exporter/manifest.json"
        doc = mod.read(file)
        row = mod.index(doc)["system--version"]
        row.update(status=429, incomplete="transient 429")
        mod.save(file, doc)
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(
            io.StringIO()
        ):
            with self.assertRaisesRegex(ValueError, "PARTIAL.*system--version"):
                mod.check(SimpleNamespace(expected=out, catalog=None))
        (file.parent / row["body_file"]).unlink()
        case = mod.matrix(mod.EXPORTER, doc["inventory"])[row["id"]]
        row.clear()
        row.update(case, incomplete="unsent")
        mod.save(file, doc)
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(
            io.StringIO()
        ):
            with self.assertRaisesRegex(ValueError, "PARTIAL.*system--version"):
                mod.check(SimpleNamespace(expected=out, catalog=None))

    def test_diff_rejects_cache_policy_change(self):
        mod = self.mod
        out = self.root / "actual"
        shutil.copytree(self.goldens / "media", out / "media")
        args = SimpleNamespace(expected=self.goldens, actual=out, include_gifs=True)
        mod.compare(args, [mod.MEDIA])

        file = out / "media/manifest.json"
        doc = mod.read(file)
        mod.index(doc)["cors--head"]["response_headers"]["cache-control"] = ["no-store"]
        mod.save(file, doc)
        with self.assertRaisesRegex(ValueError, "cors--head.*cache-control"):
            mod.compare(args, [mod.MEDIA])

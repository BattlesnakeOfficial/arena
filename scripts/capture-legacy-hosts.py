#!/usr/bin/env python3
"""Serial public HTTP capture and offline contract checks for DEV-3124."""
import uuid
import argparse, hashlib, http.client, ipaddress, json, os, re, socket, ssl, sys, time
from pathlib import Path
from urllib.parse import quote, urlsplit
from xml.etree import ElementTree as ET

MEDIA, EXPORTER = [x + ".battlesnake.com" for x in ("media", "exporter")]
MISSING = "00000000-0000-4000-8000-000000003124"
BUDGET = Path("/tmp/arena-DEV-3124-" + str(os.getuid())) / "attempts.json"
ROOT = Path(__file__).resolve().parents[1]


def require(ok, msg):
    if not ok:
        raise ValueError(msg)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def write(path, data):
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_bytes(data)
    tmp.replace(path)


def save(path, obj):
    write(path, (json.dumps(obj, indent=2, sort_keys=True) + "\n").encode())


def read(path):
    return json.loads(path.read_bytes())


def inventory(file):
    keys = {}
    for line in file.read_text().splitlines():
        if "gs://tf-media/" in line:
            k = line.split("gs://tf-media/", 1)[1]
            if k and (not k.endswith("/") or k == "icons/"):
                keys[k] = int(line.split()[0])
    selected = {}
    for k in sorted(keys):
        if k.startswith("snakes/") or "/" not in k:
            selected[k] = keys[k]
        else:
            selected.setdefault(k.split("/")[0], k)
    return selected


def matrix(host, meta):
    cases = {}

    def add(i, path, method="GET", slot=None, **headers):
        require(i not in cases and re.fullmatch("[a-zA-Z0-9_.%~-]+", i), i)
        cases[i] = dict(
            id=i,
            host=host,
            path=path,
            method=method,
            slot=slot,
            request_headers={
                "Host": host,
                "Accept-Encoding": "identity",
                "User-Agent": "ArenaCompatibility/1",
                **headers,
            },
        )

    if host == MEDIA:
        for k, v in sorted(meta.items()):
            if isinstance(v, str):
                add("prefix--" + quote(k), "/" + quote(v), "HEAD")
            elif "/" not in k:
                add("root--" + quote(k), "/" + quote(k), "HEAD")
            else:
                _, kind, name = k.split("/")
                add(kind + "--" + quote(name.removesuffix(".svg")), "/" + quote(k))
                if "head--" + kind not in cases:
                    add("head--" + kind, "/" + quote(k), "HEAD")
        missing = "/snakes/heads/missing-dev3124.svg"
        add("missing--svg", missing)
        add("head--missing", missing, "HEAD")
        origin = {"Origin": "https://board.battlesnake.com"}
        first = cases["head--heads"]["path"]
        add("cors--head", first, **origin)
        add(
            "preflight--head",
            first,
            "OPTIONS",
            **origin,
            **{"Access-Control-Request-Method": "GET"},
        )
        return cases
    for key in ("native", "play"):
        require(str(uuid.UUID(meta[key])) == meta[key] and meta[key] != MISSING, key)
    require(meta["native"] != meta["play"] and len(meta["accents"]) == 2, "selection")
    for i, p in zip(
        "root version alive ready robots unknown".split(),
        [
            "",
            "version",
            "healthz/alive",
            "healthz/ready",
            "robots.txt",
            "missing-dev3124",
        ],
    ):
        add("system--" + i, "/" + p)
    for ext in ["svg", "png"]:
        for i, h in enumerate([""] + meta["accents"]):
            prefix = f"head:{h}/tail:{meta['tail'][0]}/color:12ABEF/" if h else ""
            add(
                "avatar--" + ("accent" + str(i) if h else "default") + "--" + ext,
                "/avatars/" + prefix + "128x128." + ext,
            )
            add(
                "wide--" + ("accent" + str(i) if h else "default") + "--" + ext,
                "/avatars/" + prefix + "384x128." + ext,
            )
    for i, p in zip(
        "bad-color unknown-head bad-key bad-dimensions bad-ext".split(),
        [
            "color:ZZZZZZ/128x128.svg",
            "head:missing-dev3124/128x128.svg",
            "oops:x/128x128.svg",
            "1x128.svg",
            "128x128.xyz",
        ],
    ):
        add("avatar--" + i, "/avatars/" + p)
    for k in ["head", "tail"]:
        for i, s, q in zip(
            ["plain", "color", "flipped", "both"],
            meta[k],
            ["", "?color=12ABEF", "?flipped=1", "?color=12ABEF&flipped=1"],
            strict=True,
        ):
            add("custom--" + k + "--" + i, f"/customizations/{k}/{s}.svg" + q)
    for i, p in zip(
        "unknown bad-type bad-ext bad-color".split(),
        [
            "head/missing-dev3124.svg",
            "body/test.svg",
            "head/test.xyz",
            "head/invalid-dev3124.svg?color=ZZZZZZ",
        ],
    ):
        add("custom--" + i, "/customizations/" + p)
    for k in ["native", "play"]:
        path = "/games/" + meta[k] + "/frames/0"
        add(k + "--txt", path + ".txt")
        add(k + "--ascii", path + "/ascii")
    add("ascii--bad-frame", "/games/" + meta["native"] + "/frames/bad.txt")
    add("ascii--missing-game", "/games/" + MISSING + "/frames/0.txt")
    for k in ["native", "play"]:
        for variant, p in zip(
            ["whole", "whole-sized", "frame", "frame-sized"],
            ["gif", "114x114.gif", "frames/0/gif", "frames/0/114x114.gif"],
        ):
            i = k + "--" + variant
            add(i, "/games/" + meta[k] + "/" + p, slot=i)
    add("gif--bad-size", "/games/" + meta["native"] + "/bad.gif", slot="gif--bad-size")
    add("gif--missing-game", "/games/" + MISSING + "/gif", slot="gif--missing-game")
    return cases


def attempts(host, meta, rows):
    cases = matrix(host, meta)
    for i, r in rows.items():
        if not i.endswith("--replacement"):
            continue
        previous = i.removesuffix("--replacement")
        original = cases[previous]
        require(
            original["slot"]
            and rows[previous].get("incomplete") not in (None, "unsent"),
            i,
        )
        path = original["path"]
        if previous.endswith("-sized"):
            path = path.replace("114x114", "224x224")
        elif previous.endswith("--frame"):
            path = path.replace("/frames/0/", "/frames/1/")
        else:
            raise ValueError(i)
        cases[i] = {**original, "id": i, "path": path, "replaces": previous}
    require(len(cases) <= len(matrix(host, meta)) + 2, "replacement limit")
    return cases


def gif_metadata(data: bytes) -> dict:
    pos = 0

    def take(n):
        nonlocal pos
        pos += n
        require(pos <= len(data), "short GIF")
        return data[pos - n : pos]

    def byte():
        return take(1)[0]

    def word():
        return int.from_bytes(take(2), "little")

    def table(flags):
        if flags & 128:
            take(6 << (flags & 7))

    def blocks():
        while n := byte():
            yield take(n)

    require(take(6) in (b"GIF87a", b"GIF89a"), "signature")
    w, h = word(), word()
    table(take(3)[0])
    delay = 0
    delays = []
    loop = None
    while (tag := byte()) != 59:
        if tag == 44:
            table(take(9)[8])
            byte()
            for _ in blocks():
                pass
            delays.append(delay)
            delay = 0
        else:
            require(tag == 33, "GIF tag")
            kind = byte()
            parts = list(blocks())
            if kind == 249:
                require(len(parts) == 1 and len(parts[0]) == 4, "GCE")
                delay = int.from_bytes(parts[0][1:3], "little")
            if kind == 255 and parts[:1] == [b"NETSCAPE2.0"]:
                require(
                    len(parts) == 2 and len(parts[1]) == 3 and parts[1][0] == 1, "loop"
                )
                loop = int.from_bytes(parts[1][1:], "little")
    require(w and h and delays and pos == len(data), "invalid GIF")
    return dict(width=w, height=h, frames=len(delays), delays_cs=delays, loop=loop)


def origin(url):
    u = urlsplit(url)
    require(
        u.scheme in ("https", "http")
        and u.hostname
        and not u.username
        and u.path in ("", "/")
        and not u.query
        and not u.fragment,
        "origin required",
    )
    return (
        u.scheme,
        u.hostname.rstrip("."),
        u.port or (443 if u.scheme == "https" else 80),
    )


def destination(a, host):
    default = origin("https://" + host)
    scheme, name, port = origin(a.base_url) if a.base_url else default
    ip = None
    if a.resolve:
        target, p, value = a.resolve.split(":", 2)
        require((target.lower(), int(p)) == (name, port), "unmatched pin")
        ip = str(ipaddress.ip_address(value))
    require(
        not a.insecure or ip or (scheme, name, port) != default,
        "unsafe insecure origin",
    )
    return scheme, name, port, ip


def reserve(path, cases):
    BUDGET.parent.mkdir(mode=0o700, exist_ok=True)
    paths = read(BUDGET) if BUDGET.exists() else []
    probes = {
        cases[i]["path"] for i in ("gif--bad-size", "gif--missing-game") if i in cases
    }
    require(
        any(c["slot"] and c["path"] == path for c in cases.values()),
        "unknown GIF path",
    )
    # A different bootstrap inventory must not grant a second bad-size probe.
    if path in probes and path.endswith("/bad.gif"):
        require(not any(p.endswith("/bad.gif") for p in paths), "GIF already spent")
    require(
        path not in paths
        and (path in probes or sum(p not in probes for p in paths) < 10),
        "GIF already spent or exhausted",
    )
    paths.append(path)
    save(BUDGET, paths)


def cache(headers):
    hit = headers.get("x-cache-hit", [])
    age = headers.get("age", [])
    return dict(
        x_cache_hit=",".join(hit) if hit else None,
        age=",".join(age) if age else None,
        cache_state="miss" if hit == ["miss"] and not age else "cached",
        unverified=not age and hit not in (["miss"], ["hit"]),
    )


def preflight(meta, get):
    games = {}
    for label in ("native", "play"):
        path = "/games/" + meta[label]
        info = get(path)
        game = info["Game"]
        require(
            game["ID"]
            and game["Status"] == "complete"
            and game["Width"] == game["Height"] == 11,
            label,
        )
        require(get(path + "/frames?offset=0&limit=2")["Count"] == 2, label)
        offset = 0
        while True:
            page = get(path + f"/frames?offset={offset}&limit=100")
            count = page["Count"]
            require(
                count == len(page["Frames"]) <= 100
                and [f["Turn"] for f in page["Frames"]]
                == list(range(offset, offset + count)),
                label,
            )
            offset += count
            require(offset <= info["LastFrame"]["Turn"] + 1, label)
            if count < 100:
                break
        require(offset == info["LastFrame"]["Turn"] + 1, label)
        games[label] = {"resolved_id": game["ID"], "frames": offset}
    require(get("/games/" + MISSING) is None, "missing game now exists")
    return games


def engine_get(path):
    time.sleep(0.56)
    conn = http.client.HTTPSConnection("engine.battlesnake.com", timeout=25)
    try:
        conn.request(
            "GET",
            path,
            headers={
                "User-Agent": "ArenaCompatibility/1",
                "Accept-Encoding": "identity",
            },
        )
        response = conn.getresponse()
        if response.status == 404:
            return None
        require(response.status == 200, "engine preflight stopped")
        return json.loads(response.read(8 * 1024 * 1024))
    finally:
        conn.close()


def capture(a, host, meta):
    destination(a, host)
    folder = a.out / host.split(".")[0]
    folder.mkdir(parents=True, exist_ok=True)
    file = folder / "manifest.json"
    run = dict(insecure=a.insecure, base_url=a.base_url, resolve=a.resolve)
    doc = read(file) if file.exists() else dict(run=run, inventory=meta, cases=[])
    require(doc["run"] == run and doc["inventory"] == meta, "resume mismatch")
    done = index(doc)
    if host == EXPORTER and not a.source and a.include_gifs and "preflight" not in doc:
        doc["preflight"] = preflight(meta, engine_get)

    def flush():
        doc["cases"] = [done[i] for i in sorted(done)]
        save(file, doc)

    # Only the original manifest has the failed attempts behind replacements.
    old = index(read(a.source / folder.name / file.name)) if a.source else done
    cases = attempts(host, meta, old)
    if a.source:
        require(cases.keys() == old.keys(), "incomplete source matrix")
        for i, c in cases.items():
            require(all(old[i][key] == v for key, v in c.items()), i)
            if old[i].get("incomplete"):
                print("gap", i, old[i]["incomplete"])
        cases = {i: c for i, c in cases.items() if not old[i].get("incomplete")}
    elif (
        a.include_gifs
        and host == EXPORTER
        and all(i in done and done[i].get("incomplete") != "unsent" for i in cases)
    ):
        for i, c in list(cases.items()):
            if len(cases) >= len(matrix(host, meta)) + 2:
                break
            if (i.endswith("-sized") or i.endswith("--frame")) and done[i].get(
                "incomplete"
            ):
                cases = attempts(
                    host,
                    meta,
                    {
                        **done,
                        **cases,
                        **{k: v for k, v in done.items() if v.get("incomplete")},
                        i + "--replacement": {},
                    },
                )

    collect_cases(a, host, cases, done, folder, flush)


def collect_cases(a, host, cases, done, folder, flush):
    scheme, name, port, ip = destination(a, host)
    direct = host == EXPORTER and a.base_url is None and a.resolve is None
    for i, c in cases.items():
        if i in done and direct and c["slot"] and not done[i]["incomplete"]:
            done[i].setdefault("source", "prod")
        if i not in done:
            done[i] = {**c, "incomplete": "unsent"}
    flush()
    ctx = ssl.create_default_context()
    if a.insecure:
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE

    # Give unsent non-GIF cases a chance before revisiting a throttled path.
    # Keep GIFs last and preserve matrix order within each group.
    def priority(i):
        return bool(cases[i]["slot"]), done[i]["incomplete"] != "unsent"

    for i in sorted(cases, key=priority):
        c = cases[i]
        gif = c["slot"]
        previous = done[i]
        require(all(previous[k] == v for k, v in c.items()), i)
        reason = previous["incomplete"]
        if not reason or (gif and reason != "unsent"):
            continue
        if gif and not a.include_gifs:
            continue
        path = c["path"]
        require(
            path.startswith("/")
            and not path.startswith("//")
            and ".." not in path
            and re.fullmatch("[!-~]+", path)
            and c["method"] in ("GET", "HEAD", "OPTIONS"),
            path,
        )
        conn = http.client.HTTPConnection(name, port, timeout=90 if gif else 25)
        delay = 20 if host == EXPORTER and not a.base_url else 0.56
        deadline = time.monotonic() + delay
        while (remaining := deadline - time.monotonic()) > 0:
            time.sleep(remaining)
        if gif and not (
            a.base_url and name in ("localhost", "127.0.0.1", "::1") and not ip
        ):
            reserve(path.split("?")[0], cases)
        headers = {}
        status = None
        data = None
        reason = None
        try:
            conn.sock = socket.create_connection((ip or name, port), conn.timeout)
            if scheme == "https":
                conn.sock = ctx.wrap_socket(
                    conn.sock, server_hostname=host if a.insecure else name
                )
            conn.request(c["method"], path, headers=c["request_headers"])
            res = conn.getresponse()
            status = res.status
            for key, val in res.getheaders():
                if key.lower() not in (
                    "set-cookie",
                    "x-guploader-uploadid",
                    "x-cloud-trace-context",
                    "x-request-id",
                    "server-timing",
                ):
                    headers.setdefault(key.lower(), []).append(val)
            b = res.read(32 * 1024 * 1024 + 1)
            require(
                len(b) <= 32 * 1024 * 1024
                and (
                    c["method"] == "HEAD"
                    or "content-length" not in headers
                    or headers["content-length"] == [str(len(b))]
                ),
                "length",
            )
            data = b
        except (OSError, http.client.HTTPException, ValueError) as e:
            if not gif:
                raise
            reason = type(e).__name__
        finally:
            conn.close()
        image = None
        body = None
        if data is not None:
            if data.startswith(b"GIF") or (gif and status == 200):
                try:
                    image = gif_metadata(data)
                except ValueError:
                    reason = "invalid GIF"
            elif c["method"] != "HEAD":
                ext = (
                    "svg"
                    if data.lstrip().startswith((b"<svg", b"<?xml"))
                    and status == 200
                    and i != "preflight--head"
                    else "png" if data.startswith(b"\x89PNG") else "txt"
                )
                body = i + "." + ext
                write(folder / body, data)
        if gif and status != {"gif--bad-size": 400, "gif--missing-game": 404}.get(
            i, 200
        ):
            reason = reason or "unexpected status " + str(status)
        if status == 429 or (status and status >= 500):
            reason = reason or "transient " + str(status)
        done[i] = dict(
            **c,
            status=status,
            response_headers=headers,
            **cache(headers),
            size=len(data) if data is not None else None,
            sha256=digest(data) if data is not None else None,
            body_file=body,
            gif=image,
            incomplete=reason,
        )
        if direct and gif and not reason:
            done[i]["source"] = "prod"
        flush()
        old_body = previous.get("body_file")
        if old_body and old_body != body:
            require(old_body in (i + ".txt", i + ".svg", i + ".png"), i)
            (folder / old_body).unlink(missing_ok=True)
        if (
            reason
            or status == 429
            or (status >= 500 and not (i == "avatar--unknown-head" and status == 500))
        ):
            raise ValueError(f"stopped {i}: {status} {reason}")


def index(doc):
    rows = {r["id"]: r for r in doc["cases"]}
    require(len(rows) == len(doc["cases"]), "duplicate IDs")
    return rows


def bootstrap(a):
    inv = inventory(a.inventory)
    meta = dict(
        native=a.native,
        play=a.play,
        accents=["beach-puffin-special", "cosmic-horror-special"],
    )
    for kind in ["head", "tail"]:
        meta[kind] = [
            Path(k).stem for k in sorted(inv) if k.startswith("snakes/" + kind + "s/")
        ][:4]
    return {MEDIA: inv, EXPORTER: meta}


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(required=True, dest="command")
    c = sub.add_parser("capture")
    d = sub.add_parser("diff")
    d.add_argument("--exporter-art", action="store_true")
    k = sub.add_parser("check")
    for s in [c, d]:
        s.add_argument("--host", choices=[MEDIA, EXPORTER])
        s.add_argument("--include-gifs", action="store_true")
    k.add_argument(
        "expected",
        type=Path,
        nargs="?",
        default=ROOT / "server/tests/fixtures/legacy_hosts",
    )
    d.add_argument("expected", type=Path)
    d.add_argument("actual", type=Path)
    k.add_argument("--catalog", type=Path)
    c.add_argument("--out", type=Path, required=True)
    group = c.add_mutually_exclusive_group(required=True)
    group.add_argument("--from", dest="source", type=Path)
    group.add_argument("--inventory", type=Path)
    for flag in ["native", "play", "base-url", "resolve"]:
        c.add_argument("--" + flag)
    c.add_argument("--insecure", action="store_true")
    a = p.parse_args()
    if a.command == "check":
        return check(a)
    hosts = [a.host] if a.host else [MEDIA, EXPORTER]
    if not a.include_gifs:
        print("Partial selection: GIFs excluded")
    if a.host:
        print("Only", a.host)
    if a.command == "diff":
        return compare(a, hosts)
    for h in hosts:
        destination(a, h)
    if a.insecure:
        print("WARNING: TLS verification disabled", file=sys.stderr)
    if a.source:
        require(a.source.resolve() != a.out.resolve(), "separate output required")
    else:
        require(a.native and a.play, "game IDs required")
    for h in hosts:
        meta = (
            read(a.source / h.split(".")[0] / "manifest.json")["inventory"]
            if a.source
            else bootstrap(a)[h]
        )
        capture(a, h, meta)


def validate(folder, row):
    i = row["id"]
    h = row["response_headers"]
    require(all(row[k] == v for k, v in cache(h).items()), i)
    require(
        all(
            k == k.lower()
            and isinstance(v, list)
            and v
            and all(isinstance(s, str) for s in v)
            for k, v in h.items()
        ),
        i,
    )
    for tag in h.get("etag", []):
        pattern = (
            r'"[0-9a-f]{32}"'
            if row["host"] == EXPORTER and not i.startswith("system")
            else r'(?:W/)?"[^"\s]*"'
        )
        require(re.fullmatch(pattern, tag), i + " etag")
    file = row["body_file"]
    gif = row["gif"]
    if row["size"] is None:
        require(
            row["slot"]
            and row["incomplete"]
            and not file
            and not gif
            and row["sha256"] is None,
            i,
        )
        return
    require(
        100 <= row["status"] < 600 and re.fullmatch("[a-f0-9]{64}", row["sha256"]), i
    )
    if row["method"] != "HEAD" and "content-length" in h:
        require(h["content-length"] == [str(row["size"])], i + " length")
    if gif:
        require(
            not file
            and row["slot"]
            and h["content-type"] == ["image/gif"]
            and row["status"] == 200
            and gif["frames"] == len(gif["delays_cs"]) > 0
            and min(gif["width"], gif["height"]) > 0
            and all(type(t) == int and 0 <= t <= 65535 for t in gif["delays_cs"])
            and (gif["loop"] is None or 0 <= gif["loop"] <= 65535),
            i,
        )
        return
    if row["incomplete"] and not file:
        return
    if row["method"] == "HEAD":
        require(file is None, i)
        data = b""
    else:
        require(file in [i + "." + x for x in ["svg", "txt", "png"]], i)
        data = (folder / file).read_bytes()
        require(not data.startswith((b"GIF87a", b"GIF89a")), i)
    require(len(data) == row["size"] and digest(data) == row["sha256"], i + " body")
    if i in ["system--root", "system--version"] and row["status"] == 200:
        require(data.strip() and len(data.decode().splitlines()) == 1, i)


def catalog(folder, rows, override):
    import base64

    root = ROOT / "server/src/customizations/catalog_art"
    root = override or (
        root if root.exists() else ROOT / "server/tests/fixtures/design_kit/catalog"
    )
    print("Catalog", root.relative_to(ROOT) if root.is_relative_to(ROOT) else root)
    vendor = {
        str(p.relative_to(root)): p.read_bytes()
        for kind in ["heads", "tails"]
        for p in (root / kind).glob("*.svg")
    }
    require(vendor, "empty catalog")
    bucket = {}
    for i, r in rows.items():
        if i.startswith(("heads--", "tails--")):
            b = (folder / r["body_file"]).read_bytes()
            require(ET.fromstring(b).tag.endswith("svg"), i)
            for v in r["response_headers"].get("x-goog-hash", []):
                if v.startswith("md5="):
                    require(hashlib.md5(b).digest() == base64.b64decode(v[4:]), i)
            bucket[r["path"][8:]] = b
    print(
        "| File | Bucket bytes / SHA256 | Vendor bytes / SHA256 | Comparison |\n|---|---|---|---|"
    )

    def describe(b):
        return f"{len(b)} {digest(b)}" if b is not None else "—"

    for k in sorted(bucket.keys() | vendor.keys()):
        x, y = bucket.get(k), vendor.get(k)
        if x is None:
            note = "vendor-only"
        elif y is None:
            note = "bucket-only"
        elif x == y:
            note = "identical"
        elif x.split() == y.split():
            note = "different whitespace"
        else:
            a, b = map(ET.fromstring, (x, y))
            attrs = {
                key
                for n, m in zip(a.iter(), b.iter())
                for key in n.keys() + m.keys()
                if n.get(key) != m.get(key)
            }
            note = "different " + (", ".join(sorted(attrs)) or "XML markup")
        print(f"| {k} | {describe(x)} | {describe(y)} | {note} |")


def check(a):
    missing = []
    for host in [EXPORTER, MEDIA]:
        folder = a.expected / host.split(".")[0]
        doc = read(folder / "manifest.json")
        rows = index(doc)
        meta = doc["inventory"]
        cases = attempts(host, meta, rows)
        require(rows.keys() == cases.keys(), str(rows.keys() ^ cases.keys()))
        require(type(doc["run"]["insecure"]) is bool, "mode")
        if host == MEDIA:
            require(
                sum(k.startswith("snakes/heads/") for k in meta) == 106
                and sum(k.startswith("snakes/tails/") for k in meta) == 87,
                "listing drift",
            )
        if host == EXPORTER:
            require(
                meta["accents"] == ["beach-puffin-special", "cosmic-horror-special"],
                "accent selection",
            )
            inv = read(a.expected / "media/manifest.json")["inventory"]
            for kind in ["head", "tail"]:
                require(
                    meta[kind]
                    == [
                        Path(k).stem
                        for k in sorted(inv)
                        if k.startswith("snakes/" + kind + "s/")
                    ][:4],
                    kind,
                )
        files = {"manifest.json"}
        resolved = set()
        for i, c in cases.items():
            r = rows[i]
            require(all(r[k] == v for k, v in c.items()), i)
            if r["incomplete"] or not c["slot"]:
                require("source" not in r, i + " unexpected source")
            if r["incomplete"]:
                require(
                    host == EXPORTER
                    and isinstance(r["incomplete"], str)
                    and r["incomplete"].strip(),
                    i,
                )
                if not c["slot"]:
                    missing.append(i)
                    print("Incomplete attempt", i, r["incomplete"], file=sys.stderr)
                if r["incomplete"] == "unsent":
                    require(set(r) == set(c) | {"incomplete"}, i)
                    continue
            elif r["slot"]:
                require(
                    r["slot"] not in resolved
                    and r["status"]
                    == {"gif--bad-size": 400, "gif--missing-game": 404}.get(i, 200)
                    and bool(r["gif"]) == (r["status"] == 200),
                    i,
                )
                source = r.get("source")
                headers = r["response_headers"]
                if source == "prod":
                    require(
                        headers.get("x-cache-hit") == ["miss"] and "age" not in headers,
                        i + " stale prod source",
                    )
                else:
                    require(
                        isinstance(source, str)
                        and re.fullmatch(r"local-exporter@[0-9a-f]{40}", source),
                        i + " invalid source",
                    )
                    require(
                        r["x_cache_hit"] is None
                        and not {"via", "age", "x-cache-hit"}.intersection(headers),
                        i + " CDN headers on local source",
                    )
                resolved.add(r["slot"])
            if not r["incomplete"] and host == EXPORTER:
                if i.startswith("avatar--") or "--bad-" in i:
                    expected = 400
                elif "unknown" in i or "missing-game" in i:
                    expected = 404
                else:
                    expected = 200
                require(r["status"] == expected, i)
                if i.startswith("wide--"):
                    require(
                        r["response_headers"]["content-type"]
                        == ["image/png" if i.endswith("png") else "image/svg+xml"],
                        i,
                    )
                if r["gif"]:
                    require(
                        r["gif"]["frames"]
                        == (
                            1
                            if "--frame" in i
                            else doc["preflight"][i.split("--")[0]]["frames"]
                        ),
                        i,
                    )
            validate(folder, r)
            if r["body_file"]:
                files.add(r["body_file"])
            if host == MEDIA:
                require(
                    r["status"]
                    == (404 if i in ("missing--svg", "head--missing") else 200),
                    i,
                )
                if i.startswith(("heads--", "tails--")):
                    require(r["size"] == meta[r["path"][1:]], i)
        require(files == {p.name for p in folder.iterdir()}, "orphan files")
        slots = {c["slot"] for c in cases.values() if c["slot"]}
        require(
            not slots - resolved,
            "unresolved slots: " + ", ".join(sorted(slots - resolved)),
        )
        if host == MEDIA:
            catalog(folder, rows, a.catalog)
    require(not missing, "PARTIAL: missing non-GIF cases: " + ", ".join(missing))


def compare(a, hosts):
    art = getattr(a, "exporter_art", False)
    excluded = {"ascii--bad-frame", "ascii--missing-game", "native--ascii",
                "native--txt", "play--ascii", "play--txt"}
    if art:
        require(hosts == [EXPORTER] and not a.include_gifs, "select only exporter without GIFs")
        print("Exporter art only, excluding", *sorted(excluded))

    def equivalent(i, x, y):
        if not (art and i.startswith("wide--") and x["status"] == y["status"] == 200):
            return False
        left = a.expected / "exporter" / x["body_file"]
        right = a.actual / "exporter" / y["body_file"]
        if i.endswith("--svg"):
            def normalize(path):
                return re.sub(rb"<!-- Copyright \(c\) [0-9]{4} Battlesnake Inc\. -->",
                              b"<!-- year -->", path.read_bytes(), count=1)
            return normalize(left) == normalize(right)
        if not i.endswith("--png"):
            return False
        from PIL import Image

        with Image.open(left) as first, Image.open(right) as second:
            require(first.size == second.size == (384, 128), i + " dimensions")
            pixels = first.width * first.height
            total = large = 0
            for p, q in zip(first.convert("RGBa").getdata(), second.convert("RGBa").getdata()):
                delta = [abs(u - v) for u, v in zip(p, q)]
                total += sum(delta)
                large += max(delta) > 32
            print(i, "mean", total / (4 * pixels), "fraction >32", large / pixels)
            return total <= 8 * pixels and large * 50 <= pixels

    exact = {"content-type", "cache-control", "content-encoding", "location", "vary"}
    errors = []
    for host in hosts:

        def load(root):
            folder = root / host.split(".")[0]
            manifest = read(folder / "manifest.json")
            rows = index(manifest)
            if art:
                expected = {i for i, r in matrix(host, manifest["inventory"]).items()
                            if r["slot"] is None} - excluded
                rows = {i: r for i, r in rows.items() if r["slot"] is None and i not in excluded}
                require(len(expected) == 35 and rows.keys() == expected and
                        all(not r.get("incomplete") for r in rows.values()), "incomplete exporter art")
            for i, r in rows.items():
                require(re.fullmatch("[a-zA-Z0-9_.%~-]+", i) and r["host"] == host, i)
                if r.get("incomplete"):
                    print("gap", i, r["incomplete"])
                elif a.include_gifs or not r["slot"]:
                    validate(folder, r)
            return {
                i: r
                for i, r in rows.items()
                if not r.get("incomplete") and (a.include_gifs or not r["slot"])
            }

        left, right = load(a.expected), load(a.actual)
        require(left.keys() == right.keys(), str(left.keys() ^ right.keys()))
        for i, x in left.items():
            y = right[i]
            tolerated = x["sha256"] != y["sha256"] and equivalent(i, x, y)
            if tolerated:
                print("tolerated", i)
            for key in [
                "method",
                "path",
                "request_headers",
                "status",
                "gif",
                "slot",
                "sha256",
                "size",
            ]:
                if x[key] != y[key]:
                    if key in ("sha256", "size") and (
                        tolerated or x["gif"] or i in ["system--root", "system--version"]
                    ):
                        print("drift", i, key)
                    else:
                        errors.append((i, key))
            h, j = x["response_headers"], y["response_headers"]
            if art and x["path"].startswith(("/avatars/", "/customizations/")) and not 200 <= x["status"] < 300:
                # Arena's release gate makes even a missing slug time-dependent.
                # Require the new policy on the actual response, including ETag absence.
                h = {**h, "cache-control": ["no-store"]}
                h.pop("etag", None)
            for k in sorted(h.keys() | j.keys()):
                if h.get(k) == j.get(k):
                    continue
                if k == "content-length" and x["method"] != "HEAD":
                    continue
                if (
                    k in exact
                    or k.startswith("access-control-")
                    or k == "content-length"
                    or (
                        k == "etag"
                        and [t.startswith("W/") for t in h.get(k, [])]
                        != [t.startswith("W/") for t in j.get(k, [])]
                    )
                ):
                    errors.append((i, k))
                else:
                    print("drift", i, k)
    require(not errors, str(errors))


if __name__ == "__main__":
    main()

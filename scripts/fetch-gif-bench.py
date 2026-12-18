"""Fetch only explicitly listed public replays, never rendered assets."""
import hashlib
import json
import os
from pathlib import Path
import sys
import time
import urllib.request
import uuid


def check(ok, message):
    if not ok:
        raise ValueError(message)


def metadata(response, game_id):
    game = response["Game"]
    check(game["ID"] == game_id and game["Status"] == "complete", game)
    check(response.get("LastFrame") is not None, "missing final turn")
    count = response["LastFrame"]["Turn"] + 1
    check(count > 0 and min(game["Width"], game["Height"]) > 0, "bad dimensions or count")
    return game, count


def append_page(frames, page, total):
    batch = page["Frames"]
    check(0 < len(batch) <= 100 and page["Count"] == len(batch), "invalid Count")
    for frame in batch:
        check(frame["Turn"] == len(frames) < total, "unexpected turn")
        frames.append(frame)
    check(len(batch) == 100 or len(frames) == total, "early short page")


def offline():
    root = Path(__file__).resolve().parents[1] / "server/tests/fixtures/engine-capture-addedb91"
    game, total = metadata(json.loads((root / "engine_game.json").read_bytes()),
                           "addedb91-93ef-4889-a936-d0caef728a8c")
    check((game["Width"], game["Height"], total) == (11, 11, 78), "fixture metadata")
    page = json.loads((root / "engine_frames_offset0_limit100.json").read_bytes())
    frames = []
    append_page(frames, page, total)
    check(len(frames) == total, "fixture turns")
    for case, invalid in [
        ("mismatched Count", {**page, "Count": total - 1}),
        ("early short page", {"Count": total - 1, "Frames": frames[:-1]}),
    ]:
        try:
            append_page([], invalid, total)
        except ValueError:
            continue
        raise AssertionError(f"fixture accepted {case}")


last = 0


def get(path):
    global last
    time.sleep(max(0, last + 1.05 - time.monotonic()))
    req = urllib.request.Request("https://engine.battlesnake.com/games/" + path,
                                 headers={"User-Agent": "Arena-GIF-evidence/1.0 (DEV-3233)"})
    with urllib.request.urlopen(req, timeout=30) as response:
        result = json.load(response)
    last = time.monotonic()
    return result


def capture(root, spec):
    gid = str(uuid.UUID(spec["id"]))
    target = root / (gid + ".json")
    if target.exists():
        data = json.loads(target.read_bytes())
        game, frames = data["Game"], data["Frames"]
    else:
        game, total = metadata(get(gid), gid)
        check(total == spec["frames"], "unexpected final turn")
        frames = []
        while len(frames) < total:
            append_page(frames, get(f"{gid}/frames?offset={len(frames)}&limit=100"), total)
    check(game["ID"] == gid and game["Status"] == "complete", gid)
    check([f["Turn"] for f in frames] == list(range(spec["frames"])), gid)
    check((game["Width"], game["Height"], len(frames[0]["Snakes"])) ==
          (spec["width"], spec["height"], spec["snakes"]), gid)
    payload = json.dumps({"Game": game, "Frames": frames}, sort_keys=True).encode()
    part = target.with_suffix(".part")
    part.write_bytes(payload)
    os.replace(part, target)
    print(gid, hashlib.sha256(payload).hexdigest(), flush=True)


if __name__ == "__main__":
    offline()
    output = Path(sys.argv[1])
    output.mkdir(parents=True, exist_ok=True)
    for entry in json.loads(Path(sys.argv[2]).read_bytes()):
        capture(output, entry)

"""Render public game windows and verify decoded samples in the PR job."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from uuid import UUID


def fetch(game_id):
    url = f"https://arena.battlesnake.com/api/games/{UUID(game_id)}"

    def read(endpoint):
        return json.loads(subprocess.check_output(
            ["curl", "--silent", "--show-error", "--fail", "--retry", "3", url + endpoint]))

    data = read("")
    game, last = data["Game"], data["LastFrame"]
    if game["Status"] != "complete" or game["ID"] != game_id:
        raise ValueError(game_id)
    frames = []
    while len(frames) <= last["Turn"]:
        page = read(f"/frames?offset={len(frames)}&limit=100")
        if not page["Count"] or page["Count"] != len(page["Frames"]):
            raise ValueError(f"Bad page at {len(frames)}")
        frames.extend(page["Frames"])
    if [f["Turn"] for f in frames] != list(range(last["Turn"] + 1)):
        raise ValueError("Non-contiguous replay")
    names = {s["ID"]: s["Name"] for s in last["Snakes"]}
    for frame in frames:
        snakes = frame["Snakes"]
        if (not all(names) or len(snakes) != len(names)
                or {s["ID"]: s["Name"] for s in snakes} != names):
            raise ValueError(f"Roster mismatch at {frame['Turn']}")
    return game, frames


def render(binary, directory, test, count, **env):
    directory.mkdir()
    output = subprocess.check_output(
        [binary, test, "--ignored", "--nocapture"], text=True,
        env=dict(os.environ, ARENA_VIDEO_SAMPLES_DIR=str(directory), **env))
    print(output)
    if not re.search(rf"test result: ok\. {count} passed;", output):
        raise ValueError("Unexpected number of samples rendered")


def verify(clip, expected):
    count = subprocess.check_output([
        "ffprobe", "-v", "error", "-count_frames", "-select_streams", "v:0",
        "-show_entries", "stream=nb_read_frames", "-of", "csv=p=0", clip])
    if int(count) != expected:
        raise ValueError(f"{clip}: {count!r} != {expected}")


def extract(clip, label, sample, crop=""):
    png = clip.with_name(f"{clip.stem}-{label}-{sample}.png")
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", "-i", clip,
                    "-vf", rf"select=eq(n\,{sample}){crop}", "-frames:v", "1",
                    "-update", "1", png], check=True)
    if not png.stat().st_size:
        raise ValueError(png)


def window(binary, root, w, game, frames):
    start, end = w["from"], w["to"]
    subset = frames[start:end + 1]
    final = subset[-1]
    deaths = sorted([d["Turn"], s["Name"], d["Cause"]] for s in final["Snakes"]
                    if (d := s.get("Death")) and d["Turn"] > start)
    survivors = [s["Name"] for s in final["Snakes"] if not s.get("Death")]
    if (final["Turn"] != end or deaths != w["deaths"]
            or (end == len(frames) - 1) != bool(w["winner"])
            or (w["winner"] and survivors != [w["winner"]])):
        raise ValueError(w)
    directory = root / f"{w['game']}-{start}-{end}"
    payload = json.dumps(subset).encode()
    with tempfile.TemporaryDirectory() as tmp:
        source = Path(tmp).resolve() / "frames.json"
        source.write_bytes(payload)
        render(binary, directory, "render_prod_window_samples", 1,
               ARENA_PROD_WINDOW_FRAMES=str(source), ARENA_GAME_ID=w["game"],
               ARENA_LAST_TURN=str(len(frames) - 1), ARENA_GAME_TYPE=game["RulesetName"],
               ARENA_GAME_TITLE=game["RulesetName"].replace("_", " ").title(),
               ARENA_BOARD_WIDTH=str(game["Width"]), ARENA_BOARD_HEIGHT=str(game["Height"]))
    hold = 45 + 8 * (end - start)
    samples = {"intro": 20, "hold": hold + 20, "card": hold + 75}
    for turn, _, _ in deaths:
        for delta in (-1, 0, 20, 45, 90):
            sample = 45 + 8 * (turn - start) + delta
            if sample < hold + 30:
                samples[f"T{turn}{delta:+}"] = sample
    for variant, y, height in [("square", 860, 220), ("vertical", 260, 200)]:
        clip = directory / f"prod-window-{variant}.mp4"
        verify(clip, hold + 105)
        for label, sample in samples.items():
            extract(clip, label, sample)
            if label.endswith("+0"):
                extract(clip, label + "-roster", sample, f",crop=1080:{height}:0:{y}")
        yield dict(w, variant=variant, samples=samples, sha256=hashlib.sha256(payload).hexdigest())


def main(binary, output):
    root = Path(output).resolve()
    root.mkdir()
    games = {}
    index = []
    for w in json.loads(Path(__file__).with_name("clip-evidence-windows.json").read_text()):
        key = w["game"]
        if key not in games:
            games[key] = fetch(key)
        index.extend(window(binary, root, w, *games[key]))
    render(binary, root / "clear", "render_sample_video_", 3)
    for name in ("square", "vertical", "square-rewardless"):
        verify(root / "clear" / f"sample-{name}.mp4", 300)
    render(binary, root / "red-health", "render_red_health_samples", 1)
    # Compare the last sample at 16 to the first at 15 after H.264 decoding.
    transition = 45 + 8
    for variant in ("square", "vertical"):
        clip = root / "red-health" / f"rufus-{variant}.mp4"
        verify(clip, transition + 30 + 75)
        extract(clip, "health16", transition - 1, ",scale=540:-2")
        extract(clip, "health15", transition, ",scale=540:-2")
    (root / "index.json").write_text(json.dumps(
        {"head": os.environ["HEAD_SHA"], "windows": index}, indent=2))


if __name__ == "__main__":
    main(*sys.argv[1:])

"""Uses the renderer from another language: ask for the kills of a demo, compute a camera path
here, render it, and read back where the video is.

    python3 examples/pipeline.py <demo URL, or path inside the container>
"""

import json
import math
import subprocess
import sys

RENDERER = ["docker", "compose", "run", "--rm", "-T", "renderer"]


def main(demo: str) -> None:
    info = json.loads(subprocess.run([*RENDERER, "--info", demo], check=True, stdout=subprocess.PIPE).stdout)
    kill = max(info["kills"], key=lambda k: k["game_time_s"])
    print(f"last kill at {kill['game_time_s']:.0f} s, tick {kill['tick']}")

    # one [x, y, z, pitch, yaw] per frame (60 per second): a slow pan high over the middle of the map
    seconds = 4
    frames = seconds * 60
    poses = [[0, 0, 4000, 60, 90 * math.sin(math.pi / 2 * f / frames)] for f in range(frames)]
    job = {
        "name": "pipeline",
        "demo": demo,
        "clip": {"start": f"{kill['tick'] - 3 * 64}t", "end": f"{kill['tick'] + (seconds - 3) * 64}t"},
        "camera": {"type": "poses", "poses": poses},
    }
    # JSON is YAML
    out = subprocess.run([*RENDERER, "--json", "-"], input=json.dumps(job).encode(), check=True, stdout=subprocess.PIPE).stdout
    for line in out.splitlines():
        video = json.loads(line)
        print(f"{video['path']}: ticks {video['start_tick']}..{video['end_tick']}, {video['frames']} frames")


if __name__ == "__main__":
    main(sys.argv[1])

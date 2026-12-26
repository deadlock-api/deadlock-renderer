# deadlock-renderer

Renders clips from Deadlock demo files (`.dem`) to video, **with game sound**, using the **real
game client** headless in Docker. Free cameras, camera moves, HUD control and frame-exact timing
included. Use it as a **Rust library**, or from **any language** through YAML/JSON job files.

```
your pipeline ─► deadlock-renderer ─► Steam client (headless) ◄─ Deadlock (Windows build via GE-Proton, Vulkan)
                     │  VConsole2: playdemo / demo_goto / spec_player / spec_goto (per frame)        │
                     │                                                    VK_LAYER_DLR_capture (virtual swapchain)
                     ├──────────────────────────── ffmpeg (NVENC / x264 / x265 / SVT-AV1) ◄── raw frames
                     └──────────────────────────── PulseAudio null sink (recorded) ◄── game sound (WASAPI)
```

| crate | what it does | needs the game |
|---|---|---|
| [`deadlock-camera`](crates/camera) | camera rigs: sky, chase, orbit, POV, keyframed paths, glides, your own; one pose per frame | no |
| [`deadlock-demo-info`](crates/demo-info) | players, kills, match clock and hero positions of a demo | no |
| [`deadlock-renderer`](crates/renderer) | drives the game, captures frames and sound, encodes; plus the command line program | yes |

This is an unofficial community project, not affiliated with Valve.

## Requirements

- Docker on Linux with an NVIDIA GPU and the
  [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html):
  Docker injects the driver, Vulkan and NVENC through CDI (`nvidia.com/gpu=all`).
  (The renderer also works on AMD/Intel via Mesa or CPU-only via lavapipe; change `devices` and
  `VK_LOADER_DRIVERS_SELECT` in `docker-compose.yml` for that.)
- A Steam account that **owns Deadlock**. The game only plays demos after Steam confirms
  ownership, so the container runs a real, headless Steam client logged into this account.
  The account must log in with just a password (no Steam Guard prompt).
- The `steam` AppArmor profile on the host. Ubuntu 24.04+ ships it. Steam's runtime needs
  unprivileged user namespaces, which Ubuntu only grants to profiles that allow them.

> [!WARNING]
> The renderer **modifies the game copy and Steam account it uses**: it patches `gameinfo.gi`,
> writes `citadel/addons/pak01_dir.vpk`, overwrites the video settings and resets the account's
> crosshair. Use a separate game copy (the default, `./data/game`) and preferably a separate
> account, not the ones you play with. The game runs with `-insecure` and only plays demos.

## Setup

```sh
cat > .env <<EOF
STEAM_LOGIN=...
STEAM_PASSWORD=...
EOF

docker compose build
```

**Demos only play on the game build they were recorded with.** The `update` service installs or
updates the game in `./data/game` (via steamcmd) and runs before every renderer start, so the
renderer always uses the latest build. The first run downloads the whole game (~40 GB).
`docker compose run --rm --no-deps renderer …` skips the update.

## Usage

```sh
docker compose run --rm renderer                          # every *.yaml in ./jobs
docker compose run --rm -T renderer - < my-clip.yaml      # one file from stdin
docker compose run --rm renderer /jobs/examples           # a directory or file in ./jobs
docker compose run --rm renderer --check                  # validate only
docker compose run --rm renderer --info <demo URL or path>    # players + kills as JSON
docker compose run --rm renderer --schema                     # JSON schema of the format
docker compose run --rm renderer --json                       # one JSON line per finished video on stdout
```

- Videos go to `./output/<name>.mp4` unless `output` says otherwise.
- Demos can be URLs, or files in `./demos` (as `/demos/<file>`). Downloads are cached in `./data/cache`.
- All files are validated before anything is rendered.
- The jobs in `jobs/examples` use a match from October 2026: put in the demo of a recent match
  before rendering them (see above, old demos do not play).
- The exit code is non-zero if any video failed; `--fail-fast` stops at the first failure.

`jobs/schema.json` is the JSON schema of the format. Point your editor at it, e.g. with
`# yaml-language-server: $schema=schema.json` as the first line, for completion and validation.

## Use it in your pipeline

### Rust

```toml
[dependencies]
deadlock-renderer = { git = "https://github.com/deadlock-api/deadlock-renderer", default-features = false }
```

```rust
use deadlock_renderer::spec::{Camera, Clip, DemoSource, Role, Shot, Target};
use deadlock_renderer::{Config, Renderer, VideoSpec};

let mut renderer = Renderer::new(Config::from_env()?);
let demo = DemoSource::Replay { match_id: 113347457, cluster: 181, salt: 1793946351 };

// look into the demo to decide what to render
let info = renderer.demo_info(&demo).await?;
println!("{} kills", info.kills.len());

let killer = Target::Role(Role::Killer);
let video = VideoSpec {
    shots: vec![
        Shot::new(Camera::sky(killer.clone())).lasting(2.0),
        Shot::new(Camera::orbit(killer)).gliding(1.0),
    ],
    ..VideoSpec::new(demo, Clip::kill(0, 4.0, 2.0))
};
let rendered = renderer.render(&video, "first-kill").await?;   // path, demo ticks, frames
renderer.shutdown().await;
```

`Renderer` keeps the game running between videos, so render many with one instance.

**Your own cameras** are closures (or types that implement `CameraRig`): players' positions in,
camera position and view out. They work everywhere the built-in ones do, including glides:

```rust
let above = |scene: &Scene<'_>, frame: &Frame| {
    let body = scene.body(slot, frame.tick)?;
    Ok((add(body, [0.0, -300.0, 100.0 + 50.0 * frame.seconds as f32]), View::Point(body)))
};
Shot::new(Camera::custom(above))
```

See [`custom_camera.rs`](crates/renderer/examples/custom_camera.rs) for a complete program. It has
to run where the game runs: the Docker target `runtime` has everything except a program, so build
your image on top of it:

```sh
docker build --target runtime -t deadlock-renderer-runtime .
```

```dockerfile
FROM rust:1-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler libprotobuf-dev
WORKDIR /src
COPY . .
RUN cargo build --release

FROM deadlock-renderer-runtime
COPY --from=build /src/target/release/my-pipeline /usr/local/bin/
ENTRYPOINT ["my-pipeline"]
```

Run it with the options of the `renderer` service in `docker-compose.yml` (GPU, AppArmor
profile, volumes). `Config` holds all paths, limits and credentials.

**Only the cameras?** `deadlock-camera` is plain math without the game, Docker or async. It gives
you `position, pitch, yaw` per frame for any source of player positions, e.g. for a map viewer or
your own `spec_goto` tooling.

### Any other language

Job files are YAML, and JSON is YAML: write a job to stdin, read the result from stdout.

```sh
docker compose run --rm -T renderer --info /demos/match.dem | jq .kills      # find moments
docker compose run --rm -T renderer --json - < job.json              # {"path": …, "start_tick": …, "frames": …}
```

Compute camera paths yourself with `camera: {type: poses, poses: [[x, y, z, pitch, yaw], …]}`, one
entry per frame. [`examples/pipeline.py`](examples/pipeline.py) does all of this from Python.

## The job format

A YAML document is one video, or `defaults` plus a list of `videos` (each deep-merged over the
defaults). A file can hold several documents separated by `---`. See `jobs/examples/`.

```yaml
name: kill-1                         # log name and default output file name
demo: http://replay181.valve.net/1422450/113347457_1793946351.dem.bz2
#     or a path, {url}, {path}, or {match_id: 113347457, cluster: 181, salt: 1793946351}
clip: {kill: 0, before: 6s, after: 2s}
resolution: 1080p                    # 1920x1080, 720p, 4k, {width, height}
graphics: high                       # low | medium | high | ultra, or {preset, <setting>: value}
hud: false                           # or true, or {minimap: false, kill_feed: false, …} (see HUD below)
audio: true                          # game sound (default); false renders silent videos 2-3x faster
preroll: 1s                          # rendered and dropped before every shot (camera settle, calibration)
output: {path: /output/kill-1.mp4, codec: h264, encoder: auto, crf: 20}
camera: killer                       # for the whole clip, or as the default for shots
shots:                               # optional: split the clip into shots with their own cameras
  - duration: 2s
    camera: {type: sky, target: killer, height: {from: 2500, to: 900}}
  - duration: 2s
    transition: 1s                   # glide from the previous camera instead of cutting
    camera: {type: pov, from: victim, look_at: killer}
  - camera: killer                   # the last shot runs to the end of the clip
console: []                          # extra game console commands before every shot (advanced)
```

### Values

| kind | forms |
|---|---|
| durations | `2.5`, `"2.5s"`, `"500ms"`, `"1m30s"` |
| times (`at`, `start`, `end`, `until`) | match clock as seconds `845.2` or `"14:05.2"` (the in-game timer, as in kill feeds and match metadata), or demo ticks `"6837t"` |
| players | `killer`, `victim` (kill clips), a player name, `{account_id}`, `{steam_id}`, `{hero_id}`, `{slot}`, `{name}` |
| positions | `[x, y, z]`, a player, or `{player, offset: [x, y, z]}` (moves with the player) |
| animated numbers | `500` or `{from: 2500, to: 900, ease: smooth \| linear}` (over the shot) |

### Clip

Exactly one of:
- `kill: <index>` (from `--info`), with `before`/`after`,
- `at: <time>` with `before`/`after`,
- `start: <time>` + `end: <time>`.

### Cameras

| camera | shorthand | parameters (all distances in game units, angles in degrees) |
|---|---|---|
| `auto` | `auto` | the game's auto-director |
| `player` | `killer`, `victim`, a name | `target`: the player's own over-the-shoulder view; `distance` (game units behind the hero, game default ≈ 135) and `fov` (50–150, default 90) pull it back / widen it, e.g. for portrait renders |
| `sky` | `sky:killer` | `target`, `height`, `pitch` (90 = straight down), `yaw` (default: direction of travel), `smoothing` |
| `chase` | `chase:victim` | `target`, `distance`, `height`, `smoothing`: behind the target along its direction of travel |
| `orbit` | `orbit:killer` | `target`, `radius`, `height`, `speed` (°/s, negative = clockwise), `angle`, `smoothing` |
| `fixed` | | `position`, `look_at` (a position) or `angles: [pitch, yaw]`, `smoothing`: a camera that can ride along with a player and look at another |
| `pov` | | `from`, `look_at`, `eye_height`, `forward`, `smoothing`: from one player's eyes, aimed at another |
| `path` | | `keyframes: [{time, position, look_at \| angles}]`, `smooth`: free camera moves; positions can be player-relative |
| `poses` | | `poses: [[x, y, z, pitch, yaw], …]`: one given pose per frame (60 per second) from the shot start |

- Every numeric camera parameter can be animated (`{from, to}`), e.g. crane shots, push-ins and
  orbit zooms.
- `smoothing` is a time constant (default `0.3s`) that keeps the camera from jittering.
- Shots cut by default. `transition: <duration>` on a shot glides from the previous computed
  camera into the new one. Transitions need computed cameras (not `auto`/`player`) on both sides.
- Computed cameras have no collision with the map: keep orbit radii and offsets modest, or the
  camera may pass through walls.

### HUD

`hud` is set per video, and per shot on top of it: a shot's toggles add to the video's
(`<component>: true` re-enables one), and a shot's `hud: true`/`false` just shows/hides the HUD.
Each value is one of:
- `false`: clean frames (default),
- `true`: the full game HUD,
- a mapping that toggles single components:

```yaml
hud:
  minimap: false           # <component>: false hides it
  kill_feed: false
  watermark: false
  hide: [chat, "#SomePanelId"]   # same, as a list; "#Id" hides any Panorama panel by id
  only: top_bar            # show only this component
  css: "#TopBar { opacity: 0.6; }"   # extra Panorama CSS for the HUD stylesheet
```

| component | |
|---|---|
| `top_bar` | heroes, scores, clock |
| `minimap` | minimap and location label |
| `kill_feed` | kill and event feed |
| `chat` | chat |
| `abilities` | ability and item bar |
| `player_stats` | souls, stats and items at the bottom left |
| `health` | health bar and abilities near the hero |
| `crosshair` | crosshair |
| `modifiers` | buff/debuff bars |
| `damage_meter` | damage meter and summaries |
| `announcements` | announcements and toasts |
| `objectives` | objective health |
| `spectator_bar` | spectator/replay bar |
| `hints` | hints |
| `combat_log` | combat log |
| `watermark` | "MATCH … / SERVER CPU" text in the corner |
| `unit_names` | player names above heroes' health bars; **hidden by default** (also with `hud: false`), `unit_names: true` shows them |
| `chat_bubbles` | typed chat, pings and typing indicators as speech bubbles from the top bar's portraits (`chat` is only the chat panel); part of the HUD (`hud: false`, the default, hides them too), and **hidden by default when the HUD is shown**: `chat_bubbles: true` shows them |
| `marker_names` | player names on the position markers of heroes out of sight (behind walls, off screen; the unit indicators' own stylesheet); **hidden by default when the HUD is shown**: `marker_names: true` shows them |
| `perf_stats` | frame time / FPS, ping and "Slow server frame" warnings in the top right corner (the engine's telemetry panel, since the 2026-10-30 update); **hidden by default when the HUD is shown**: `perf_stats: true` shows them |

Hidden components are applied the way game mods work: the renderer writes an addon VPK with
extended HUD stylesheets (and mounts `citadel/addons` in `gameinfo.gi`). The stylesheets load at
game start, so shots that hide *different* components cause a game restart (~10 s) in between.
`only` is a console setting and needs no restart.

### Audio

Videos have the game's sound by default: everything the spectator hears from the camera's
position, as in the game's own spectator mode. The sound track is AAC (192 kbit/s, 48 kHz stereo).

- Videos with audio render in **real time** (the game's sound runs on a real-time clock). A 6 s
  clip takes about 6 s plus the preroll and ~2 s of setup per shot. `audio: false` renders as
  fast as the GPU allows.
- Every sound starts where the game itself starts it: on the game's first mix block (11.6 ms)
  after the frame that triggers it, so 0–11.6 ms after that frame appears, never before it. See
  "How it works" for how this is measured.
- The GPU should render the chosen resolution and graphics at 60 fps or faster. Frames that
  come late are measured, and the audio is cut to match them.

Videos are always 60 fps: the audio alignment is validated at exactly this rate, and the game's
sound timing is less regular at other rates.

### Graphics and output

- `graphics` is a preset, or a preset plus overrides: `shadow_quality` 0-3, `ssao_quality` 0-3,
  `fog_quality` 0-2, `shader_quality` 0-1, `antialiasing` 0-2, `upscaling` (`none`/`auto`),
  `bloom`, `depth_of_field`, `area_lights`, `particle_feathering`, `motion_blur`.
- `output` is a path, or `{path, codec: h264|hevc|av1, encoder: auto|hardware|software, crf,
  preset, ffmpeg_args: [...]}`.

## Performance

Measured on a Ryzen 7000 (32 threads) with an RTX 3090.

| | |
|---|---|
| render speed, 1080p60 (RTX 3090), `audio: false` | ~150–190 fps, about 2.5–3× real time |
| render speed with audio | real time |
| render speed, 1080p60 (AMD iGPU) | ~7 fps; 720p low ~27 fps |
| render speed, CPU only (lavapipe, 720p low) | ~1.7 fps |
| first video of a run | +~35 s: Steam login, game start, demo download (cached afterwards) |
| per shot | +~3 s: seek, camera settle, preroll |

The 6 example videos (37 s of footage, five of them with audio) render in about 115 s as one batch
on the 3090, including ~35 s for Steam login and game start.

## How it works

- **Steam ownership check.** The game client checks app ownership via `SteamAPI_Init` before
  playing a demo. A logged-in Steam client runs in the container, and Proton's `lsteamclient`
  bridges the Windows game to it.
- **Frame capture.** `startmovie` is development-only in retail builds, so capture is a Vulkan
  layer (`capture-layer/`). It replaces the swapchain with offscreen images, so nothing is ever
  presented to the virtual X server. It emulates acquire/present, present fences and NVIDIA
  Reflex, and streams frames to ffmpeg through a 3-slot read-back ring.
- **Frame-exact timing.** `host_framerate <fps>` advances the demo exactly 1/fps per rendered
  frame, so rendering speed doesn't affect the video.
- **Preroll.** Every shot seeks (`demo_goto <tick> 0 1`) to `start − preroll` while paused, then
  resumes; the layer drops the paused frames and the preroll.
- **Computed cameras.** Hero position tracks are parsed from the demo
  ([haste](https://github.com/deadlock-api/deadlock-api)). The renderer computes one free-camera
  pose per frame and feeds it as `spec_goto` in *lockstep*: the layer pauses at every present
  until that frame's command is sent.
  - Console commands reach the camera a few frames late, and that delay varies between runs. It
    is measured in every capture: during the preroll the camera briefly looks at the sky, and the
    layer's frame thumbnails reveal when that arrives.
  - The engine interpolates the spectator camera between ticks, so hard cuts are rendered as
    separate segments and concatenated. Glides stay in one segment.
- **Audio.** The game opens a WASAPI device through SDL; under Wine that is a PulseAudio null
  sink in the container (48 kHz), whose monitor is recorded with `parec`. Captures with audio run
  in lockstep and release frames at real-time intervals, so game time and the sound clock advance
  together. Every release is timed; a frame that comes more than 2 ms late shifts the schedule,
  and that extra time is cut out of the audio at that frame.
  - The game mixes in blocks of 512 samples at 44.1 kHz (11.6 ms) and starts every sound, and
    every volume change, on the next block boundary.
  - Audio markers: the game is muted (`snd_gain 0`, digital silence) when a capture starts.
    During the preroll it is unmuted and muted again up to six times, each time together with a
    camera cut to the sky. The frame that first shows each sky cut is found in the captured
    frames, so each unmute's first sound belongs to a known frame. Which frame a console command
    lands in is a race in the game (it simulates one frame ahead), so this is observed, not
    assumed.
  - Each marker says the true frame time lies in the block before its onset. The markers are
    spaced so their block phases spread evenly; intersecting their intervals places the block
    grid relative to the frames to about ±1.5 ms. A marker that hit a quiet moment (onset a block
    late) is outvoted.
  - Measured with test sounds started in the same game frame as a visible camera cut
    (`DLR_TEST_COMMANDS`, see Development): over 30 events in five renders, each sound starts
    −0.4 to +15.2 ms after the first frame showing the cut, so inside that frame.
  - Each shot contributes exactly `frames × 48000 / 60` samples, and the track is muxed once over
    all shots.
- **Camera slot.** `spec_player` takes the player controller's entity index (= engine slot + 1).
- **Graphics settings.** They are written to the game's `video.txt`, tagged with the GPU's
  vendor/device id; the game discards the file otherwise.

## Limitations

- Audio needs real-time rendering (see Audio). On CPU-only or slow GPUs use `audio: false`.
- One game instance per container and Steam account, so videos render one after another.
- The Steam password is passed to the Steam client on its command line, so it is visible in the
  container's process list.
- Old demos need the matching game build.

## Development

```sh
cargo clippy --all-targets   # strict workspace lints: no unwrap/expect/panic/indexing outside tests, no unsafe
cargo test
cargo run --release -- --check jobs/examples
cargo run --release -- --info demos/<match>.dem     # players and kills as JSON
cargo run --release -- --plan jobs/examples/showcase.yaml > poses.csv   # computed camera poses
```

```
crates/
  camera/             camera rigs (poses per frame)
  demo-info/          demo parsing (haste): players, kills, match clock, position tracks
  renderer/src/
    render.rs         renders videos on one reused game instance
    spec.rs           what to render; the YAML job format     jobs.rs   loading job files
    plan.rs           video + demo → capture segments
    game/             Steam, the game session, VConsole, graphics settings, HUD (addon VPK)
    capture/          capture-layer protocol, lockstep camera feed, sound, ffmpeg
    main.rs           command line
capture-layer/        the Vulkan layer (C)
```

- The game's stderr, including the capture layer's messages, goes to `/tmp/dlr-capture/game.log`
  in the container.
- `DLR_GAME_CONSOLE_LOG=1` keeps the game's `console.log`.
- `DLR_TEST_COMMANDS="<present>:<command>;…"` sends console commands at given presents of every
  lockstep capture (presents count from the start of the capture, the output starts after the
  preroll). This is how the audio sync is tested: a camera cut and a `play <sound>` in the same
  present.
- `cargo run -p deadlock-demo-info --example shots -- <demo> <from_tick> <to_tick>` lists weapon-fire
  events (tick, shooter entity).
- `docker compose run --rm -T --no-deps renderer --console` starts the game and forwards stdin
  lines to its console (output on stdout), for trying out console commands.

### Match metadata through the client

`citadel_match_details <match_id>` makes the client fetch the match's replay salts from the game
coordinator. It then downloads `http://replay<cluster>.valve.net/1422450/<match>_<salt>.meta.bz2`
through Steam's HTTP API, which caches both the URL and the content in Steam's
`appcache/httpcache/`. The GC allows a burst of about 8 such requests before refusing further ones.

## License

[MIT](LICENSE)

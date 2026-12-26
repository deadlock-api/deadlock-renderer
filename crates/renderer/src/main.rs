//! deadlock-renderer: renders Deadlock demo clips to video with the real game client.
//!
//! Videos are described in YAML (see `--schema` and the README). The renderer reads every given
//! file (or directory of `*.yaml`/`*.yml`, or stdin), renders all videos in order and exits.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;
use deadlock_renderer::config::Config;
use deadlock_renderer::demo::DemoStore;
use deadlock_renderer::game::desktop::Desktop;
use deadlock_renderer::game::hud::HudStyles;
use deadlock_renderer::game::video::{GraphicsOverrides, Quality, VideoSettings};
use deadlock_renderer::game::{self, GameSession, LaunchSpec};
use deadlock_renderer::jobs::{self, Job};
use deadlock_renderer::plan::{self, CameraPlan};
use deadlock_renderer::render::Renderer;
use deadlock_renderer::spec;
use deadlock_renderer::util::error_chain;

/// Render Deadlock demo clips to video from YAML job files.
#[derive(Debug, Parser)]
#[command(version)]
#[expect(clippy::struct_excessive_bools, reason = "independent command line flags")]
struct Cli {
    /// YAML files, directories containing `*.yaml`/`*.yml`, or `-` for stdin.
    /// Default: stdin when piped, otherwise `$DLR_JOBS_DIR` (/jobs).
    inputs: Vec<PathBuf>,
    /// Validate the job files and exit.
    #[arg(long)]
    check: bool,
    /// Print the JSON schema of the job format and exit.
    #[arg(long)]
    schema: bool,
    /// Print the players and kills of a demo (URL or path) as JSON and exit.
    #[arg(long, value_name = "DEMO")]
    info: Option<String>,
    /// Print one JSON line per finished video to stdout (path, ticks, frames).
    #[arg(long)]
    json: bool,
    /// Stop at the first failed video.
    #[arg(long)]
    fail_fast: bool,
    /// Print the planned segments and computed camera poses (CSV) instead of rendering.
    #[arg(long)]
    plan: bool,
    /// Development: start the game, send stdin lines to its console and print its output.
    #[arg(long, hide = true)]
    console: bool,
}

type BoxError = Box<dyn std::error::Error>;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            tracing::error!("{}", error_chain(e.as_ref()));
            ExitCode::from(2)
        }
    }
}

fn write_json(value: &impl serde::Serialize) -> Result<(), BoxError> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

async fn run(cli: Cli) -> Result<ExitCode, BoxError> {
    if cli.schema {
        write_json(&spec::json_schema())?;
        return Ok(ExitCode::SUCCESS);
    }
    let cfg = Config::from_env()?;
    if cli.console {
        console(&cfg).await?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(demo) = &cli.info {
        let store = DemoStore::new(cfg.demos_dir.clone());
        let path = store.resolve(demo).await?;
        write_json(&*store.info(&path).await?)?;
        return Ok(ExitCode::SUCCESS);
    }

    let inputs = match cli.inputs.as_slice() {
        [] if std::io::stdin().is_terminal() => vec![cfg.jobs_dir.clone()],
        [] => vec![PathBuf::from("-")],
        given => given.to_vec(),
    };
    let jobs = jobs::load(&inputs, &cfg)?;
    tracing::info!("{} video(s) to render", jobs.len());
    if cli.check || jobs.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    if cli.plan {
        print_plans(&jobs, &cfg).await?;
        return Ok(ExitCode::SUCCESS);
    }

    let mut renderer = Renderer::new(cfg);
    let mut failed = 0usize;
    for (i, job) in jobs.iter().enumerate() {
        let started = Instant::now();
        let n = format!("[{}/{}] {}", i + 1, jobs.len(), job.name);
        tracing::info!("{n}");
        match renderer.render(&job.spec, &job.name).await {
            Ok(video) => {
                tracing::info!("{n} -> {} in {:.1?}", video.path.display(), started.elapsed());
                if cli.json {
                    let mut out = std::io::stdout().lock();
                    serde_json::to_writer(&mut out, &video)?;
                    writeln!(out)?;
                    out.flush()?;
                }
            }
            Err(e) => {
                failed += 1;
                tracing::error!("{n} failed: {}", error_chain(&e));
                if cli.fail_fast {
                    break;
                }
            }
        }
    }
    renderer.shutdown().await;
    tracing::info!("done: {} rendered, {failed} failed", jobs.len() - failed);
    Ok(if failed == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// `--plan`: segments and per-frame camera poses as CSV.
async fn print_plans(jobs: &[Job], cfg: &Config) -> Result<(), BoxError> {
    let store = DemoStore::new(cfg.demos_dir.clone());
    let mut out = std::io::stdout().lock();
    writeln!(out, "video,segment,frame,x,y,z,pitch,yaw")?;
    for job in jobs {
        let path = store.resolve(&job.spec.demo.location()).await?;
        let info = store.info(&path).await?;
        let plan = plan::plan(&info, &job.spec)?;
        for (i, segment) in plan.segments.iter().enumerate() {
            let camera = match &segment.camera {
                CameraPlan::Auto => "auto",
                CameraPlan::Player(..) => "player",
                CameraPlan::Computed(_) => "computed",
            };
            tracing::info!("{} segment {i}: seek {} skip {} frames {} camera {camera}", job.name, segment.seek_tick, segment.skip_frames, segment.frames);
            if let CameraPlan::Computed(poses) = &segment.camera {
                for (f, p) in poses.iter().enumerate() {
                    let [x, y, z] = p.position;
                    writeln!(out, "{},{i},{f},{x:.2},{y:.2},{z:.2},{:.3},{:.3}", job.name, p.pitch, p.yaw)?;
                }
            }
        }
    }
    Ok(())
}

/// `--console`: an interactive game session for exploring console commands.
async fn console(cfg: &Config) -> Result<(), BoxError> {
    use tokio::io::AsyncBufReadExt;

    game::kill_wine(cfg).await;
    let desktop = Desktop::start(cfg).await?;
    let video = VideoSettings::resolve(Quality::Low, &GraphicsOverrides::default())?;
    let spec = LaunchSpec { width: 1280, height: 720, video, hud: HudStyles::default() };
    let session = GameSession::launch(cfg, &desktop, spec).await?;
    let mut lines = session.vcon.subscribe();
    let printer = tokio::spawn(async move {
        while let Ok(line) = lines.recv().await {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    });
    let mut input = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = input.next_line().await? {
        if !line.trim().is_empty() {
            session.vcon.send(line.trim()).await?;
        }
    }
    printer.abort();
    session.shutdown().await;
    Ok(())
}

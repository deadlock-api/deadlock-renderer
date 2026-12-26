//! Renders the first kill of a demo with a camera of its own: `custom_camera <demo URL or path>`.
//!
//! Run it inside the `runtime` image (see "Use it in your pipeline" in the README).

use deadlock_renderer::camera::math::{add, as_f32, flat_dir, scale};
use deadlock_renderer::camera::{Frame, Scene, View};
use deadlock_renderer::spec::{Camera, Clip, DemoSource, Role, Shot, Target};
use deadlock_renderer::{Config, Renderer, VideoSpec};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let demo = DemoSource::Location(std::env::args().nth(1).ok_or("usage: custom_camera <demo>")?);
    let mut renderer = Renderer::new(Config::from_env()?);

    // look into the demo first: who is in it, what happens when, where is everyone
    let info = renderer.demo_info(&demo).await?;
    let kill = info.kills.first().ok_or("no kills in this demo")?;
    let victim = kill.victim_slot;

    // a corkscrew: rises around the victim while turning
    let corkscrew = move |scene: &Scene<'_>, frame: &Frame| {
        let body = scene.body(victim, frame.tick)?;
        let seconds = as_f32(frame.seconds.max(0.0));
        let camera = add(add(body, scale(flat_dir(seconds * 90.0), 350.0)), [0.0, 0.0, 50.0 + seconds * 120.0]);
        Ok((camera, View::Point(body)))
    };

    let video = VideoSpec {
        shots: vec![
            Shot::new(Camera::custom(corkscrew)).lasting(3.0),
            // glide into a built-in camera
            Shot::new(Camera::chase(Target::Role(Role::Killer))).gliding(1.0),
        ],
        ..VideoSpec::new(demo, Clip::kill(0, 3.0, 2.0))
    };
    let result = renderer.render(&video, "custom-camera").await;
    renderer.shutdown().await;
    let video = result?;
    eprintln!("{} shows ticks {}..{}", video.path.display(), video.start_tick, video.end_tick);
    Ok(())
}

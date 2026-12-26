//! Prints how many position samples each player has and where they are at tick 38000.
fn main() {
    let Some(path) = std::env::args().nth(1) else { return };
    match deadlock_demo_info::parse_demo_info(std::path::Path::new(&path)) {
        Ok(info) => {
            for t in &info.tracks {
                eprintln!(
                    "slot {} samples {} deaths {} first {:?} at 38000: {:?}",
                    t.slot,
                    t.samples.len(),
                    t.deaths.len(),
                    t.deaths.first(),
                    t.position_at(38_000.0)
                );
            }
        }
        Err(e) => eprintln!("{e}"),
    }
}

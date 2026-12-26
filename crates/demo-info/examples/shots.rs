//! Prints the demo tick and shooter entity of every `GE_FireBullets` event in a tick range
//! (for checking audio sync against real gunshots): `shots <demo> <from_tick> <to_tick>`.
use std::fs::File;
use std::io::{BufReader, Write};

use haste::demofile::DemoFile;
use haste::parser::{Context, Parser, Visitor};
use haste::valveprotos::deadlock::CMsgFireBullets;
use prost::Message;

const GE_FIRE_BULLETS: u32 = 450;

struct Shots {
    from: i32,
    to: i32,
}

impl Visitor for Shots {
    type Error = core::convert::Infallible;

    fn should_track_entity(&self, _: u64) -> bool {
        false
    }

    fn on_packet(&mut self, ctx: &Context, packet_type: u32, data: &[u8]) -> Result<(), Self::Error> {
        if packet_type == GE_FIRE_BULLETS
            && (self.from..=self.to).contains(&ctx.tick())
            && let Ok(msg) = CMsgFireBullets::decode(data)
        {
            let _ = writeln!(std::io::stdout().lock(), "{} {}", ctx.tick(), msg.shooter_entity());
        }
        Ok(())
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (Some(path), Some(from), Some(to)) = (args.get(1), args.get(2).and_then(|v| v.parse().ok()), args.get(3).and_then(|v| v.parse().ok())) else {
        return;
    };
    let Ok(file) = File::open(path) else { return };
    let Ok(demo) = DemoFile::start_reading(BufReader::new(file)) else { return };
    if let Ok(mut parser) = Parser::from_stream_with_visitor(demo, Shots { from, to }) {
        let _ = parser.run_to_end();
    }
}

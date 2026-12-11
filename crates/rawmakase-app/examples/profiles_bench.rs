//! Times the parts of listing a photo's camera profiles. Not for merging.
use rawmakase_app::camera_profiles::{film_looks, open};
use std::time::Instant;
fn main() {
    let path = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    let lenses = rawmakase_app::libraries::Libraries::default().lenses;
    let m = rawmakase_app::photo::open_source(&path, &lenses, rawmakase_cancel::Cancel::NEVER)
        .unwrap()
        .metadata()
        .clone();
    let n = 50;
    let lib = rawmakase_app::libraries::Libraries::default().profiles;
    macro_rules! t {
        ($name:expr, $e:expr) => {{
            let t = Instant::now();
            for _ in 0..n {
                std::hint::black_box($e);
            }
            println!(
                "{:12} {:.3} ms",
                $name,
                t.elapsed().as_secs_f64() * 1e3 / n as f64
            );
        }};
    }
    t!("installed", lib.installed(&m));
    t!("standard", open::standard(&m));
    t!("color", open::color(&m));
    t!("film looks", film_looks::listed_over_embedded(&m));
}

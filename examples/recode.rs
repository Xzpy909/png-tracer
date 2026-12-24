//! Re-encodes PNG files at every effort and prints sizes and speeds.
//!
//! cargo run --release --example recode -- [--write DIR] FILE...

use png_tracer::{Decoder, Effort, Encoder};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Shortest of several runs, within reason.
fn time<T>(mut f: impl FnMut() -> T) -> (T, Duration) {
    let begin = Instant::now();
    let mut result = f();
    let mut best = begin.elapsed();
    while begin.elapsed() < Duration::from_millis(300) {
        let start = Instant::now();
        result = f();
        best = best.min(start.elapsed());
    }
    (result, best)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1).peekable();
    let write = args.next_if(|a| a == "--write").and_then(|_| args.next()).map(PathBuf::from);
    for path in args.map(PathBuf::from) {
        let file = std::fs::read(&path)?;
        let (image, decoding) = time(|| Decoder::new(&file).decode());
        let image = image?;
        let speed = |t: Duration| image.data.len() as f64 / 1e6 / t.as_secs_f64();
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        println!("{name}: {} bytes, decoded at {:.0} MB/s", file.len(), speed(decoding));
        for (label, effort, optimize) in [
            ("fast", Effort::Fast, false),
            ("balanced", Effort::Balanced, false),
            ("best", Effort::Best, true),
        ] {
            let encoder = Encoder::new(image.info.clone()).effort(effort).optimize_format(optimize);
            let (out, t) = time(|| encoder.encode(&image.data));
            let out = out?;
            let (again, back) = time(|| Decoder::new(&out).decode());
            assert_eq!(again?.to_rgba16(), image.to_rgba16(), "pixels changed");
            println!(
                "  {label:8} {:>9} bytes, encoded at {:>6.1} MB/s, decoded at {:>5.0} MB/s",
                out.len(),
                speed(t),
                speed(back)
            );
            if let Some(dir) = &write {
                std::fs::write(dir.join(format!("{name}.{label}.png")), out)?;
            }
        }
    }
    Ok(())
}

//! Compares decoded PngSuite images with what libpng makes of them.
//!
//! The images are not part of the repository. `tests/fetch-pngsuite.sh`
//! downloads them; without them this test does nothing.

mod common;

use png_tracer::{Decoder, Effort, Encoder};
use std::path::Path;

/// Name, width, height and CRC-32 of the pixels as big-endian 16-bit RGBA, or
/// "error". Written by a program that uses libpng.
const EXPECTED: &str = include_str!("pngsuite.txt");

#[test]
fn pngsuite() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pngsuite");
    if !dir.exists() {
        eprintln!("skipped: run tests/fetch-pngsuite.sh first");
        return;
    }
    for line in EXPECTED.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let file = std::fs::read(dir.join(fields[0])).unwrap();
        let result = Decoder::new(&file).decode();
        if fields[1] == "error" {
            assert!(result.is_err(), "{line}");
            continue;
        }
        let image = result.unwrap_or_else(|e| panic!("{line}: {e}"));
        let size = (image.info.width.to_string(), image.info.height.to_string());
        assert_eq!((size.0.as_str(), size.1.as_str()), (fields[1], fields[2]), "{line}");
        assert_eq!(format!("{:08x}", common::crc(&image.to_rgba16())), fields[3], "{line}");

        // Encoding again must keep pixels and metadata.
        for optimize in [false, true] {
            let again = Encoder::new(image.info.clone())
                .effort(if optimize { Effort::Best } else { Effort::Balanced })
                .optimize_format(optimize)
                .encode(&image.data)
                .unwrap_or_else(|e| panic!("{line}: {e}"));
            let again = Decoder::new(&again).decode().unwrap();
            assert_eq!(again.to_rgba16(), image.to_rgba16(), "{line}");
            let (mut a, mut b) = (again.info.metadata.clone(), image.info.metadata.clone());
            for m in [&mut a, &mut b] {
                m.other.sort_by_key(|c| c.position);
                if optimize {
                    // These follow the format, which may be another now.
                    m.background = None;
                    m.significant_bits.clear();
                }
            }
            assert_eq!(a, b, "{line}");
            if !optimize {
                assert_eq!(again.data, image.data, "{line}");
            }
        }
    }
}

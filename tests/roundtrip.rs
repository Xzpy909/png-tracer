//! What the encoder writes, the decoder must read back.

mod common;

use common::{formats, picture, Noise};
use png_tracer::deflate::{deflate, inflate, zlib_compress, zlib_decompress, InflateError};
use png_tracer::*;

const EFFORTS: [Effort; 4] = [Effort::Store, Effort::Fast, Effort::Balanced, Effort::Best];

#[test]
fn every_format_and_size() {
    for (color_type, depth) in formats() {
        for (width, height) in [(1, 1), (1, 9), (9, 1), (3, 2), (5, 5), (8, 8), (33, 17), (100, 70)]
        {
            let (mut info, data) = picture(width, height, color_type, depth);
            for interlaced in [false, true] {
                info.interlaced = interlaced;
                for effort in EFFORTS {
                    let file = Encoder::new(info.clone()).effort(effort).encode(&data).unwrap();
                    let image = decode(&file).unwrap();
                    assert_eq!(image.info, info);
                    assert_eq!(image.data, data);
                    assert_eq!(Decoder::new(&file).read_info().unwrap(), info);
                }
            }
        }
    }
}

#[test]
fn every_filter() {
    for (color_type, depth) in formats() {
        let (info, data) = picture(41, 13, color_type, depth);
        for filter in
            [RowFilter::None, RowFilter::Sub, RowFilter::Up, RowFilter::Average, RowFilter::Paeth]
        {
            let encoder = Encoder::new(info.clone()).filtering(Filtering::Fixed(filter));
            assert_eq!(decode(&encoder.encode(&data).unwrap()).unwrap().data, data);
        }
        let encoder = Encoder::new(info.clone()).filtering(Filtering::Adaptive);
        assert_eq!(decode(&encoder.encode(&data).unwrap()).unwrap().data, data);
    }
}

/// Byte sequences that stress different parts of the compressor.
fn sequences() -> Vec<Vec<u8>> {
    let mut noise = Noise(7);
    let mut all = vec![vec![], vec![0], vec![1, 2], vec![9; 3], vec![0; 400_000]];
    all.push((0..200_000).map(|_| noise.next() as u8).collect());
    all.push((0..200_000).map(|_| noise.next() as u8 & 3).collect());
    // Repeats at every distance up to and beyond the window.
    for distance in [1, 2, 3, 5, 15, 16, 17, 255, 32767, 32768, 32769] {
        let unit: Vec<u8> = (0..distance).map(|_| noise.next() as u8).collect();
        all.push(unit.iter().cycle().take(distance * 2 + 1000).copied().collect());
    }
    // Changing statistics, over several regions of the best effort.
    let mut mixed = Vec::new();
    while mixed.len() < 2_500_000 {
        let (len, mask) = (noise.below(60_000), noise.next() as u8);
        if noise.below(3) == 0 && !mixed.is_empty() {
            let from = noise.below(mixed.len());
            let end = mixed.len().min(from + len);
            mixed.extend_from_within(from..end);
        } else {
            mixed.extend((0..len).map(|i| (noise.next() as u8 & mask) ^ (i / 256) as u8));
        }
    }
    all.push(mixed);
    all
}

#[test]
fn deflate_restores_everything() {
    for data in sequences() {
        for effort in EFFORTS {
            let mut raw = Vec::new();
            deflate(&data, effort, &mut raw);
            let size = raw.len();
            raw.extend_from_slice(b"what follows is not touched");
            assert_eq!(inflate(&raw, data.len()), Ok((data.clone(), size)));
            // Incompressible data grows by a few bytes per 64 KiB at most.
            assert!(size <= data.len() + 10 + data.len() / 4096, "{effort:?} {}", data.len());

            let stream = zlib_compress(&data, effort);
            assert_eq!(zlib_decompress(&stream, usize::MAX).unwrap(), data);
            if !data.is_empty() {
                let limited = zlib_decompress(&stream, data.len() - 1);
                assert_eq!(limited, Err(InflateError::TooLarge));
            }
        }
    }
}

#[test]
fn threads_do_not_change_the_result() {
    let (info, data) = picture(900, 800, ColorType::Rgba, 8);
    let encoder = Encoder::new(info).effort(Effort::Best).filtering(Filtering::Adaptive);
    let one = encoder.clone().threads(1).encode(&data).unwrap();
    assert!(one == encoder.threads(3).encode(&data).unwrap());
    assert!(decode(&one).unwrap().data == data);
}

/// Encodes with a free choice of format and returns the format chosen.
fn optimized(info: &Info, data: &[u8]) -> (ColorType, u8) {
    let plain = Encoder::new(info.clone()).encode(data).unwrap();
    let expected = decode(&plain).unwrap().to_rgba16();
    let mut chosen = None;
    for effort in EFFORTS {
        let encoder = Encoder::new(info.clone()).effort(effort).optimize_format(true);
        let image = decode(&encoder.encode(data).unwrap()).unwrap();
        assert!(image.to_rgba16() == expected, "colors changed");
        chosen = Some((image.info.color_type, image.info.bit_depth));
    }
    chosen.unwrap()
}

#[test]
fn compact_formats_keep_all_colors() {
    for (color_type, depth) in formats() {
        for (width, height) in [(1, 1), (7, 3), (64, 50)] {
            let (mut info, data) = picture(width, height, color_type, depth);
            optimized(&info, &data);
            // Take a color from the image, so that something is transparent.
            let first = &data[..(color_type.channels() * depth as usize).div_ceil(8)];
            let sample = |i: usize| match depth {
                16 => u16::from_be_bytes([first[2 * i], first[2 * i + 1]]),
                8 => first[i] as u16,
                _ => (first[0] >> (8 - depth)) as u16,
            };
            info.transparency = match color_type {
                ColorType::Gray => Some(Transparency::Gray(sample(0))),
                ColorType::Rgb => Some(Transparency::Rgb([sample(0), sample(1), sample(2)])),
                _ => continue,
            };
            optimized(&info, &data);
        }
    }
}

#[test]
fn compact_formats_are_found() {
    use ColorType::*;
    let rgba = |f: &dyn Fn(usize) -> [u8; 4]| -> Vec<u8> { (0..4096).flat_map(f).collect() };
    let info = Info::new(64, 64, Rgba, 8);
    let mut noise = Noise(3);
    let random: Vec<u8> = (0..4096 * 4).map(|_| noise.next() as u8).collect();
    let r = |i: usize| random[i];

    type Pixel<'a> = &'a dyn Fn(usize) -> [u8; 4];
    let checks: [(Pixel, (ColorType, u8)); 8] = [
        (&|i| if r(i) < 128 { [0, 0, 0, 255] } else { [255; 4] }, (Gray, 1)),
        (&|i| [r(i) / 16 * 17, r(i) / 16 * 17, r(i) / 16 * 17, 255], (Gray, 4)),
        (&|i| [r(i), r(i), r(i), 255], (Gray, 8)),
        (&|i| [r(i), r(i), r(i), r(i + 4096)], (GrayAlpha, 8)),
        (&|i| [r(i), r(i + 4096), r(i + 8192), 255], (Rgb, 8)),
        (&|i| [r(i), r(i + 4096), r(i + 8192), r(i + 12288)], (Rgba, 8)),
        (&|i| [r(i) & 1, 7, 9, r(i) & 2], (Indexed, 2)),
        (&|i| [r(i), 7, r(i) / 2, 255], (Indexed, 8)),
    ];
    for (f, expected) in checks {
        assert_eq!(optimized(&info, &rgba(f)), expected);
    }
    // One transparent color becomes a key.
    let keyed = rgba(&|i| if i == 5 { [1, 2, 3, 0] } else { [r(i), r(i + 4096), 77, 255] });
    assert_eq!(optimized(&info, &keyed), (Rgb, 8));
    // Sixteen bits that hold only eight.
    let wide: Vec<u8> = random[..4096].iter().flat_map(|&v| [v, v]).collect();
    assert_eq!(optimized(&Info::new(64, 64, Gray, 16), &wide), (Gray, 8));
}

fn all_metadata() -> Metadata {
    let long = "A long text with ümlauts. ".repeat(100);
    Metadata {
        cicp: Some(Cicp { primaries: 9, transfer: 16, matrix: 0, full_range: true }),
        icc_profile: Some(IccProfile { name: "Moonforge".into(), data: vec![5; 3000] }),
        srgb: Some(RenderingIntent::Saturation),
        gamma: Some(45455),
        chromaticities: Some(Chromaticities {
            white: [31270, 32900],
            red: [64000, 33000],
            green: [30000, 60000],
            blue: [15000, 6000],
        }),
        mastering_display: Some(MasteringDisplay {
            primaries: [[35400, 14600], [8500, 39850], [6550, 2300]],
            white: [15635, 16450],
            max_luminance: 40_000_000,
            min_luminance: 5,
        }),
        content_light: Some(ContentLight { max_content: 10_000_000, max_frame_average: 2_500_000 }),
        significant_bits: vec![5, 6, 5],
        background: Some(Background::Rgb([1, 2, 3])),
        pixel_size: Some(PixelSize { x: 11811, y: 11811, per_metre: true }),
        modified: Some(Time { year: 2026, month: 2, day: 28, hour: 23, minute: 59, second: 60 }),
        exif: Some(b"MM\0*\0\0\0\x08\0\0".to_vec()),
        text: vec![
            Text::new("Title", "Whiplash"),
            Text::new("Comment", ""),
            Text::new("Comment", "Calypso é ligne\nligne"),
            Text::new("Comment", long.clone()),
            Text::new("Comment", "月と鍛冶屋"),
            Text::new("XML:com.adobe.xmp", "<x/>".repeat(1000)),
            Text {
                keyword: "Title".into(),
                text: format!("ムーンフォージ {long}"),
                language: "ja-JP".into(),
                translated_keyword: "題名".into(),
            },
        ],
        other: vec![
            RawChunk { kind: *b"prVt", data: vec![1], position: ChunkPosition::BeforePalette },
            RawChunk { kind: *b"prVt", data: vec![2, 3], position: ChunkPosition::BeforePixels },
            RawChunk { kind: *b"prVT", data: vec![], position: ChunkPosition::AfterPixels },
        ],
    }
}

#[test]
fn metadata_survives() {
    let mut info = Info::new(1, 1, ColorType::Rgb, 8);
    info.palette = vec![[1, 2, 3], [4, 5, 6]];
    info.metadata = all_metadata();
    for optimize in [false, true] {
        let encoder = Encoder::new(info.clone()).optimize_format(optimize);
        let image = decode(&encoder.encode(&[7, 8, 9]).unwrap()).unwrap();
        assert_eq!(image.info, info);
    }
    let safe: Vec<bool> = info.metadata.other.iter().map(RawChunk::is_safe_to_copy).collect();
    assert_eq!(safe, [true, true, false]);
}

#[test]
fn background_follows_the_format() {
    let mut info = Info::new(4, 1, ColorType::Rgba, 8);
    info.metadata.significant_bits = vec![8; 4];
    let data = [9, 8, 7, 255, 0, 0, 0, 0, 9, 8, 7, 255, 1, 1, 1, 77];
    info.metadata.background = Some(Background::Rgb([200, 100, 50]));
    let encode = |info: &Info, data: &[u8]| {
        let encoder = Encoder::new(info.clone()).effort(Effort::Best).optimize_format(true);
        decode(&encoder.encode(data).unwrap()).unwrap().info
    };
    // Enlarged, as a palette does not pay for four pixels.
    info.height = 5000;
    let found = encode(&info, &data.repeat(5000));
    let Some(Background::Index(i)) = found.metadata.background else { panic!("{found:?}") };
    assert_eq!(found.palette[i as usize], [200, 100, 50]);

    // A gray image with a colored background cannot become gray.
    let mut info = Info::new(2, 1, ColorType::Rgb, 8);
    info.metadata.background = Some(Background::Rgb([255, 0, 0]));
    assert_ne!(encode(&info, &[0, 0, 0, 255, 255, 255]).color_type, ColorType::Gray);
    info.metadata.background = Some(Background::Rgb([255; 3]));
    let found = encode(&info, &[0, 0, 0, 255, 255, 255]);
    assert_eq!((found.color_type, found.bit_depth), (ColorType::Gray, 1));
    assert_eq!(found.metadata.background, Some(Background::Gray(1)));
}

#[test]
fn wrong_input_is_refused() {
    let refused = |info: Info, data: &[u8]| Encoder::new(info).encode(data).unwrap_err();
    let info = |color_type, depth| Info::new(2, 1, color_type, depth);
    assert_eq!(
        refused(info(ColorType::Rgb, 8), &[0; 5]),
        EncodeError::WrongLength { expected: 6, actual: 5 }
    );
    let invalid = |info: Info, data: &[u8]| {
        assert!(matches!(refused(info, data), EncodeError::Invalid(_)));
    };
    invalid(Info::new(0, 1, ColorType::Rgb, 8), &[]);
    invalid(info(ColorType::Rgb, 4), &[0; 3]);
    invalid(info(ColorType::Indexed, 8), &[0; 2]);
    let mut i = info(ColorType::Indexed, 8);
    i.palette = vec![[0; 3]];
    invalid(i, &[0, 1]);
    let mut i = info(ColorType::Gray, 8);
    i.palette = vec![[0; 3]];
    invalid(i, &[0, 1]);
    let mut i = info(ColorType::Gray, 8);
    i.transparency = Some(Transparency::Gray(256));
    invalid(i, &[0, 1]);
    for change in [
        |m: &mut Metadata| m.background = Some(Background::Index(0)),
        |m: &mut Metadata| m.significant_bits = vec![9],
        |m: &mut Metadata| m.text = vec![Text::new("", "x")],
        |m: &mut Metadata| m.text = vec![Text::new(" x", "x")],
        |m: &mut Metadata| m.text = vec![Text::new("鍵", "x")],
        |m: &mut Metadata| m.text = vec![Text::new("x", "a\0b")],
        |m: &mut Metadata| m.exif = Some(vec![1, 2, 3]),
        |m: &mut Metadata| {
            let position = ChunkPosition::AfterPixels;
            m.other = vec![RawChunk { kind: *b"IDAT", data: vec![], position }];
        },
    ] {
        let mut i = info(ColorType::Gray, 8);
        change(&mut i.metadata);
        invalid(i, &[0, 1]);
    }
}

#[test]
fn every_way_to_decode_agrees() {
    for (i, (color_type, depth)) in formats().into_iter().enumerate() {
        // Rows longer and shorter than the parts the decoder works in.
        for (width, height) in [(70_001, 3), (301, 257), (33, 9), (5, 700)] {
            for interlaced in [false, true] {
                let (mut info, data) = picture(width, height, color_type, depth);
                info.interlaced = interlaced;
                if color_type == ColorType::Rgb {
                    info.transparency = Some(Transparency::Rgb([1, 2, 3]));
                }
                let filtering = [Filtering::Fixed(RowFilter::Paeth), Filtering::default()][i % 2];
                let file =
                    Encoder::new(info).effort(Effort::Fast).filtering(filtering).encode(&data);
                let decoder = Decoder::new(file.as_ref().unwrap());
                let image = decoder.decode().unwrap();
                assert!(image.data == data, "{color_type:?} {depth} {width}");
                let rgba = image.to_rgba8();
                assert!(decoder.decode_rgba8().unwrap().data == rgba);
                let wide = image.to_rgba16();
                assert!(rgba
                    .iter()
                    .zip(wide)
                    .all(|(&a, b)| (b as i32 - a as i32 * 257).abs() < 129));
                assert!(image.into_rgba8() == rgba);
            }
        }
    }
}

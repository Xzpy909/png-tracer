//! Damaged and hostile files must give an error or an image, never a panic, a
//! hang or a huge allocation.

mod common;

use common::{formats, picture, Noise};
use png_tracer::deflate::{inflate, InflateError};
use png_tracer::*;

fn crc(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ c >> 1 } else { c >> 1 };
        }
    }
    !c
}

/// Makes the checksums of all chunks right again, to get mutations past them.
fn repair(file: &mut [u8]) {
    let mut at = 8;
    while let Some(head) = file.get(at..at + 8) {
        let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        let Some(end) = at.checked_add(8 + len).filter(|e| e + 4 <= file.len()) else { return };
        let sum = crc(&file[at + 4..end]);
        file[end..end + 4].copy_from_slice(&sum.to_be_bytes());
        at = end + 4;
    }
}

/// A file from chunks.
fn build(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in chunks {
        file.extend_from_slice(&(data.len() as u32).to_be_bytes());
        file.extend_from_slice(*kind);
        file.extend_from_slice(data);
        file.extend_from_slice(&[0; 4]);
    }
    repair(&mut file);
    file
}

fn header(width: u32, height: u32, depth: u8, color: u8) -> Vec<u8> {
    let mut data = width.to_be_bytes().to_vec();
    data.extend_from_slice(&height.to_be_bytes());
    data.extend_from_slice(&[depth, color, 0, 0, 0]);
    data
}

fn try_everything(file: &[u8]) {
    for tolerant in [false, true] {
        let decoder = Decoder::new(file).max_bytes(1 << 22).tolerant(tolerant);
        let _ = decoder.read_info();
        if let Ok(image) = decoder.decode() {
            assert_eq!(image.data.len(), image.info.row_bytes() * image.info.height as usize);
            let _ = image.to_rgba16();
            let rgba = image.to_rgba8();
            match decoder.decode_rgba8() {
                Ok(direct) => assert!(direct.data == rgba && direct.damaged == image.damaged),
                Err(e) => assert!(e == DecodeError::TooLarge && rgba.len() > 1 << 22),
            }
            assert!(image.clone().into_rgba8() == rgba);
            // A strict result must be fit for encoding, metadata aside.
            if !tolerant {
                let mut info = image.info.clone();
                info.metadata = Metadata::default();
                match Encoder::new(info).effort(Effort::Fast).encode(&image.data) {
                    Ok(_)
                    | Err(EncodeError::Invalid("a pixel refers to a missing palette color")) => {}
                    Err(e) => panic!("{e}"),
                }
            }
        }
        if let Ok(frames) = decoder.frames() {
            frames.rendered().take(20).for_each(drop);
        }
    }
}

#[test]
fn mutated_files() {
    // More with FUZZ_ROUNDS=100000 or so.
    let rounds = std::env::var("FUZZ_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(60usize);
    let mut seeds = Vec::new();
    for (i, (color_type, depth)) in formats().into_iter().enumerate() {
        let (mut info, data) = picture(19, 23, color_type, depth);
        info.interlaced = i % 2 == 1;
        info.metadata.text = vec![Text::new("Title", "Whiplash ".repeat(200))];
        info.metadata.icc_profile = Some(IccProfile { name: "x".into(), data: vec![1; 200] });
        info.metadata.gamma = Some(45455);
        let effort = [Effort::Fast, Effort::Best, Effort::Store][i % 3];
        let encoder = Encoder::new(info).effort(effort);
        seeds.push(encoder.encode(&data).unwrap());
        let info = FrameInfo::new(19, 23, (1, 10));
        let frame = Frame { info, data, damaged: false };
        seeds.push(encoder.encode_animation(None, &[frame.clone(), frame], 0).unwrap());
    }
    let mut noise =
        Noise(std::env::var("FUZZ_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(1));
    for round in 0..rounds * seeds.len() {
        let mut file = seeds[round % seeds.len()].clone();
        for _ in 0..1 + noise.below(4) {
            let at = noise.below(file.len());
            match noise.below(6) {
                0 => file[at] = noise.next() as u8,
                1 => file[at] ^= 1 << noise.below(8),
                2 => file.truncate(at.max(1)),
                3 => {
                    let end = file.len().min(at + noise.below(40));
                    file.drain(at..end);
                    file.push(0);
                }
                4 => {
                    let end = file.len().min(at + noise.below(200));
                    let copy = file[at..end].to_vec();
                    let to = noise.below(file.len());
                    file.splice(to..to, copy);
                }
                _ => file[at] = [0, 0xFF, 0x7F, 0x80][noise.below(4)],
            }
        }
        if noise.below(4) != 0 {
            repair(&mut file);
        }
        try_everything(&file);
    }
}

#[test]
fn every_truncation() {
    let (info, data) = picture(12, 11, ColorType::Rgb, 8);
    let file = Encoder::new(info).encode(&data).unwrap();
    // Without the final IEND chunk the image is still whole.
    let whole = file.len() - 12;
    for len in 0..file.len() {
        let cut = &file[..len];
        try_everything(cut);
        let result = Decoder::new(cut).decode();
        assert_eq!(result.is_ok(), len >= whole, "{len}");
        if len < whole {
            assert!(result.unwrap_err().to_string().contains("early"), "{len}");
        }
    }
}

#[test]
fn tolerance_keeps_the_good_part() {
    let (info, data) = picture(200, 200, ColorType::Rgba, 8);
    let file = Encoder::new(info).encode(&data).unwrap();
    let cut = &file[..file.len() / 2];
    assert!(Decoder::new(cut).decode().is_err());
    let image = Decoder::new(cut).tolerant(true).decode().unwrap();
    assert!(image.damaged);
    let same = image.data.iter().zip(&data).take_while(|(a, b)| a == b).count();
    assert!(same > data.len() / 4, "{same}");
    assert!(image.data[image.data.len() - 800..].iter().all(|&v| v == 0));

    let whole = Decoder::new(&file).tolerant(true).decode().unwrap();
    assert!(!whole.damaged && whole.data == data);

    // A wrong checksum over good data.
    let mut bad = file.clone();
    let at = bad.len() - 13;
    bad[at] ^= 1;
    assert_eq!(Decoder::new(&bad).decode(), Err(DecodeError::BadCrc(*b"IDAT")));
    let image = Decoder::new(&bad).tolerant(true).decode().unwrap();
    assert!(image.damaged && image.data == data);
}

#[test]
fn size_limits() {
    let (info, data) = picture(100, 100, ColorType::Rgba, 8);
    let file = Encoder::new(info).encode(&data).unwrap();
    assert!(Decoder::new(&file).max_bytes(40_000).decode().is_ok());
    assert_eq!(Decoder::new(&file).max_bytes(39_999).decode(), Err(DecodeError::TooLarge));
    assert_eq!(Decoder::new(&file).max_bytes(39_999).decode_rgba8(), Err(DecodeError::TooLarge));

    // A tiny file that claims to be large, within and beyond the limit.
    let stream = deflate::zlib_compress(&[0; 100], Effort::Balanced);
    for (width, height) in [(16000, 16000), (0x7FFF_FFFF, 0x7FFF_FFFF)] {
        let file = build(&[(b"IHDR", &header(width, height, 8, 6)), (b"IDAT", &stream)]);
        assert!(Decoder::new(&file).decode().is_err());
        assert_eq!(Decoder::new(&file).read_info().unwrap().width, width);
    }
}

#[test]
fn chunk_rules() {
    let gray = header(1, 1, 8, 0);
    let indexed = header(1, 1, 8, 3);
    let pixel = deflate::zlib_compress(&[0, 0], Effort::Balanced);
    let decode = |chunks: &[(&[u8; 4], &[u8])]| png_tracer::decode(&build(chunks));
    let invalid = |chunks: &[(&[u8; 4], &[u8])]| {
        assert!(matches!(decode(chunks), Err(DecodeError::Invalid(_))));
    };

    decode(&[(b"IHDR", &gray), (b"IDAT", &pixel), (b"IEND", &[])]).unwrap();
    invalid(&[(b"gAMA", &[0, 0, 1, 1]), (b"IHDR", &gray), (b"IDAT", &pixel)]);
    invalid(&[(b"IHDR", &gray), (b"IHDR", &gray), (b"IDAT", &pixel)]);
    invalid(&[(b"IHDR", &gray), (b"IEND", &[])]);
    invalid(&[(b"IHDR", &indexed), (b"IDAT", &pixel)]);
    invalid(&[(b"IHDR", &indexed), (b"PLTE", &[1, 2]), (b"IDAT", &pixel)]);
    invalid(&[(b"IHDR", &header(0, 1, 8, 0)), (b"IDAT", &pixel)]);
    invalid(&[(b"IHDR", &header(1, 1, 4, 2)), (b"IDAT", &pixel)]);
    assert_eq!(
        decode(&[(b"IHDR", &gray), (b"ABCD", &[]), (b"IDAT", &pixel)]),
        Err(DecodeError::UnknownCritical(*b"ABCD"))
    );
    assert_eq!(png_tracer::decode(b"GIF89a__"), Err(DecodeError::NotPng));

    // Pixels spread over several chunks, some empty.
    let (a, b) = pixel.split_at(3);
    let split = [(b"IHDR", &gray[..]), (b"IDAT", a), (b"IDAT", &[]), (b"IDAT", b), (b"IEND", &[])];
    assert_eq!(decode(&split).unwrap().data, [0]);
    // An index without a color is opaque black.
    let one = deflate::zlib_compress(&[0, 9], Effort::Balanced);
    let image = decode(&[(b"IHDR", &indexed), (b"PLTE", &[1, 2, 3]), (b"IDAT", &one)]).unwrap();
    assert_eq!(image.to_rgba8(), [0, 0, 0, 255]);
    // Bad optional chunks do not matter.
    let odd: [(&[u8; 4], &[u8]); 9] = [
        (b"IHDR", &gray),
        (b"gAMA", &[1]),
        (b"tRNS", &[1, 2, 3]),
        (b"iCCP", b"name\0\0junk"),
        (b"tEXt", b"no separator"),
        (b"acTL", &[0; 8]),
        (b"fcTL", &[0; 3]),
        (b"bKGD", &[]),
        (b"IDAT", &pixel),
    ];
    assert_eq!(decode(&odd).unwrap().info, Info::new(1, 1, ColorType::Gray, 8));
}

#[test]
fn metadata_cannot_expand_without_limit() {
    // 200 MB of zeros in two chunks of 100 kB each.
    let mut text = b"Comment\0\0".to_vec();
    text.extend(deflate::zlib_compress(&vec![0; 100 << 20], Effort::Fast));
    let mut small = b"Comment\0\0".to_vec();
    small.extend(deflate::zlib_compress(b"fine", Effort::Fast));
    let pixel = deflate::zlib_compress(&[0, 0], Effort::Balanced);
    let file = build(&[
        (b"IHDR", &header(1, 1, 8, 0)),
        (b"zTXt", &text),
        (b"zTXt", &small),
        (b"IDAT", &pixel),
    ]);
    assert_eq!(decode(&file).unwrap().info.metadata.text, [Text::new("Comment", "fine")]);
}

#[test]
fn bad_deflate_streams() {
    use InflateError::*;
    let error = |bytes: &[u8]| inflate(bytes, 1000).unwrap_err();
    assert_eq!(error(&[]), Truncated);
    assert_eq!(error(&[0b111]), Corrupt("unknown block type"));
    assert_eq!(error(&[1, 5, 0, 0, 0]), Corrupt("bad stored block length"));
    assert_eq!(error(&[1, 5, 0, 0xFA, 0xFF, 1]), Truncated);
    // Fixed code: a match before any output.
    assert_eq!(error(&[0b0000_0011, 0b0000_0010, 0, 0, 0]), Corrupt("distance too far back"));
    let mut noise = Noise(5);
    for _ in 0..200_000 {
        // Dynamic blocks full of noise, for the table builder.
        let mut bytes: Vec<u8> = (0..120).map(|_| noise.next() as u8).collect();
        bytes[0] = bytes[0] & !7 | 0b101;
        let _ = inflate(&bytes, 1 << 16);
    }
}

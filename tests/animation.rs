//! Animations: storage, timing and drawing.

use png_tracer::*;
use std::time::Duration;

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const CLEAR: [u8; 4] = [0; 4];

fn frame(x: u32, y: u32, width: u32, height: u32, color: [u8; 4]) -> Frame {
    let mut info = FrameInfo::new(width, height, (1, 20));
    (info.x, info.y) = (x, y);
    Frame { info, data: color.repeat((width * height) as usize), damaged: false }
}

fn render(file: &[u8]) -> Vec<Vec<[u8; 4]>> {
    let frames = Decoder::new(file).frames().unwrap().rendered();
    frames.map(|f| f.unwrap().rgba.as_chunks().0.to_vec()).collect()
}

#[test]
fn stored_frames_survive() {
    let mut frames =
        vec![frame(0, 0, 3, 2, RED), frame(1, 1, 2, 1, BLUE), frame(2, 0, 1, 2, [1, 2, 3, 100])];
    frames[1].info.dispose = DisposeOp::Previous;
    frames[2].info.blend = BlendOp::Over;
    frames[2].info.delay = (7, 0);
    let still = BLUE.repeat(6);
    for still in [None, Some(&still[..])] {
        for interlaced in [false, true] {
            let mut info = Info::new(3, 2, ColorType::Rgba, 8);
            info.interlaced = interlaced;
            let file = Encoder::new(info).encode_animation(still, &frames, 5).unwrap();
            let decoded = Decoder::new(&file).frames().unwrap();
            assert_eq!(decoded.info().animation, Some(AnimationInfo { frames: 3, plays: 5 }));
            assert_eq!(decoded.collect::<Result<Vec<_>, _>>().unwrap(), frames);
            // What programs without animation see.
            assert_eq!(decode(&file).unwrap().data, still.unwrap_or(&frames[0].data));
        }
    }
    assert_eq!(frames[0].info.duration(), Duration::from_millis(50));
    assert_eq!(frames[2].info.duration(), Duration::from_millis(70));
}

#[test]
fn disposal_and_blending() {
    let mut frames = vec![
        frame(0, 0, 3, 1, RED),
        frame(1, 0, 1, 1, BLUE),
        frame(2, 0, 1, 1, BLUE),
        frame(0, 0, 1, 1, CLEAR),
        frame(1, 0, 1, 1, CLEAR),
        frame(2, 0, 1, 1, [0, 0, 255, 51]),
    ];
    frames[1].info.dispose = DisposeOp::Previous;
    frames[2].info.dispose = DisposeOp::Background;
    frames[3].info.blend = BlendOp::Over;
    frames[4].info.blend = BlendOp::Source;
    frames[5].info.blend = BlendOp::Over;
    let encoder = Encoder::new(Info::new(3, 1, ColorType::Rgba, 8));
    let file = encoder.encode_animation(None, &frames, 0).unwrap();
    let expected = [
        [RED, RED, RED],
        [RED, BLUE, RED],
        [RED, RED, BLUE],
        [RED, RED, CLEAR],
        [RED, CLEAR, CLEAR],
        [RED, CLEAR, [0, 0, 255, 51]],
    ];
    assert_eq!(render(&file), expected);

    // Half-transparent over opaque. The first frame's "previous" means "background".
    let mut frames = vec![frame(0, 0, 1, 1, RED), frame(0, 0, 1, 1, [0, 0, 255, 51])];
    frames[1].info.blend = BlendOp::Over;
    let encoder = Encoder::new(Info::new(1, 1, ColorType::Rgba, 8));
    let file = encoder.encode_animation(None, &frames, 0).unwrap();
    assert_eq!(render(&file)[1], [[204, 0, 51, 255]]);
    frames[0].info.dispose = DisposeOp::Previous;
    let file = encoder.encode_animation(None, &frames, 0).unwrap();
    assert_eq!(render(&file)[1], [[0, 0, 255, 51]]);
}

#[test]
fn a_still_image_is_one_frame() {
    let file = encode_rgba8(1, 1, &RED).unwrap();
    assert_eq!(render(&file), [[RED]]);
}

#[test]
fn a_broken_animation_gives_the_frames_before_the_error() {
    let frames = [RED, BLUE, RED].map(|c| frame(0, 0, 1, 1, c));
    let encoder = Encoder::new(Info::new(1, 1, ColorType::Rgba, 8));
    let file = encoder.encode_animation(None, &frames, 0).unwrap();
    let last = file.windows(4).rposition(|w| w == b"fcTL").unwrap();

    // The file ends before the last frame.
    let mut frames = Decoder::new(&file[..last - 4]).frames().unwrap();
    assert!(frames.next().unwrap().is_ok() && frames.next().unwrap().is_ok());
    assert_eq!(frames.next(), Some(Err(DecodeError::Truncated)));
    assert_eq!(frames.next(), None);

    // The last frame's description is damaged, so that it is missing.
    let mut bad = file.clone();
    bad[last + 10] ^= 1;
    let results: Vec<bool> = Decoder::new(&bad).frames().unwrap().map(|f| f.is_ok()).collect();
    assert_eq!(results, [true, true, false]);
    assert_eq!(decode(&bad).unwrap().data, RED);
}

#[test]
fn wrong_frames_are_refused() {
    let encoder = Encoder::new(Info::new(2, 2, ColorType::Rgba, 8));
    let refused = |still, frames: &[Frame]| {
        encoder.encode_animation(still, frames, 0).unwrap_err();
    };
    refused(None, &[]);
    refused(None, &[frame(0, 0, 1, 2, RED)]);
    refused(None, &[frame(0, 0, 2, 2, RED), frame(1, 1, 2, 1, RED)]);
    refused(Some(&[0; 3]), &[frame(0, 0, 2, 2, RED)]);
    let mut short = frame(0, 0, 2, 2, RED);
    short.data.pop();
    refused(None, &[short]);
}

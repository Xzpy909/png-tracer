//! Animated PNG: frames and how they combine. PNG clause 11.3.6 and annex on APNG.

use crate::image::rgba_len;
use crate::info::Info;
use crate::interlace::Pass;
use crate::{DecodeError, Decoder};
use std::time::Duration;

/// What happens to a frame's area after the frame was shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum DisposeOp {
    /// It stays.
    #[default]
    None = 0,
    /// It becomes transparent.
    Background = 1,
    /// It returns to what it was before the frame.
    Previous = 2,
}

/// How a frame is put on the canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum BlendOp {
    /// It replaces its area, transparency included.
    #[default]
    Source = 0,
    /// It is drawn over its area.
    Over = 1,
}

/// Place and timing of a frame (the fcTL chunk).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Column of the frame's left edge.
    pub x: u32,
    /// Row of the frame's top edge.
    pub y: u32,
    /// Time to show the frame in seconds, as numerator and denominator.
    /// A denominator of 0 stands for 100.
    pub delay: (u16, u16),
    /// What to do after showing the frame.
    pub dispose: DisposeOp,
    /// How to draw the frame.
    pub blend: BlendOp,
}

impl FrameInfo {
    /// A frame at the top left that replaces what is there, shown for `delay` seconds
    /// (numerator and denominator).
    pub fn new(width: u32, height: u32, delay: (u16, u16)) -> Self {
        FrameInfo {
            width,
            height,
            x: 0,
            y: 0,
            delay,
            dispose: DisposeOp::None,
            blend: BlendOp::Source,
        }
    }

    /// Time to show the frame.
    pub fn duration(&self) -> Duration {
        let (num, den) = self.delay;
        let den = if den == 0 { 100 } else { den };
        Duration::from_nanos(num as u64 * 1_000_000_000 / den as u64)
    }
}

/// A frame as stored: often only the part that changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Place and timing.
    pub info: FrameInfo,
    /// Pixels in the format of the whole image, laid out as in [`Image::data`](crate::Image).
    pub data: Vec<u8>,
    /// See [`Image::damaged`](crate::Image::damaged).
    pub damaged: bool,
}

type StoredFrame<'a> = (FrameInfo, Vec<&'a [u8]>);

/// The stored frames of an animation, decoded one at a time.
///
/// If a file has something wrong with its animation, the frames before that
/// point come first and then the error. Use [`Frames::rendered`] for pictures
/// that are ready to show.
#[derive(Debug)]
pub struct Frames<'a> {
    decoder: Decoder<'a>,
    info: Info,
    frames: std::vec::IntoIter<StoredFrame<'a>>,
    error: Option<DecodeError>,
}

impl<'a> Frames<'a> {
    pub(crate) fn new(
        decoder: Decoder<'a>,
        info: Info,
        frames: Vec<StoredFrame<'a>>,
        error: Option<DecodeError>,
    ) -> Self {
        Frames { decoder, info, frames: frames.into_iter(), error }
    }

    /// The image the frames belong to.
    pub fn info(&self) -> &Info {
        &self.info
    }

    /// Drops the frames to come, which build on one that is bad.
    fn stop(&mut self) {
        self.frames = Vec::new().into_iter();
        self.error = None;
    }

    /// Turns the frames into complete pictures.
    pub fn rendered(self) -> RenderedFrames<'a> {
        RenderedFrames { frames: self, canvas: None }
    }
}

impl Iterator for Frames<'_> {
    type Item = Result<Frame, DecodeError>;

    fn next(&mut self) -> Option<Self::Item> {
        let Some((info, parts)) = self.frames.next() else {
            return self.error.take().map(Err);
        };
        let frame = self.decoder.frame(&self.info, info, &parts);
        if frame.is_err() {
            self.stop();
        }
        Some(frame)
    }
}

/// A complete picture of an animation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedFrame {
    /// Pixels of the whole image: red, green, blue, alpha, 8 bits each.
    pub rgba: Vec<u8>,
    /// Time to show it.
    pub duration: Duration,
}

/// The frames of an animation as complete pictures, made one at a time.
#[derive(Debug)]
pub struct RenderedFrames<'a> {
    frames: Frames<'a>,
    canvas: Option<Canvas>,
}

impl RenderedFrames<'_> {
    /// The image the frames belong to.
    pub fn info(&self) -> &Info {
        &self.frames.info
    }
}

impl Iterator for RenderedFrames<'_> {
    type Item = Result<RenderedFrame, DecodeError>;

    fn next(&mut self) -> Option<Self::Item> {
        let frames = &mut self.frames;
        let Some((frame, parts)) = frames.frames.next() else {
            return frames.error.take().map(Err);
        };
        let result = match &mut self.canvas {
            Some(canvas) => Ok(canvas),
            // Four bytes per pixel can be more than the image itself takes.
            None => frames
                .decoder
                .checked_size(rgba_len(frames.info.width, 1), frames.info.height)
                .map(|size| self.canvas.insert(Canvas::new(frames.info.width, size))),
        };
        let result = result.and_then(|canvas| {
            canvas.begin(frame);
            frames.decoder.draw(&frames.info, &frame, &parts, canvas)?;
            Ok(RenderedFrame { rgba: canvas.rgba.clone(), duration: frame.duration() })
        });
        if result.is_err() {
            frames.stop();
        }
        Some(result)
    }
}

/// The picture an animation is drawn on.
#[derive(Clone, Debug)]
pub(crate) struct Canvas {
    width: usize,
    rgba: Vec<u8>,
    /// The last frame, and what it covered if that must come back.
    last: Option<(FrameInfo, Vec<u8>)>,
}

impl Canvas {
    fn new(width: u32, size: usize) -> Self {
        Canvas { width: width as usize, rgba: vec![0; size], last: None }
    }

    /// The rows of the canvas inside a frame.
    fn area(&mut self, f: &FrameInfo) -> impl Iterator<Item = &mut [u8]> {
        let (x, w) = (f.x as usize * 4, f.width as usize * 4);
        self.rgba
            .chunks_exact_mut(self.width * 4)
            .skip(f.y as usize)
            .take(f.height as usize)
            .map(move |row| &mut row[x..x + w])
    }

    /// Disposes of the last frame and gets ready for the next.
    fn begin(&mut self, mut info: FrameInfo) {
        let first = self.last.is_none();
        if let Some((last, covered)) = self.last.take() {
            let row_bytes = last.width as usize * 4;
            match last.dispose {
                DisposeOp::None => {}
                DisposeOp::Background => self.area(&last).for_each(|row| row.fill(0)),
                DisposeOp::Previous => {
                    let rows = covered.chunks_exact(row_bytes);
                    self.area(&last).zip(rows).for_each(|(to, from)| to.copy_from_slice(from));
                }
            }
        }
        if first && info.dispose == DisposeOp::Previous {
            info.dispose = DisposeOp::Background;
        }
        let mut covered = Vec::new();
        if info.dispose == DisposeOp::Previous {
            self.area(&info).for_each(|row| covered.extend_from_slice(row));
        }
        self.last = Some((info, covered));
    }

    /// Draws row `y` of a pass of a frame.
    pub fn draw(&mut self, frame: &FrameInfo, pass: &Pass, y: usize, pixels: &[[u8; 4]]) {
        let start = (frame.y as usize + pass.row(y)) * self.width + frame.x as usize;
        let row = &mut self.rgba.as_chunks_mut::<4>().0[start..][..frame.width as usize];
        let (first, distance) = pass.columns();
        match frame.blend {
            BlendOp::Source if distance == 1 => row.copy_from_slice(pixels),
            BlendOp::Source => {
                for (to, from) in row[first..].iter_mut().step_by(distance).zip(pixels) {
                    *to = *from;
                }
            }
            BlendOp::Over => {
                for (to, from) in row[first..].iter_mut().step_by(distance).zip(pixels) {
                    over(to, from);
                }
            }
        }
    }
}

/// Draws a pixel over another, neither premultiplied. PNG clause 13.16.
fn over(to: &mut [u8; 4], from: &[u8; 4]) {
    match from[3] {
        255 => *to = *from,
        0 => {}
        alpha => {
            let u = alpha as u32 * 255;
            let v = (255 - alpha as u32) * to[3] as u32;
            let sum = u + v;
            for i in 0..3 {
                to[i] = ((from[i] as u32 * u + to[i] as u32 * v) / sum) as u8;
            }
            to[3] = (sum / 255) as u8;
        }
    }
}

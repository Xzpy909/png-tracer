//! A PNG and APNG decoder and encoder with no dependencies.
//!
//! ```
//! let pixels = [255, 0, 0, 255, 0, 0, 255, 128]; // two RGBA pixels
//! let file = png_tracer::encode_rgba8(2, 1, &pixels)?;
//!
//! let image = png_tracer::decode(&file)?;
//! assert_eq!((image.info.width, image.info.height), (2, 1));
//! assert_eq!(image.into_rgba8(), pixels);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [`Decoder`] and [`Encoder`] offer the details: limits, damaged files, effort,
//! metadata and animations. [`deflate`] holds the compression PNG is built on.
//!
//! Pixels are never color managed. What a file says about its color space is in
//! [`Metadata`] for the caller to apply.

mod animation;
mod checksum;
mod chunk;
mod decoder;
pub mod deflate;
mod encoder;
mod error;
mod filter;
mod image;
mod info;
mod interlace;
mod metadata;
mod parallel;
mod pixels;
mod reduce;
#[cfg(target_arch = "x86_64")]
mod x86;

pub use animation::{BlendOp, DisposeOp, Frame, FrameInfo, Frames, RenderedFrame, RenderedFrames};
pub use decoder::Decoder;
pub use deflate::Effort;
pub use encoder::{encode_rgb8, encode_rgba8, Encoder, Filtering};
pub use error::{DecodeError, EncodeError};
pub use filter::RowFilter;
pub use image::{Image, Rgba8Image};
pub use info::*;

/// Decodes a PNG with default settings. For an animation, see [`Decoder::frames`].
pub fn decode(file: &[u8]) -> Result<Image, DecodeError> {
    Decoder::new(file).decode()
}

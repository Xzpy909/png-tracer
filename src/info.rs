//! What a PNG says about its pixels.

/// How pixels store color.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ColorType {
    /// One gray sample.
    Gray = 0,
    /// Red, green, blue.
    Rgb = 2,
    /// An index into the palette.
    Indexed = 3,
    /// Gray, alpha.
    GrayAlpha = 4,
    /// Red, green, blue, alpha.
    Rgba = 6,
}

impl ColorType {
    /// Samples per pixel.
    pub const fn channels(self) -> usize {
        match self {
            ColorType::Gray | ColorType::Indexed => 1,
            ColorType::GrayAlpha => 2,
            ColorType::Rgb => 3,
            ColorType::Rgba => 4,
        }
    }

    pub(crate) fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            0 => ColorType::Gray,
            2 => ColorType::Rgb,
            3 => ColorType::Indexed,
            4 => ColorType::GrayAlpha,
            6 => ColorType::Rgba,
            _ => return None,
        })
    }

    /// Whether PNG allows samples of `depth` bits with this color type.
    pub const fn allows_depth(self, depth: u8) -> bool {
        match self {
            ColorType::Gray => matches!(depth, 1 | 2 | 4 | 8 | 16),
            ColorType::Indexed => matches!(depth, 1 | 2 | 4 | 8),
            _ => matches!(depth, 8 | 16),
        }
    }
}

/// Transparency stored apart from the pixels (the tRNS chunk).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transparency {
    /// Pixels of this gray level are transparent. In the image's bit depth.
    Gray(u16),
    /// Pixels of this color are transparent. In the image's bit depth.
    Rgb([u16; 3]),
    /// Alpha of the first palette entries; the others are opaque.
    Palette(Vec<u8>),
}

/// Everything about an image except its pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// How pixels store color.
    pub color_type: ColorType,
    /// Bits per sample: 1, 2, 4, 8 or 16.
    pub bit_depth: u8,
    /// Whether the file stores the image in seven passes of growing detail.
    /// Decoded pixels are always in their normal order.
    pub interlaced: bool,
    /// Colors of an indexed image; a suggestion for other color images.
    pub palette: Vec<[u8; 3]>,
    /// Transparency stored apart from the pixels.
    pub transparency: Option<Transparency>,
    /// Set if the file is an animation.
    pub animation: Option<AnimationInfo>,
    /// Color space, text and other optional information.
    pub metadata: Metadata,
}

/// Length and looping of an animation (the acTL chunk).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnimationInfo {
    /// Number of frames.
    pub frames: u32,
    /// How often to play the animation; 0 means forever.
    pub plays: u32,
}

impl Info {
    /// Describes an image with no palette, transparency or metadata.
    pub fn new(width: u32, height: u32, color_type: ColorType, bit_depth: u8) -> Self {
        Info {
            width,
            height,
            color_type,
            bit_depth,
            interlaced: false,
            palette: Vec::new(),
            transparency: None,
            animation: None,
            metadata: Metadata::default(),
        }
    }

    /// Bits per pixel.
    pub fn bits_per_pixel(&self) -> usize {
        self.color_type.channels() * self.bit_depth as usize
    }

    /// Bytes per row of pixels. Rows start at a byte boundary.
    pub fn row_bytes(&self) -> usize {
        row_bytes(self.width, self.bits_per_pixel())
    }

    /// Whether any pixel can be other than opaque.
    pub fn has_transparency(&self) -> bool {
        matches!(self.color_type, ColorType::GrayAlpha | ColorType::Rgba)
            || self.transparency.is_some()
    }
}

/// Saturates where it does not fit a `usize`; such an image exceeds any limit.
pub(crate) fn row_bytes(width: u32, bits_per_pixel: usize) -> usize {
    usize::try_from((width as u64 * bits_per_pixel as u64).div_ceil(8)).unwrap_or(usize::MAX)
}

/// Optional information about an image. It does not affect decoded pixels:
/// no gamma or color space is applied to them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    /// Color space by its video code points (cICP). Takes precedence over the
    /// color information below it.
    pub cicp: Option<Cicp>,
    /// ICC profile (iCCP).
    pub icc_profile: Option<IccProfile>,
    /// The image is in the sRGB color space (sRGB).
    pub srgb: Option<RenderingIntent>,
    /// Image gamma times 100000 (gAMA); 45455 means 1/2.2.
    pub gamma: Option<u32>,
    /// Primaries and white point (cHRM).
    pub chromaticities: Option<Chromaticities>,
    /// The display the content was mastered on (mDCV).
    pub mastering_display: Option<MasteringDisplay>,
    /// Brightness of HDR content (cLLI).
    pub content_light: Option<ContentLight>,
    /// Bits per channel that carry information (sBIT); empty if not stated.
    pub significant_bits: Vec<u8>,
    /// Color to show the image against (bKGD).
    pub background: Option<Background>,
    /// Pixel density or aspect ratio (pHYs).
    pub pixel_size: Option<PixelSize>,
    /// When the image was last changed, in UTC (tIME).
    pub modified: Option<Time>,
    /// An Exif block, starting with its byte order mark (eXIf).
    pub exif: Option<Vec<u8>>,
    /// Text entries in file order (tEXt, zTXt and iTXt).
    pub text: Vec<Text>,
    /// Ancillary chunks without a field of their own, in file order.
    pub other: Vec<RawChunk>,
}

/// Color space code points of ITU-T H.273.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cicp {
    /// Color primaries.
    pub primaries: u8,
    /// Transfer function.
    pub transfer: u8,
    /// Matrix coefficients; always 0 in valid files, as PNG stores RGB.
    pub matrix: u8,
    /// Whether samples use their full range.
    pub full_range: bool,
}

/// An embedded ICC profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IccProfile {
    /// Name of the profile, 1 to 79 Latin-1 characters.
    pub name: String,
    /// The profile itself, not compressed.
    pub data: Vec<u8>,
}

/// ICC rendering intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum RenderingIntent {
    Perceptual = 0,
    RelativeColorimetric = 1,
    Saturation = 2,
    AbsoluteColorimetric = 3,
}

/// CIE 1931 x and y of the white point and primaries, times 100000.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Chromaticities {
    pub white: [u32; 2],
    pub red: [u32; 2],
    pub green: [u32; 2],
    pub blue: [u32; 2],
}

/// Color volume of the mastering display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MasteringDisplay {
    /// x and y of the red, green and blue primaries, in units of 0.00002.
    pub primaries: [[u16; 2]; 3],
    /// x and y of the white point, in units of 0.00002.
    pub white: [u16; 2],
    /// Highest luminance in units of 0.0001 cd/m².
    pub max_luminance: u32,
    /// Lowest luminance in units of 0.0001 cd/m².
    pub min_luminance: u32,
}

/// Light levels in units of 0.0001 cd/m²; 0 means unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentLight {
    /// Level of the brightest pixel.
    pub max_content: u32,
    /// Highest average level of a frame.
    pub max_frame_average: u32,
}

/// A background color, in the image's bit depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Background {
    /// For gray images.
    Gray(u16),
    /// For color images.
    Rgb([u16; 3]),
    /// For indexed images: a palette index.
    Index(u8),
}

/// Pixels per unit of length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelSize {
    /// Pixels per unit horizontally.
    pub x: u32,
    /// Pixels per unit vertically.
    pub y: u32,
    /// The unit is the metre. Otherwise only the ratio has a meaning.
    pub per_metre: bool,
}

/// A date and time in UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Time {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    /// Up to 60, for leap seconds.
    pub second: u8,
}

/// A text entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Text {
    /// What the text is, such as `Title` or `Software`; 1 to 79 Latin-1 characters.
    pub keyword: String,
    /// The text.
    pub text: String,
    /// Language tag such as `en-GB`, or empty.
    pub language: String,
    /// The keyword in that language, or empty.
    pub translated_keyword: String,
}

impl Text {
    /// An entry with no language.
    pub fn new(keyword: impl Into<String>, text: impl Into<String>) -> Self {
        Text { keyword: keyword.into(), text: text.into(), ..Self::default() }
    }
}

/// An ancillary chunk kept as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawChunk {
    /// The four letters of its type.
    pub kind: [u8; 4],
    /// Its contents.
    pub data: Vec<u8>,
    /// Where it stands in the file.
    pub position: ChunkPosition,
}

impl RawChunk {
    /// Whether the chunk stays valid when the pixels change. After editing an
    /// image, drop the other ones: `metadata.other.retain(RawChunk::is_safe_to_copy)`.
    pub fn is_safe_to_copy(&self) -> bool {
        self.kind[3] & 0x20 != 0
    }
}

/// The place of an ancillary chunk among the critical ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChunkPosition {
    /// Before the palette.
    BeforePalette,
    /// After the palette and before the pixels.
    BeforePixels,
    /// After the pixels.
    AfterPixels,
}

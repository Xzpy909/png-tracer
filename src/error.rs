use crate::deflate::InflateError;
use std::fmt;

/// Why a PNG could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeError {
    /// The data does not start with the PNG signature.
    NotPng,
    /// The file ends too early.
    Truncated,
    /// A chunk the image depends on does not match its checksum.
    BadCrc([u8; 4]),
    /// The file breaks the format's rules.
    Invalid(&'static str),
    /// The file has a critical chunk of a kind this decoder does not know.
    UnknownCritical([u8; 4]),
    /// The compressed pixels could not be read.
    Pixels(InflateError),
    /// The image is larger than [`Decoder::max_bytes`](crate::Decoder::max_bytes) allows.
    TooLarge,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::NotPng => f.write_str("not a PNG file"),
            DecodeError::Truncated => f.write_str("the file ends too early"),
            DecodeError::BadCrc(kind) => {
                write!(f, "bad checksum in chunk {}", kind.escape_ascii())
            }
            DecodeError::Invalid(what) => write!(f, "invalid PNG: {what}"),
            DecodeError::UnknownCritical(kind) => {
                write!(f, "unknown critical chunk {}", kind.escape_ascii())
            }
            DecodeError::Pixels(e) => write!(f, "invalid pixel data: {e}"),
            DecodeError::TooLarge => f.write_str("the image exceeds the size limit"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DecodeError::Pixels(e) => Some(e),
            _ => None,
        }
    }
}

/// Why an image could not be encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodeError {
    /// The description of the image is not one PNG can represent.
    Invalid(&'static str),
    /// The pixel data has the wrong length.
    WrongLength {
        /// Bytes the image needs.
        expected: usize,
        /// Bytes given.
        actual: usize,
    },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::Invalid(what) => write!(f, "cannot encode: {what}"),
            EncodeError::WrongLength { expected, actual } => {
                write!(f, "pixel data is {actual} bytes long instead of {expected}")
            }
        }
    }
}

impl std::error::Error for EncodeError {}

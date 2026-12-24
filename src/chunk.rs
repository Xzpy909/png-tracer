//! The chunk layer. PNG clause 5.

use crate::checksum::Crc32;
use crate::DecodeError;

pub(crate) const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Longest a chunk may be.
pub(crate) const MAX_LENGTH: usize = 0x7FFF_FFFF;

pub(crate) struct Chunk<'a> {
    pub kind: [u8; 4],
    pub data: &'a [u8],
    /// The stored checksum; none if the file ends inside the chunk.
    crc: Option<u32>,
}

impl Chunk<'_> {
    pub fn is_critical(&self) -> bool {
        self.kind[0] & 0x20 == 0
    }

    pub fn is_whole(&self) -> bool {
        self.crc.is_some()
    }

    pub fn crc_matches(&self) -> bool {
        self.crc == Some(checksum(&self.kind, self.data))
    }
}

fn checksum(kind: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(kind);
    crc.update(data);
    crc.finish()
}

/// Walks over the chunks of a file.
pub(crate) struct Chunks<'a> {
    rest: &'a [u8],
}

impl<'a> Chunks<'a> {
    pub fn new(file: &'a [u8]) -> Result<Self, DecodeError> {
        match file.strip_prefix(&SIGNATURE) {
            Some(rest) => Ok(Chunks { rest }),
            None if SIGNATURE.starts_with(file) => Err(DecodeError::Truncated),
            None => Err(DecodeError::NotPng),
        }
    }

    /// The next chunk, or none at the end of the file. The last chunk may be
    /// cut short.
    pub fn next(&mut self) -> Result<Option<Chunk<'a>>, DecodeError> {
        let Some((head, rest)) = self.rest.split_first_chunk::<8>() else {
            self.rest = &[];
            return Ok(None);
        };
        let [l0, l1, l2, l3, kind @ ..] = *head;
        let len = u32::from_be_bytes([l0, l1, l2, l3]) as usize;
        if len > MAX_LENGTH {
            return Err(DecodeError::Invalid("chunk length out of range"));
        }
        if !kind.iter().all(u8::is_ascii_alphabetic) {
            return Err(DecodeError::Invalid("chunk type is not four letters"));
        }
        if rest.len() < len {
            self.rest = &[];
            return Ok(Some(Chunk { kind, data: rest, crc: None }));
        }
        let (data, rest) = rest.split_at(len);
        let crc = rest.first_chunk::<4>().map(|c| u32::from_be_bytes(*c));
        self.rest = rest.get(4..).unwrap_or(&[]);
        Ok(Some(Chunk { kind, data, crc }))
    }
}

/// Appends a chunk whose contents are written by `fill`.
pub(crate) fn write_with(out: &mut Vec<u8>, kind: &[u8; 4], fill: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(kind);
    fill(out);
    let len = out.len() - start - 8;
    assert!(len <= MAX_LENGTH, "chunk too long");
    out[start..start + 4].copy_from_slice(&(len as u32).to_be_bytes());
    let mut crc = Crc32::new();
    crc.update(&out[start + 4..]);
    out.extend_from_slice(&crc.finish().to_be_bytes());
}

pub(crate) fn write(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    write_with(out, kind, |out| out.extend_from_slice(data));
}

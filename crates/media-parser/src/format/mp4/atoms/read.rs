//! Core box reading primitive.
//!
//! This ensures consistent handling of:
//! - Standard 8-byte headers
//! - Extended 16-byte headers (size32 == 1)
//! - Bounds validation

use crate::helpers::{read_u32_be, read_u64_be};

/// Box header info (without payload reference).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BoxHeader {
   /// 4-byte box type identifier (fourcc)
   pub(super) fourcc: [u8; 4],
   /// Header length (8 for standard, 16 for extended)
   pub(super) header_len: usize,
   /// Total box size including header
   pub(super) total_size: u64,
}

#[derive(Debug)]
pub(super) enum BoxHeaderError {
   Incomplete(usize),
   InvalidSize(u64),
}

/// Result of reading a box at a specific offset.
///
/// Representation of a parsed box,
/// containing all information needed for further processing.
#[derive(Debug, Clone, Copy)]
pub struct BoxRead<'a> {
   /// 4-byte box type identifier (fourcc)
   pub fourcc: [u8; 4],
   /// Header length (8 for standard, 16 for extended)
   pub header_len: usize,
   /// Total box size including header
   pub total_size: usize,
   /// Box payload (content after header)
   pub payload: &'a [u8],
}

/// Reads a header at the start of the slice. An incomplete header reports its required length.
#[inline]
pub(super) fn read_box_header(data: &[u8]) -> Result<BoxHeader, BoxHeaderError> {
   let size32 = read_u32_be(data, 0).ok_or(BoxHeaderError::Incomplete(8))?;
   let (header_len, total_size) = match size32 {
      1 => (
         16,
         read_u64_be(data, 8).ok_or(BoxHeaderError::Incomplete(16))?,
      ),
      _ if data.len() < 8 => return Err(BoxHeaderError::Incomplete(8)),
      _ => (8, u64::from(size32)),
   };

   if total_size < header_len as u64 {
      return Err(BoxHeaderError::InvalidSize(total_size));
   }

   Ok(BoxHeader {
      fourcc: [data[4], data[5], data[6], data[7]],
      header_len,
      total_size,
   })
}

/// The header must fit in the prefix and the declared box must fit in its parent.
#[cfg(h264_backend)]
fn prefix_header(prefix: &[u8], start: u64, end: u64) -> Option<BoxHeader> {
   let header = read_box_header(prefix.get(usize::try_from(start).ok()?..)?).ok()?;
   (start.checked_add(header.total_size)? <= end).then_some(header)
}

/// Locates a child payload even when the prefix ends inside that child.
#[cfg(h264_backend)]
pub(in crate::format::mp4) fn prefix_payload(
   prefix: &[u8],
   parent: std::ops::Range<u64>,
   kind: &[u8; 4],
) -> Option<std::ops::Range<u64>> {
   let mut offset = parent.start;
   while offset < parent.end {
      let header = prefix_header(prefix, offset, parent.end)?;
      let end = offset + header.total_size;
      if &header.fourcc == kind {
         return Some(offset + header.header_len as u64..end);
      }
      offset = end;
   }
   None
}

/// Check every direct sibling after mdia using only headers available in the prefix.
#[cfg(h264_backend)]
pub(in crate::format::mp4) fn tail_rules_out_edits(
   prefix: &[u8],
   mut start: u64,
   end: u64,
) -> bool {
   while start < end {
      let Some(header) = prefix_header(prefix, start, end) else {
         return false;
      };
      if header.fourcc == *b"edts" {
         return false;
      }
      start += header.total_size;
   }
   start == end
}

/// Reads a box at any offset.
///
/// Handles both standard (8-byte) and extended (16-byte) headers.
///
/// # Arguments
///
/// * `data` - Byte buffer containing box data
/// * `offset` - Offset where the box starts
///
/// # Returns
///
/// Returns `Some(BoxRead)` if a valid box exists at the offset.
/// Returns `None` if:
/// - Insufficient data for header
/// - Invalid size (< header length or exceeds buffer)
/// - Size is 0 (extends to EOF - not supported in slice context)
///
/// # Example
///
/// ```no_run
/// use media_parser::format::mp4::atoms::read_box;
///
/// let data = [
///     0, 0, 0, 16,           // size = 16
///     b'm', b'o', b'o', b'v', // fourcc = "moov"
///     1, 2, 3, 4, 5, 6, 7, 8  // payload (8 bytes)
/// ];
///
/// let b = read_box(&data, 0).unwrap();
/// assert_eq!(b.fourcc, *b"moov");
/// assert_eq!(b.header_len, 8);
/// assert_eq!(b.total_size, 16);
/// assert_eq!(b.payload, &[1, 2, 3, 4, 5, 6, 7, 8]);
/// ```
#[inline]
pub fn read_box(data: &[u8], offset: usize) -> Option<BoxRead<'_>> {
   let data = data.get(offset..)?;
   let header = read_box_header(data).ok()?;
   let total_size = usize::try_from(header.total_size).ok()?;
   let payload = data.get(header.header_len..total_size)?;

   Some(BoxRead {
      fourcc: header.fourcc,
      header_len: header.header_len,
      total_size,
      payload,
   })
}

#[cfg(test)]
mod tests {
   use super::*;
   use rstest::rstest;

   fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
      let size = 8 + payload.len();
      let mut data = Vec::with_capacity(size);
      data.extend_from_slice(&(size as u32).to_be_bytes());
      data.extend_from_slice(fourcc);
      data.extend_from_slice(payload);
      data
   }

   fn make_extended_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
      let size = 16 + payload.len();
      let mut data = Vec::with_capacity(size);
      data.extend_from_slice(&1u32.to_be_bytes()); // size32 = 1
      data.extend_from_slice(fourcc);
      data.extend_from_slice(&(size as u64).to_be_bytes());
      data.extend_from_slice(payload);
      data
   }

   #[test]
   fn test_read_box_standard() {
      let data = make_box(b"moov", &[1, 2, 3, 4]);

      let b = read_box(&data, 0).unwrap();
      assert_eq!(b.fourcc, *b"moov");
      assert_eq!(b.header_len, 8);
      assert_eq!(b.total_size, 12);
      assert_eq!(b.payload, &[1, 2, 3, 4]);
   }

   #[test]
   fn test_read_box_extended() {
      let data = make_extended_box(b"mdat", &[5, 6, 7, 8, 9, 10]);

      let b = read_box(&data, 0).unwrap();
      assert_eq!(b.fourcc, *b"mdat");
      assert_eq!(b.header_len, 16);
      assert_eq!(b.total_size, 22);
      assert_eq!(b.payload, &[5, 6, 7, 8, 9, 10]);
   }

   fn unrepresentable_extended_size_data() -> Vec<u8> {
      let mut data = vec![0u8; 8];
      data.extend_from_slice(&1u32.to_be_bytes());
      data.extend_from_slice(b"mdat");
      data.extend_from_slice(&u64::MAX.to_be_bytes());
      data
   }

   #[rstest]
   #[case::unrepresentable_extended_size(unrepresentable_extended_size_data(), 8)]
   // Claims 16, only 8
   #[case::insufficient_data(vec![0, 0, 0, 16, b'm', b'o', b'o', b'v'], 0)]
   #[case::zero_size(vec![0, 0, 0, 0, b'm', b'o', b'o', b'v'], 0)]
   // size 4 < header 8
   #[case::size_too_small(vec![0, 0, 0, 4, b't', b'e', b's', b't'], 0)]
   #[case::out_of_bounds(make_box(b"test", &[1, 2, 3, 4]), 100)]
   fn test_read_box_rejects_invalid_box(#[case] data: Vec<u8>, #[case] offset: usize) {
      assert!(read_box(&data, offset).is_none());
   }

   #[cfg(target_pointer_width = "32")]
   #[test]
   fn test_read_box_rejects_unrepresentable_extended_size() {
      let data = unrepresentable_extended_size_data();
      assert_eq!(read_box_header(&data[8..]).unwrap().total_size, u64::MAX);
      assert!(read_box(&data, 8).is_none());
   }

   #[test]
   fn test_read_box_with_offset() {
      let mut data = make_box(b"ftyp", &[0; 8]);
      data.extend(make_box(b"moov", &[1, 2, 3, 4]));

      // Read second box at offset 16
      let b = read_box(&data, 16).unwrap();
      assert_eq!(b.fourcc, *b"moov");
      assert_eq!(b.payload, &[1, 2, 3, 4]);
   }

   #[test]
   fn test_read_box_empty_payload() {
      let data = [0, 0, 0, 8, b't', b'e', b's', b't']; // size 8, no payload

      let b = read_box(&data, 0).unwrap();
      assert_eq!(b.fourcc, *b"test");
      assert_eq!(b.payload.len(), 0);
   }
}

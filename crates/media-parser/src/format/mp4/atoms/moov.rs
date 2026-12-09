//! Functions to locate and read the `moov` box from MP4 files.
//!
//! The `moov` box contains movie-level metadata including duration, timescale,
//! and track information. This module provides functions to efficiently locate
//! the `moov` box in both local and remote files using partial reads.

use super::read::read_box;
use crate::errors::{MediaParserError, Result};
use crate::helpers::{read_u32_be, read_u64_be};
use crate::stream::{StreamReader, try_copy_bytes, try_zeroed_bytes};

const HEAD_SIZE: usize = 8 * 1024;
const MAX_NAVIGATION_READS: usize = 1024;
/// Maximum accepted moov box size (100 MiB) to avoid unbounded allocations.
const MAX_MOOV_SIZE: u64 = 100 * 1024 * 1024;

/// Parses a complete `moov` box and returns its payload.
pub(crate) fn parse_moov_payload(data: &[u8]) -> Result<&[u8]> {
   read_box(data, 0)
      .filter(|box_read| box_read.fourcc == *b"moov")
      .map(|box_read| box_read.payload)
      .ok_or_else(|| MediaParserError::InvalidFormat("invalid moov box".to_string()))
}

/// Locates and reads the entire `moov` box from an MP4 file.
///
/// Walks top-level box headers using a reusable 8 KiB window, skipping box payloads.
/// At most 1,024 reads after the initial window are used to locate `moov`.
///
/// # Errors
///
/// Returns [`MediaParserError::InvalidFormat`] if the scan reaches its limit, a box is invalid,
/// or no `moov` box exists.
///
/// # Example
///
/// ```no_run
/// use media_parser::{FileStreamReader, format::mp4::atoms::find_and_read_moov_box};
///
/// # async fn example() -> media_parser::Result<()> {
/// let reader = FileStreamReader::new("video.mp4")?;
/// let moov_data = find_and_read_moov_box(&reader).await?;
/// println!("moov box: {} bytes", moov_data.len());
/// # Ok(())
/// # }
/// ```
pub async fn find_and_read_moov_box(reader: &dyn StreamReader) -> Result<Vec<u8>> {
   // The initial HTTP range can provide the size without a separate HEAD request.
   let mut window = try_zeroed_bytes(HEAD_SIZE, "moov scan buffer")?;
   let mut filled = reader.read_at(0, &mut window).await?;
   let file_size = reader.size().await?;
   if filled == 0 && file_size != 0 {
      return Err(MediaParserError::InvalidFormat(
         "truncated MP4 box header at 0".into(),
      ));
   }

   let mut pos = 0u64;
   let mut start = 0;
   let mut navigation_reads = 0;
   while pos < file_size {
      let prefix = &window[start..filled];
      let size32 = read_u32_be(prefix, 0).unwrap_or_default();
      let header_len = if prefix.len() >= 8 && size32 == 1 {
         16
      } else {
         8
      };

      if prefix.len() < header_len {
         let remaining = file_size - pos;
         if remaining < header_len as u64 {
            return Err(MediaParserError::InvalidFormat(format!(
               "truncated MP4 box header at {pos}"
            )));
         }
         if navigation_reads == MAX_NAVIGATION_READS {
            return Err(MediaParserError::InvalidFormat(
               "moov navigation read limit exceeded".into(),
            ));
         }

         let buffered = prefix.len();
         let read_end = if buffered == 0 {
            remaining.min(HEAD_SIZE as u64) as usize
         } else {
            window.copy_within(start..filled, 0);
            header_len
         };
         navigation_reads += 1;
         let read = reader
            .read_at(pos + buffered as u64, &mut window[buffered..read_end])
            .await?;
         if read == 0 {
            return Err(MediaParserError::InvalidFormat(format!(
               "truncated MP4 box header at {pos}"
            )));
         }
         start = 0;
         filled = buffered + read;
         continue;
      }

      let size = if header_len == 16 {
         read_u64_be(prefix, 8).expect("extended header is buffered")
      } else {
         u64::from(size32)
      };
      let Some(next) = pos
         .checked_add(size)
         .filter(|&end| size >= header_len as u64 && end <= file_size)
      else {
         return Err(MediaParserError::InvalidFormat(format!(
            "invalid MP4 box size {size} at {pos}"
         )));
      };

      if &prefix[4..8] == b"moov" {
         return read_moov_at(reader, pos, size, prefix).await;
      }
      start += size.min(prefix.len() as u64) as usize;
      pos = next;
   }

   Err(MediaParserError::InvalidFormat("moov box not found".into()))
}

async fn read_moov_at(
   reader: &dyn StreamReader,
   pos: u64,
   size: u64,
   prefix: &[u8],
) -> Result<Vec<u8>> {
   if size > MAX_MOOV_SIZE {
      return Err(MediaParserError::InvalidFormat(format!(
         "moov box too large: {size} bytes"
      )));
   }
   let size = usize::try_from(size)
      .map_err(|_| MediaParserError::InvalidFormat("moov box too large".into()))?;
   if let Some(moov) = prefix.get(..size) {
      return try_copy_bytes(moov, "moov buffered copy");
   }

   let mut moov = allocate_moov_buffer(size)?;
   let mut filled = prefix.len();
   moov[..filled].copy_from_slice(prefix);
   while filled < size {
      let read = reader
         .read_at(pos + filled as u64, &mut moov[filled..])
         .await?;
      if read == 0 {
         return Err(MediaParserError::InvalidFormat(format!(
            "truncated moov box: expected {size} bytes, read {filled}"
         )));
      }
      filled += read;
   }
   Ok(moov)
}

fn allocate_moov_buffer(len: usize) -> Result<Vec<u8>> {
   try_zeroed_bytes(len, "moov buffer")
}

#[cfg(test)]
mod tests {
   use super::*;
   use rstest::rstest;
   use std::sync::{
      Mutex,
      atomic::{AtomicBool, Ordering},
   };

   struct ReadBeforeSizeReader {
      data: Vec<u8>,
      read_started: AtomicBool,
   }

   #[async_trait::async_trait]
   impl StreamReader for ReadBeforeSizeReader {
      async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
         self.read_started.store(true, Ordering::Relaxed);
         let start = usize::try_from(offset).unwrap_or(usize::MAX);
         let Some(source) = self.data.get(start..) else {
            return Ok(0);
         };
         let read = buf.len().min(source.len());
         buf[..read].copy_from_slice(&source[..read]);
         Ok(read)
      }

      async fn size(&self) -> Result<u64> {
         if !self.read_started.load(Ordering::Relaxed) {
            return Err(MediaParserError::Other(
               "size was requested before the initial range read".to_string(),
            ));
         }
         Ok(self.data.len() as u64)
      }
   }

   #[derive(Default)]
   struct RecordingReader {
      data: Vec<u8>,
      tail: Option<(u64, Vec<u8>)>,
      file_size: Option<u64>,
      max_read: Option<usize>,
      reads: Mutex<Vec<(u64, usize)>>,
   }

   #[async_trait::async_trait]
   impl StreamReader for RecordingReader {
      async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
         self.reads.lock().unwrap().push((offset, buf.len()));
         let (start, data) = self
            .tail
            .as_ref()
            .filter(|(start, _)| offset >= *start)
            .map_or((0, &self.data), |(start, data)| (*start, data));
         let source = usize::try_from(offset - start)
            .ok()
            .and_then(|start| data.get(start..))
            .unwrap_or_default();
         let read = buf
            .len()
            .min(source.len())
            .min(self.max_read.unwrap_or(usize::MAX));
         buf[..read].copy_from_slice(&source[..read]);
         Ok(read)
      }

      async fn size(&self) -> Result<u64> {
         Ok(self.file_size.unwrap_or(self.data.len() as u64))
      }
   }

   fn make_box(fourcc: &[u8; 4], payload_size: usize) -> Vec<u8> {
      let total = 8 + payload_size;
      let mut buf = Vec::with_capacity(total);
      buf.extend_from_slice(&(total as u32).to_be_bytes());
      buf.extend_from_slice(fourcc);
      buf.extend_from_slice(&vec![0u8; payload_size]);
      buf
   }

   #[test]
   fn moov_buffer_reports_capacity_overflow() {
      let error = allocate_moov_buffer(usize::MAX)
         .expect_err("usize::MAX cannot be represented as a moov allocation");

      assert!(
         matches!(error, MediaParserError::Other(message) if message.contains("moov buffer allocation failed"))
      );
   }

   /// Create a moov box with a valid mvhd child inside.
   fn make_moov_with_mvhd() -> Vec<u8> {
      let mvhd = make_box(b"mvhd", 100); // mvhd with 100 bytes payload
      let total = 8 + mvhd.len();
      let mut buf = Vec::with_capacity(total);
      buf.extend_from_slice(&(total as u32).to_be_bytes());
      buf.extend_from_slice(b"moov");
      buf.extend(mvhd);
      buf
   }

   /// Create an extended-size moov box with a valid mvhd child inside.
   fn make_extended_moov_with_mvhd() -> Vec<u8> {
      let mvhd = make_box(b"mvhd", 100);
      let total = 16 + mvhd.len();
      let mut buf = Vec::with_capacity(total);
      buf.extend_from_slice(&1u32.to_be_bytes());
      buf.extend_from_slice(b"moov");
      buf.extend_from_slice(&(total as u64).to_be_bytes());
      buf.extend(mvhd);
      buf
   }

   #[tokio::test]
   async fn reads_the_head_before_requesting_stream_size() {
      let reader = ReadBeforeSizeReader {
         data: make_moov_with_mvhd(),
         read_started: AtomicBool::new(false),
      };

      let moov = find_and_read_moov_box(&reader)
         .await
         .expect("the first read should make the size available");

      assert_eq!(moov, reader.data);
   }

   #[tokio::test]
   async fn reuses_the_scanned_head_when_reading_a_larger_moov() {
      let mut moov_payload = make_box(b"mvhd", 100);
      moov_payload.extend(make_box(b"free", HEAD_SIZE));
      let mut moov = ((8 + moov_payload.len()) as u32).to_be_bytes().to_vec();
      moov.extend_from_slice(b"moov");
      moov.extend(moov_payload);
      let mut data = make_box(b"ftyp", 8);
      let moov_offset = data.len();
      data.extend_from_slice(&moov);
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      let actual = find_and_read_moov_box(&reader).await.unwrap();

      assert_eq!(actual, moov);
      assert_eq!(
         *reader.reads.lock().unwrap(),
         vec![
            (0, HEAD_SIZE),
            (HEAD_SIZE as u64, moov_offset + moov.len() - HEAD_SIZE),
         ]
      );
   }

   #[tokio::test]
   async fn jumps_over_extended_mdat_to_a_large_moov_before_other_boxes() {
      let mdat_size = u64::from(u32::MAX) + 1024;
      let mut head = make_box(b"ftyp", 8);
      let moov_offset = head.len() as u64 + mdat_size;
      head.extend(extended_header(b"mdat", mdat_size));
      head.resize(HEAD_SIZE, 0);
      let mut moov = make_moov_with_mvhd();
      moov.extend(make_box(b"free", 512 * 1024));
      let moov_size = moov.len() as u32;
      moov[..4].copy_from_slice(&moov_size.to_be_bytes());
      let embedded_moov = make_moov_with_mvhd();
      head[128..128 + embedded_moov.len()].copy_from_slice(&embedded_moov);
      let tail = [moov.clone(), make_box(b"free", 0)].concat();
      let reader = RecordingReader {
         data: head,
         file_size: Some(moov_offset + tail.len() as u64),
         tail: Some((moov_offset, tail)),
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      assert_eq!(
         *reader.reads.lock().unwrap(),
         [
            (0, HEAD_SIZE),
            (moov_offset, HEAD_SIZE),
            (moov_offset + HEAD_SIZE as u64, moov.len() - HEAD_SIZE),
         ]
      );
   }

   #[rstest]
   #[case::standard_header(make_moov_with_mvhd(), 5, 3)]
   #[case::extended_header(make_extended_moov_with_mvhd(), 12, 4)]
   #[tokio::test]
   async fn completes_a_header_split_at_the_window_edge(
      #[case] moov: Vec<u8>,
      #[case] prefix: usize,
      #[case] missing: usize,
   ) {
      let data = [make_box(b"free", HEAD_SIZE - prefix - 8), moov.clone()].concat();
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      assert_eq!(
         *reader.reads.lock().unwrap(),
         [
            (0, HEAD_SIZE),
            (HEAD_SIZE as u64, missing),
            ((HEAD_SIZE + missing) as u64, moov.len() - prefix - missing),
         ]
      );
   }

   #[tokio::test]
   async fn walks_many_small_boxes_with_one_read_per_window() {
      let moov = make_moov_with_mvhd();
      let data = [make_box(b"free", 0).repeat(10_000), moov.clone()].concat();
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      assert_eq!(reader.reads.lock().unwrap().len(), 10);
   }

   #[tokio::test]
   async fn reports_moov_not_found_at_clean_eof() {
      let reader = RecordingReader {
         data: make_box(b"free", 0),
         ..Default::default()
      };

      assert!(matches!(
         find_and_read_moov_box(&reader).await,
         Err(MediaParserError::InvalidFormat(message)) if message == "moov box not found"
      ));
      assert_eq!(*reader.reads.lock().unwrap(), [(0, HEAD_SIZE)]);
   }

   #[tokio::test]
   async fn reads_a_large_moov_in_partials_without_using_the_navigation_budget() {
      let moov = make_box(b"moov", 8 * 1024);
      let reader = RecordingReader {
         data: moov.clone(),
         max_read: Some(5),
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      let reads = reader.reads.lock().unwrap();
      assert_eq!(reads[..3], [(0, HEAD_SIZE), (5, 3), (8, moov.len() - 8)]);
      assert!(reads.len() > 1025);
   }

   #[rstest]
   #[case::last_allowed_read(1024, 8, true)]
   #[case::over_budget(1025, 8, false)]
   #[case::partial_header_over_budget(512, 4, false)]
   #[tokio::test]
   async fn limits_navigation_reads(
      #[case] free_boxes: usize,
      #[case] max_read: usize,
      #[case] found: bool,
   ) {
      let moov = make_moov_with_mvhd();
      let data = [make_box(b"free", 0).repeat(free_boxes), moov.clone()].concat();
      let reader = RecordingReader {
         data,
         max_read: Some(max_read),
         ..Default::default()
      };

      let result = find_and_read_moov_box(&reader).await;
      if found {
         assert_eq!(result.unwrap(), moov);
         assert!(reader.reads.lock().unwrap().len() > 1025);
      } else {
         assert!(matches!(result, Err(MediaParserError::InvalidFormat(_))));
         assert_eq!(reader.reads.lock().unwrap().len(), 1025);
      }
   }

   fn extended_header(fourcc: &[u8; 4], size: u64) -> Vec<u8> {
      [1u32.to_be_bytes().as_slice(), fourcc, &size.to_be_bytes()].concat()
   }

   #[rstest]
   #[case::zero_size([0u32.to_be_bytes().as_slice(), b"free"].concat(), 8)]
   #[case::undersized(extended_header(b"moov", 15), 16)]
   #[case::past_eof([64u32.to_be_bytes().as_slice(), b"moov"].concat(), 8)]
   #[case::overflow([make_box(b"free", 0), extended_header(b"moov", u64::MAX)].concat(), u64::MAX)]
   #[case::too_large(extended_header(b"moov", MAX_MOOV_SIZE + 1), MAX_MOOV_SIZE + 1)]
   #[tokio::test]
   async fn rejects_invalid_sizes_before_further_reads(
      #[case] data: Vec<u8>,
      #[case] file_size: u64,
   ) {
      let reader = RecordingReader {
         data,
         file_size: Some(file_size),
         ..Default::default()
      };

      assert!(matches!(
         find_and_read_moov_box(&reader).await,
         Err(MediaParserError::InvalidFormat(_))
      ));
      assert_eq!(*reader.reads.lock().unwrap(), [(0, HEAD_SIZE)]);
   }

   #[rstest]
   #[case::header(5)]
   #[case::body(24)]
   #[tokio::test]
   async fn rejects_a_read_that_stops_making_progress(#[case] end: usize) {
      let mut data = make_moov_with_mvhd();
      let file_size = Some(data.len() as u64);
      data.truncate(end);
      let reader = RecordingReader {
         data,
         file_size,
         ..Default::default()
      };

      assert!(matches!(
         find_and_read_moov_box(&reader).await,
         Err(MediaParserError::InvalidFormat(_))
      ));
      assert_eq!(reader.reads.lock().unwrap()[1].0, end as u64);
   }
}

//! Functions to locate and read the `moov` box from MP4 files.
//!
//! The `moov` box contains movie-level metadata including duration, timescale,
//! and track information. This module provides functions to efficiently locate
//! the `moov` box in both local and remote files using partial reads.

use super::read::{BoxHeaderError, read_box, read_box_header};
use crate::errors::{MediaParserError, Result};
use crate::stream::{StreamReader, try_copy_bytes, try_zeroed_bytes};

const HEAD_SIZE: usize = 8 * 1024;
const NAVIGATION_WINDOW_SIZE: usize = 32 * 1024;
const MAX_NAVIGATION_READS: usize = 1024;
const TAIL_SIZE: usize = 512 * 1024;
const MOOV_CHILD_FOURCCS: [[u8; 4]; 4] = [*b"mvhd", *b"trak", *b"udta", *b"meta"];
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
/// Walks top-level box headers, skipping box payloads. The initial read and first refill
/// use up to 8 KiB. Subsequent refills use up to 32 KiB.
/// After at most 1,024 refills, or if the walk fails on a box other than `moov`,
/// it searches the last 512 KiB for a complete `moov` with a recognized first child.
/// If the walk encountered `mdat`, the candidate must also end at EOF.
/// The tail search is skipped when an aligned `moov` is found or the walk reaches EOF cleanly.
///
/// # Errors
///
/// Returns [`MediaParserError::InvalidFormat`] if the walk and any applicable tail search
/// cannot locate and read a `moov` box.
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
      return Err(truncated_box_header(0));
   }

   let mut pos = 0u64;
   let mut start = 0;
   let mut navigation_reads = 0;
   let mut walked_mdat = false;
   let (walk_error, reached_limit) = loop {
      if pos >= file_size {
         return Err(MediaParserError::InvalidFormat("moov box not found".into()));
      }
      let prefix = &window[start..filled];
      let header = match read_box_header(prefix) {
         Ok(header) => header,
         Err(BoxHeaderError::InvalidSize(size)) => break (invalid_box_size(pos, size), false),
         Err(BoxHeaderError::Incomplete(header_len)) => {
            let remaining = file_size - pos;
            if remaining < header_len as u64 {
               break (truncated_box_header(pos), false);
            }
            if navigation_reads == MAX_NAVIGATION_READS {
               break (
                  MediaParserError::InvalidFormat("moov navigation read limit exceeded".into()),
                  true,
               );
            }

            let buffered = prefix.len();
            let window_size = if navigation_reads == 0 {
               HEAD_SIZE
            } else {
               NAVIGATION_WINDOW_SIZE
            };
            let read_end = remaining.min(window_size as u64) as usize;
            if read_end > window.len() {
               let mut expanded = try_zeroed_bytes(read_end, "moov scan buffer")?;
               expanded[..buffered].copy_from_slice(prefix);
               window = expanded;
            } else {
               window.copy_within(start..filled, 0);
            }
            navigation_reads += 1;
            let read = reader
               .read_at(pos + buffered as u64, &mut window[buffered..read_end])
               .await?;
            start = 0;
            filled = buffered + read;
            if read == 0 {
               break (truncated_box_header(pos), false);
            }
            continue;
         }
      };
      let size = header.total_size;
      // A UUID box includes a 16-byte user type after the size and fourcc fields.
      if header.fourcc == *b"uuid" && size < header.header_len as u64 + 16 {
         break (invalid_box_size(pos, size), false);
      }
      let Some(next) = pos.checked_add(size).filter(|&end| end <= file_size) else {
         break (invalid_box_size(pos, size), false);
      };

      if header.fourcc == *b"moov" {
         return read_moov_at(reader, pos, size, prefix).await;
      }
      walked_mdat |= header.fourcc == *b"mdat";
      start += size.min(prefix.len() as u64) as usize;
      pos = next;
   };

   let fourcc = window[start..filled].get(4..8);
   if !reached_limit && fourcc.is_none_or(|fourcc| fourcc == b"moov") {
      return Err(walk_error);
   }

   // An understated mdat can send the walk into its payload before a later header fails.
   let require_eof = walked_mdat || fourcc == Some(b"mdat");
   let tail_len = file_size.min(TAIL_SIZE as u64) as usize;
   let tail_offset = file_size - tail_len as u64;
   let tail_buffer;
   let tail = if navigation_reads == 0 && file_size <= filled as u64 {
      // The initial read already contains the whole file.
      &window[..tail_len]
   } else {
      tail_buffer = read_tail(reader, tail_offset, tail_len).await?;
      &tail_buffer
   };

   let moov = find_moov_in_tail(tail, tail_len, require_eof).ok_or(walk_error)?;
   try_copy_bytes(moov, "moov buffered copy")
}

async fn read_tail(reader: &dyn StreamReader, offset: u64, len: usize) -> Result<Vec<u8>> {
   let mut tail = try_zeroed_bytes(len, "moov tail buffer")?;
   let mut filled = 0;
   while filled < len {
      let read = reader
         .read_at(offset + filled as u64, &mut tail[filled..])
         .await?;
      if read == 0 {
         break;
      }
      filled += read;
   }
   tail.truncate(filled);
   Ok(tail)
}

fn find_moov_in_tail(tail: &[u8], tail_len: usize, require_eof: bool) -> Option<&[u8]> {
   for (offset, header) in tail.windows(8).enumerate() {
      if &header[4..] != b"moov" {
         continue;
      }
      let Some(moov) = read_box(tail, offset) else {
         continue;
      };
      let end = offset + moov.total_size;
      if require_eof && end != tail_len {
         continue;
      }
      if let Some(child) = read_box(moov.payload, 0)
         && MOOV_CHILD_FOURCCS.contains(&child.fourcc)
      {
         return Some(&tail[offset..end]);
      }
   }
   None
}

fn truncated_box_header(pos: u64) -> MediaParserError {
   MediaParserError::InvalidFormat(format!("truncated MP4 box header at {pos}"))
}

fn invalid_box_size(pos: u64, size: u64) -> MediaParserError {
   MediaParserError::InvalidFormat(format!("invalid MP4 box size {size} at {pos}"))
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
   use std::sync::Mutex;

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
         if self.reads.lock().unwrap().is_empty() {
            return Err(MediaParserError::Other(
               "size was requested before the initial range read".to_string(),
            ));
         }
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
      let mut buf = extended_header(b"moov", 16 + mvhd.len() as u64);
      buf.extend(mvhd);
      buf
   }

   #[tokio::test]
   async fn reads_the_head_before_requesting_stream_size() {
      let reader = RecordingReader {
         data: make_moov_with_mvhd(),
         ..Default::default()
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
   #[case::standard_header(make_moov_with_mvhd(), 5)]
   #[case::extended_header(make_extended_moov_with_mvhd(), 12)]
   #[case::extended_header_split_fourcc(make_extended_moov_with_mvhd(), 5)]
   #[tokio::test]
   async fn completes_a_header_split_at_the_window_edge(
      #[case] moov: Vec<u8>,
      #[case] prefix: usize,
   ) {
      let data = [make_box(b"free", HEAD_SIZE - prefix - 8), moov.clone()].concat();
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      assert_eq!(
         *reader.reads.lock().unwrap(),
         [(0, HEAD_SIZE), (HEAD_SIZE as u64, moov.len() - prefix),]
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
      assert_eq!(reader.reads.lock().unwrap().len(), 4);
   }

   #[rstest]
   #[case(9_000)]
   #[case(9_216)]
   #[tokio::test]
   async fn finds_moov_after_1200_boxes_larger_than_the_initial_window(#[case] size: usize) {
      let moov = make_moov_with_mvhd();
      let data = [make_box(b"free", size - 8).repeat(1200), moov.clone()].concat();
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      let reads = reader.reads.lock().unwrap();
      assert_eq!(reads.len(), 302);
      assert_eq!(
         reads[..3],
         [(0, 8_192), (size as u64, 8_192), (2 * size as u64, 32_768)]
      );
   }

   #[tokio::test]
   async fn finds_nonfinal_moov_after_mdat_and_513_large_free_boxes() {
      let moov = make_moov_with_mvhd();
      let mut data = make_box(b"mdat", 16);
      data.extend(make_box(b"free", 32 * 1024 - 8).repeat(513));
      data.extend_from_slice(&moov);
      data.extend(make_box(b"free", 0));
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
   }

   #[tokio::test]
   async fn preserves_a_partial_extended_header_when_growing_the_window() {
      let mut moov = make_extended_moov_with_mvhd();
      moov.extend(make_box(b"free", HEAD_SIZE));
      let size = moov.len() as u64;
      moov[8..16].copy_from_slice(&size.to_be_bytes());
      let data = [
         make_box(b"free", HEAD_SIZE - 8),
         make_box(b"free", HEAD_SIZE - 5 - 8),
         moov.clone(),
      ]
      .concat();
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      assert_eq!(
         *reader.reads.lock().unwrap(),
         [
            (0, HEAD_SIZE),
            (HEAD_SIZE as u64, HEAD_SIZE),
            ((2 * HEAD_SIZE) as u64, moov.len() - 5),
         ]
      );
   }

   #[rstest]
   #[case::standard(23, false)]
   #[case::extended(31, true)]
   #[tokio::test]
   async fn rejects_uuid_smaller_than_its_header(#[case] size: u32, #[case] extended: bool) {
      let data = if extended {
         extended_header(b"uuid", u64::from(size))
      } else {
         [size.to_be_bytes().as_slice(), b"uuid"].concat()
      };
      let mut data = data;
      data.resize(size as usize, 0);
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      assert!(matches!(
         find_and_read_moov_box(&reader).await,
         Err(MediaParserError::InvalidFormat(message))
            if message == format!("invalid MP4 box size {size} at 0")
      ));
   }

   #[tokio::test]
   async fn reports_moov_not_found_at_clean_eof() {
      let moov = make_moov_with_mvhd();
      let mut mdat = make_box(b"mdat", moov.len());
      mdat[8..].copy_from_slice(&moov);
      let reader = RecordingReader {
         data: mdat,
         ..Default::default()
      };

      assert!(matches!(
         find_and_read_moov_box(&reader).await,
         Err(MediaParserError::InvalidFormat(message)) if message == "moov box not found"
      ));
      assert_eq!(*reader.reads.lock().unwrap(), [(0, HEAD_SIZE)]);
   }

   #[rstest]
   #[case::padding_before_mdat(true, false, false)]
   #[case::mdat_too_short(false, true, false)]
   #[case::padding_before_moov(false, false, true)]
   #[tokio::test]
   async fn recovers_moov_from_the_tail_after_a_broken_box_chain(
      #[case] padding_before_mdat: bool,
      #[case] short_mdat: bool,
      #[case] padding_before_moov: bool,
   ) {
      let moov = make_moov_with_mvhd();
      let mut data = make_box(b"ftyp", 8);
      if padding_before_mdat {
         data.extend([0; 4]);
      }
      let mut mdat = make_box(b"mdat", HEAD_SIZE);
      if short_mdat {
         mdat[..4].copy_from_slice(&16u32.to_be_bytes());
      }
      data.extend(mdat);
      if padding_before_moov {
         data.extend([0; 4]);
      }
      data.extend_from_slice(&moov);
      if padding_before_mdat {
         data.extend(make_box(b"free", 0));
      }
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      assert_eq!(
         reader.reads.lock().unwrap().last(),
         Some(&(0, reader.data.len()))
      );
   }

   #[rstest]
   #[case::embedded_candidate_with_trailing_box(false)]
   #[case::final_candidate_with_valid_child(true)]
   #[tokio::test]
   async fn requires_moov_to_end_at_eof_when_mdat_may_be_short(#[case] final_moov: bool) {
      let mut mdat = make_box(b"mdat", HEAD_SIZE);
      mdat[..4].copy_from_slice(&16u32.to_be_bytes());
      // A plausible header after the declared end of mdat does not rule out a wrong size.
      mdat[16..24].copy_from_slice(&make_box(b"free", 0));
      let candidate = make_moov_with_mvhd();
      mdat[128..128 + candidate.len()].copy_from_slice(&candidate);
      let moov = if final_moov {
         make_extended_moov_with_mvhd()
      } else {
         make_box(b"moov", 8)
      };
      let data = [mdat, moov.clone()].concat();
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      let result = find_and_read_moov_box(&reader).await;
      if final_moov {
         assert_eq!(result.unwrap(), moov);
      } else {
         assert!(matches!(
            result,
            Err(MediaParserError::InvalidFormat(message)) if message == "invalid MP4 box size 0 at 24"
         ));
      }
      assert_eq!(
         *reader.reads.lock().unwrap(),
         [(0, HEAD_SIZE), (0, reader.data.len())]
      );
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
      assert_eq!(
         reads[..3],
         [(0, HEAD_SIZE), (5, HEAD_SIZE - 5), (10, moov.len() - 10)]
      );
      assert!(reads.len() > 1 + MAX_NAVIGATION_READS);
   }

   #[rstest]
   #[case::last_allowed_read(MAX_NAVIGATION_READS, 8, true)]
   #[case::over_budget(MAX_NAVIGATION_READS + 1, 8, false)]
   #[case::partial_header_over_budget(MAX_NAVIGATION_READS / 2, 4, false)]
   #[tokio::test]
   async fn falls_back_at_the_navigation_limit(
      #[case] free_boxes: usize,
      #[case] max_read: usize,
      #[case] found_by_walk: bool,
   ) {
      let moov = make_moov_with_mvhd();
      let data = [make_box(b"free", 0).repeat(free_boxes), moov.clone()].concat();
      let reader = RecordingReader {
         data,
         max_read: Some(max_read),
         ..Default::default()
      };

      assert_eq!(find_and_read_moov_box(&reader).await.unwrap(), moov);
      let reads = reader.reads.lock().unwrap();
      if found_by_walk {
         assert_eq!(
            reads[1 + MAX_NAVIGATION_READS].0,
            (free_boxes * 8 + 8) as u64
         );
      } else {
         assert_eq!(reads[1 + MAX_NAVIGATION_READS], (0, reader.data.len()));
      }
   }

   #[tokio::test]
   async fn reports_navigation_limit_if_tail_has_no_moov() {
      let reader = RecordingReader {
         data: make_box(b"free", 0).repeat(MAX_NAVIGATION_READS + 2),
         max_read: Some(8),
         ..Default::default()
      };

      assert!(matches!(
         find_and_read_moov_box(&reader).await,
         Err(MediaParserError::InvalidFormat(message)) if message == "moov navigation read limit exceeded"
      ));
      assert_eq!(
         reader.reads.lock().unwrap()[1 + MAX_NAVIGATION_READS],
         (0, reader.data.len())
      );
   }

   #[rstest]
   #[case::header_at_tail_start(0, true)]
   #[case::header_starts_before_tail(1, false)]
   #[tokio::test]
   async fn searches_at_most_the_last_512_kib(#[case] before_tail: usize, #[case] found: bool) {
      let moov = make_moov_with_mvhd();
      let mut data = vec![0; 2 * 512 * 1024];
      let offset = data.len() / 2 - before_tail;
      data[offset..offset + moov.len()].copy_from_slice(&moov);
      let reader = RecordingReader {
         data,
         ..Default::default()
      };

      let result = find_and_read_moov_box(&reader).await;
      if found {
         assert_eq!(result.unwrap(), moov);
      } else {
         assert!(matches!(
            result,
            Err(MediaParserError::InvalidFormat(message)) if message == "invalid MP4 box size 0 at 0"
         ));
      }
      assert_eq!(
         *reader.reads.lock().unwrap(),
         [(0, HEAD_SIZE), (512 * 1024, 512 * 1024)]
      );
   }

   fn extended_header(fourcc: &[u8; 4], size: u64) -> Vec<u8> {
      [1u32.to_be_bytes().as_slice(), fourcc, &size.to_be_bytes()].concat()
   }

   #[tokio::test]
   async fn rejects_a_malformed_aligned_moov_even_with_a_candidate_in_the_tail() {
      let reader = RecordingReader {
         data: [
            extended_header(b"moov", 15),
            make_box(b"free", HEAD_SIZE),
            make_moov_with_mvhd(),
         ]
         .concat(),
         ..Default::default()
      };

      assert!(matches!(
         find_and_read_moov_box(&reader).await,
         Err(MediaParserError::InvalidFormat(message)) if message == "invalid MP4 box size 15 at 0"
      ));
      assert_eq!(*reader.reads.lock().unwrap(), [(0, HEAD_SIZE)]);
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
   #[case::empty_header(0)]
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
      let reads = reader.reads.lock().unwrap();
      assert_eq!(reads.len(), if end == 0 { 1 } else { 2 });
      assert_eq!(reads.last().unwrap().0, end as u64);
   }
}

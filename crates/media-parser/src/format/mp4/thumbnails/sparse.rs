//! Indexed keyframe reads for fast-start files with one sample per chunk.

use super::{
   DecodeJob, ExactTarget, ThumbnailOptions, VideoTrack, decode_jobs_each, extraction_permit,
   parse_avc_descriptions, plan_keyframes,
};
use crate::decoders::h264::AvcConfig;
use crate::format::mp4::atoms::{
   Mp4Nav, average_frame_rate, duration_to_ticks, first_edit_offset, parse_hdlr, parse_mdhd,
   parse_stsc, parse_tkhd, prefix_payload, stts_duration_ticks, stts_sample_count,
   sync_sample_times, tail_rules_out_edits, ticks_to_duration,
};
use crate::format::mp4::sample_io::SampleData;
use crate::helpers::read_u32_be;
use crate::{Frame, MediaParserError, Result, StreamReader};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// An AVC track in decode order whose sample sizes and offsets can be looked up
/// independently. Use the full [`super::ThumbnailIndex`] for other layouts or
/// when exact frames are required.
#[derive(Debug)]
pub struct SparseKeyframeIndex {
   track: VideoTrack,
   config: Arc<AvcConfig>,
   sync: Vec<(u32, u64)>,
   count: u32,
   frame_rate: (u64, u64),
   sizes: u64,
   stco: u64,
   media: Range<u64>,
}

impl SparseKeyframeIndex {
   /// Reads only the beginning of the first video track. Returns `None` when
   /// the prefix does not contain the required metadata or the layout needs
   /// the full index. The source must remain unchanged for all later reads.
   pub fn from_prefix(prefix: &[u8], size: u64) -> Option<Self> {
      Self::probe_prefix(prefix, size)?.2
   }

   /// Returns the track duration, average frame rate, and optional keyframe index.
   /// A missing index with valid track metadata requires the full index for extraction.
   pub fn probe_prefix(prefix: &[u8], size: u64) -> Option<(Duration, (u64, u64), Option<Self>)> {
      let moov = prefix_payload(prefix, 0..size, b"moov")?;
      let available = |range: Range<u64>| {
         let start = usize::try_from(range.start).ok()?;
         let end = usize::try_from(range.end).unwrap_or(usize::MAX);
         prefix.get(start..end.min(prefix.len()))
      };
      let mut next = moov.start;
      let (trak, mdia) = loop {
         let trak = prefix_payload(prefix, next..moov.end, b"trak")?;
         let mdia = prefix_payload(prefix, trak.clone(), b"mdia")?;
         if parse_hdlr(available(mdia.clone())?.nav(&[*b"hdlr"])?)? == *b"vide" {
            break (trak, mdia);
         }
         next = trak.end;
      };
      let track = available(trak.clone())?;
      let edit = first_edit_offset(track);
      let needs_full_edit_list = trak.end > prefix.len() as u64
         && edit.is_none()
         && !tail_rules_out_edits(prefix, mdia.end, trak.end);
      let minf = prefix_payload(prefix, mdia.clone(), b"minf")?;
      let stbl = prefix_payload(prefix, minf, b"stbl")?;
      let stsz = prefix_payload(prefix, stbl.clone(), b"stsz")?;
      let mdia = available(mdia)?;
      let tables = available(stbl.clone())?;
      let header = available(stsz.clone())?;
      let mdhd = parse_mdhd(mdia.nav(&[*b"mdhd"])?)?;
      let stts = tables.nav(&[*b"stts"])?;
      let chunks = parse_stsc(tables.nav(&[*b"stsc"])?)?;
      let stss = tables.nav(&[*b"stss"])?;
      let count = stts_sample_count(stts)?;
      let table_bytes = 4 * u64::from(count);
      let duration = stts_duration_ticks(stts)?;
      let frame_rate = average_frame_rate(count, duration, mdhd.timescale)?;
      // The last two children must be parallel stsz and stco tables. Check
      // the remote stco header together with the selected table entries.
      if edit.unwrap_or(0) != 0
         || mdhd.duration != duration
         || read_u32_be(stts, 0)? != 0
         || tables.nav(&[*b"ctts"]).is_some()
         || chunks.len() != 1
         || chunks[0].first_chunk != 1
         || chunks[0].samples_per_chunk != 1
         || chunks[0].sample_description_index != 1
         || header.get(..8)? != [0; 8]
         || read_u32_be(header, 8)? != count
         || stsz.end - stsz.start != 12 + table_bytes
         || stbl.end - stsz.end != 16 + table_bytes
      {
         return None;
      }
      let mut descriptions = parse_avc_descriptions(tables.nav(&[*b"stsd"])?).ok()??;
      if descriptions.len() != 1 {
         return None;
      }
      let config = descriptions.pop()??;
      let index = Self {
         track: VideoTrack {
            id: parse_tkhd(track.nav(&[*b"tkhd"])?)?.id,
            timescale: mdhd.timescale,
            duration,
            presentation_offset: 0,
         },
         config,
         sync: sync_sample_times(stts, stss)?,
         count,
         frame_rate,
         sizes: stsz.start + 12,
         stco: stsz.end,
         media: moov.end..size,
      };

      // The full index uses the first stco. The partial index uses the one after stsz.
      let use_sparse =
         !needs_full_edit_list && prefix_payload(prefix, stbl.start..stsz.start, b"stco").is_none();
      Some((index.duration(), frame_rate, use_sparse.then_some(index)))
   }

   /// Duration of the indexed track.
   pub fn duration(&self) -> Duration {
      ticks_to_duration(self.track.duration, self.track.timescale)
   }

   /// The average frame rate as a numerator and denominator.
   pub fn frame_rate(&self) -> (u64, u64) {
      self.frame_rate
   }

   fn sample(&self, time: Duration) -> Option<(u32, u64)> {
      let tick = duration_to_ticks(time, self.track.timescale);
      if tick >= self.track.duration {
         return None;
      }
      let end = self.sync.partition_point(|&(_, start)| start <= tick);
      self.sync.get(end.checked_sub(1)?).copied()
   }

   fn table_ranges(&self, samples: &[u32]) -> Vec<Range<u64>> {
      let entries = |start: u64| {
         samples.iter().map(move |&sample| {
            let offset = start + 4 * u64::from(sample - 1);
            offset..offset + 4
         })
      };
      entries(self.sizes)
         .chain(std::iter::once(self.stco..self.stco + 16))
         .chain(entries(self.stco + 16))
         .collect()
   }

   fn sample_ranges(&self, parts: &[Vec<u8>], samples: &[u32]) -> Option<Vec<Range<u64>>> {
      if parts.len() != 2 * samples.len() + 1 {
         return None;
      }
      let (sizes, rest) = parts.split_at(samples.len());
      let (header, offsets) = rest.split_first()?;
      if header.len() != 16
         || u64::from(read_u32_be(header, 0)?) != 16 + 4 * u64::from(self.count)
         || header.get(4..8)? != b"stco"
         || read_u32_be(header, 8)? != 0
         || read_u32_be(header, 12)? != self.count
      {
         return None;
      }
      let mut previous = self.media.start;
      let mut total = 0;
      sizes
         .iter()
         .zip(offsets)
         .map(|(size, offset)| {
            let len = u64::from(read_u32_be(size, 0)?);
            let start = u64::from(read_u32_be(offset, 0)?);
            total += len;
            if size.len() != 4
               || offset.len() != 4
               || len == 0
               || start < previous
               || start + len > self.media.end
               || total > 8 * 1024 * 1024
            {
               return None;
            }
            previous = start + len;
            Some(start..previous)
         })
         .collect()
   }

   /// Tries to stream the nearest preceding keyframes in two batched reads.
   /// `false` means no frame was emitted and the caller should use the full
   /// index. A decode error or cancellation is never retried here.
   pub async fn try_keyframes_each(
      &self,
      reader: &dyn StreamReader,
      timestamps: &[Duration],
      options: ThumbnailOptions,
      stop: Arc<AtomicBool>,
      on_frame: impl FnMut(&[usize], Frame) -> Result<()> + Send + 'static,
   ) -> Result<bool> {
      if stop.load(Ordering::Relaxed) {
         return Err(MediaParserError::Cancelled);
      }
      if timestamps.is_empty() {
         return Ok(true);
      }
      if timestamps.len() > 64 {
         return Ok(false);
      }
      let mut targets = Vec::with_capacity(timestamps.len());
      for &time in timestamps {
         let Some((sample, presentation_tick)) = self.sample(time) else {
            return Ok(false);
         };
         targets.push(ExactTarget::keyframe(sample, presentation_tick));
      }
      let plans = plan_keyframes(&targets)?;
      let samples: Vec<_> = plans.iter().map(|plan| plan.gop.start_sample).collect();
      let permit = extraction_permit().await;
      if stop.load(Ordering::Relaxed) {
         return Err(MediaParserError::Cancelled);
      }
      let parts = reader.try_read_ranges(&self.table_ranges(&samples)).await?;
      if stop.load(Ordering::Relaxed) {
         return Err(MediaParserError::Cancelled);
      }
      let Some(parts) = parts else {
         return Ok(false);
      };
      let Some(ranges) = self.sample_ranges(&parts, &samples) else {
         return Ok(false);
      };
      let data = reader.try_read_ranges(&ranges).await?;
      if stop.load(Ordering::Relaxed) {
         return Err(MediaParserError::Cancelled);
      }
      let Some(data) = data else {
         return Ok(false);
      };
      if data.len() != ranges.len()
         || data
            .iter()
            .zip(&ranges)
            .any(|(bytes, r)| bytes.len() as u64 != r.end - r.start)
      {
         return Ok(false);
      }
      let jobs = plans
         .into_iter()
         .zip(data)
         .map(|(plan, bytes)| DecodeJob {
            plan,
            avc_config: Arc::clone(&self.config),
            samples: vec![SampleData::whole(bytes)],
         })
         .collect();
      decode_jobs_each(self.track, targets, (permit, jobs), options, stop, on_frame).await?;
      Ok(true)
   }
}
#[cfg(test)]
mod tests {
   use super::super::ThumbnailIndex;
   use super::*;
   use crate::decoders::h264::FrameToken;
   use crate::format::mp4::atoms::{Mp4Nav, read_box};
   use rstest::rstest;
   use std::time::Duration;

   fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
      let len = u32::try_from(body.len() + 8).unwrap();
      [&len.to_be_bytes()[..], kind, body].concat()
   }

   fn table(kind: &[u8; 4], values: &[u32]) -> Vec<u8> {
      mp4_box(
         kind,
         &values
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect::<Vec<_>>(),
      )
   }

   const FIXTURE_SAMPLE_COUNT: u32 = 8192;
   const TIMING: &[u32] = &[0, 1, FIXTURE_SAMPLE_COUNT, 40];

   fn moov(bytes: &[u8]) -> &[u8] {
      &bytes[..read_box(bytes, 0).unwrap().total_size]
   }

   fn full_index(bytes: &[u8]) -> ThumbnailIndex {
      ThumbnailIndex::from_moov(moov(bytes), 0).unwrap()
   }

   fn first_keyframe(index: &ThumbnailIndex) -> u32 {
      let (targets, _) = index.keyframe_plans(&[Duration::ZERO]).unwrap();
      targets[0].sample_index
   }

   fn partial_index(bytes: &[u8], end: usize) -> Option<SparseKeyframeIndex> {
      SparseKeyframeIndex::probe_prefix(&bytes[..end], bytes.len() as u64)
         .unwrap()
         .2
   }

   // The sample size and offset tables extend well beyond the prefix.
   fn file() -> Vec<u8> {
      fixture_with(false, TIMING, &[], &[])
   }

   fn fixture_with(
      audio_first: bool,
      timing: &[u32],
      extra_tables: &[Vec<u8>],
      track_suffix: &[u8],
   ) -> Vec<u8> {
      let count = FIXTURE_SAMPLE_COUNT;
      let fixture = include_bytes!("../../../../tests/fixtures/bframes_video.mp4");
      let track = fixture.nav(&[*b"moov", *b"trak"]).unwrap();
      let mdia = track.nav(&[*b"mdia"]).unwrap();
      let stsd = mdia.nav(&[*b"minf", *b"stbl", *b"stsd"]).unwrap();
      let mut sizes = vec![0, 0, count];
      sizes.resize(count as usize + 3, 10);
      let extra_bytes = extra_tables.iter().map(Vec::len).sum::<usize>() + track_suffix.len();
      let data_start = 100_000 + u32::try_from(extra_bytes).unwrap();
      let mut offsets = vec![0, count];
      offsets.extend((0..count).map(|i| data_start + 10 * i));
      let mut boxes = vec![
         mp4_box(b"stsd", stsd),
         table(b"stts", timing),
         table(b"stss", &[0, 3, 1, 26, 5001]),
      ];
      boxes.extend_from_slice(extra_tables);
      boxes.extend([
         table(b"stsc", &[0, 1, 1, 1, 1]),
         table(b"stsz", &sizes),
         table(b"stco", &offsets),
      ]);
      let stbl = mp4_box(b"stbl", &boxes.concat());
      let media = mp4_box(
         b"mdia",
         &[
            table(b"mdhd", &[0, 0, 0, 1000, count * 40, 0]),
            mp4_box(b"hdlr", mdia.nav(&[*b"hdlr"]).unwrap()),
            mp4_box(b"minf", &stbl),
         ]
         .concat(),
      );
      let tkhd = mp4_box(b"tkhd", track.nav(&[*b"tkhd"]).unwrap());
      let mut tracks = Vec::new();
      if audio_first {
         let mut handler = mdia.nav(&[*b"hdlr"]).unwrap().to_vec();
         handler[8..12].copy_from_slice(b"soun");
         tracks.extend(mp4_box(
            b"trak",
            &mp4_box(b"mdia", &mp4_box(b"hdlr", &handler)),
         ));
      }
      tracks.extend(mp4_box(
         b"trak",
         &[tkhd.as_slice(), media.as_slice(), track_suffix].concat(),
      ));
      let mut bytes = mp4_box(b"moov", &tracks);
      assert_eq!(read_box(&bytes, 0).unwrap().total_size, bytes.len());
      bytes.resize((data_start + 100_000) as usize, 0);
      bytes
   }

   #[rstest]
   #[case::fixed(false, TIMING, &[201000, 1000, 0, 999, 2000], [2, 2, 1])]
   #[case::variable_after_audio(true, &[0, 3, 25, 50, 25, 30, 8142, 40],
      &[0, 999, 1000, 1249, 1250, 200000, 327679], [4, 1, 2])]
   fn sparse_and_full_indexes_select_the_same_keyframes(
      #[case] audio_first: bool,
      #[case] timing: &[u32],
      #[case] times_ms: &[u64],
      #[case] counts: [usize; 3],
   ) {
      let bytes = fixture_with(audio_first, timing, &[], &[]);
      let sparse = SparseKeyframeIndex::from_prefix(&bytes[..16384], bytes.len() as u64).unwrap();
      assert_eq!(sparse.duration(), Duration::from_millis(327680));
      assert_eq!(sparse.frame_rate(), (25, 1));
      let times: Vec<_> = times_ms
         .iter()
         .copied()
         .map(Duration::from_millis)
         .collect();
      let (targets, plans) = full_index(&bytes).keyframe_plans(&times).unwrap();
      assert_eq!(targets.len(), times.len());
      for (time, target) in times.into_iter().zip(targets) {
         assert_eq!(
            sparse.sample(time),
            Some((target.sample_index, target.presentation_tick))
         );
      }
      assert_eq!(plans.len(), counts.len());
      for (plan, (sample, count)) in plans.iter().zip([1, 26, 5001].into_iter().zip(counts)) {
         assert_eq!(
            (plan.gop.start_sample, plan.gop.end_sample),
            (sample, sample)
         );
         assert_eq!(plan.wanted, [(FrameToken::new(0), count)]);
      }
   }

   #[test]
   fn sparse_ranges_validate_sizes_and_offsets() {
      let bytes = file();
      let sparse = SparseKeyframeIndex::from_prefix(&bytes[..16384], bytes.len() as u64).unwrap();
      let unique = [1, 26, 5001];
      let ranges = sparse.table_ranges(&unique);
      assert!(ranges.iter().map(|r| r.end - r.start).sum::<u64>() <= 40);
      let mut parts: Vec<_> = ranges
         .iter()
         .map(|r| bytes[r.start as usize..r.end as usize].to_vec())
         .collect();
      assert_eq!(
         sparse.sample_ranges(&parts, &unique).unwrap(),
         [100000..100010, 100250..100260, 150000..150010]
      );
      parts[0] = u32::MAX.to_be_bytes().to_vec();
      assert!(sparse.sample_ranges(&parts, &unique).is_none());
      assert!(sparse.sample_ranges(&[], &unique).is_none());
   }

   fn earlier_stco() -> Vec<u8> {
      let mut offsets = vec![0, FIXTURE_SAMPLE_COUNT];
      offsets.extend((0..FIXTURE_SAMPLE_COUNT).map(|i| 110_000 + 10 * i));
      table(b"stco", &offsets)
   }

   fn edit_list(media_time: u32) -> Vec<u8> {
      mp4_box(
         b"edts",
         &table(b"elst", &[0, 1, 1000, media_time, 0x0001_0000]),
      )
   }

   #[rstest]
   #[case::hidden_edit(true, false, 26)]
   #[case::earlier_stco(false, true, 1)]
   #[case::both(true, true, 26)]
   fn keeps_track_metadata_when_the_full_index_is_required(
      #[case] hidden_edit: bool,
      #[case] duplicate_stco: bool,
      #[case] expected_sample: u32,
   ) {
      let suffix = if hidden_edit {
         edit_list(1000)
      } else {
         Vec::new()
      };
      let tables = duplicate_stco
         .then(earlier_stco)
         .into_iter()
         .collect::<Vec<_>>();
      let bytes = fixture_with(false, TIMING, &tables, &suffix);
      let prefix = &bytes[..48 * 1024];
      let (duration, rate, sparse) =
         SparseKeyframeIndex::probe_prefix(prefix, bytes.len() as u64).unwrap();
      assert_eq!(duration, Duration::from_millis(327680));
      assert_eq!(rate, (25, 1));
      assert!(sparse.is_none());
      assert!(SparseKeyframeIndex::from_prefix(prefix, bytes.len() as u64).is_none());

      if hidden_edit {
         assert!(SparseKeyframeIndex::probe_prefix(moov(&bytes), bytes.len() as u64).is_none());
      }
      let full = full_index(&bytes);
      assert_eq!(first_keyframe(&full), expected_sample);
      if duplicate_stco {
         assert_eq!(full.tables.chunk_offsets[0], 110_000);
      }
   }

   #[rstest]
   #[case::zero_offset(edit_list(0))]
   #[case::empty(mp4_box(b"edts", &[]))]
   #[case::incomplete_child(mp4_box(b"edts", &[0, 0, 0, 16, b'e', b'l', b's', b't']))]
   fn only_the_first_complete_edit_box_matters(#[case] first: Vec<u8>) {
      let second = edit_list(1000);
      let suffix = [first, second.clone()].concat();
      let bytes = fixture_with(false, TIMING, &[], &suffix);
      let size = bytes.len() as u64;
      let end = moov(&bytes).len();
      let cut = end - second.len();
      let probe = |n| SparseKeyframeIndex::probe_prefix(&bytes[..n], size).unwrap();

      let (duration, rate, sparse) = probe(cut - 1);
      assert!(sparse.is_none());
      let partial = probe(cut).2.unwrap();
      assert_eq!((partial.duration(), partial.frame_rate()), (duration, rate));
      let full = full_index(&bytes);
      assert_eq!(full.track.presentation_offset, 0);
      assert_eq!(
         partial.track.presentation_offset,
         full.track.presentation_offset
      );
      assert_eq!(
         partial.sample(Duration::ZERO).unwrap().0,
         first_keyframe(&full)
      );
   }

   #[rstest]
   #[case::free(b"free")]
   #[case::skip(b"skip")]
   #[case::user_data(b"udta")]
   #[case::unknown(b"zzzz")]
   fn a_terminal_sibling_rules_out_a_hidden_edit(
      #[case] kind: &[u8; 4],
      #[values(false, true)] extended: bool,
   ) {
      // An edit nested inside a different box is not an edit of this track.
      let edit = edit_list(1000);
      let suffix = if extended {
         let total = (16 + edit.len() as u64).to_be_bytes();
         [&1u32.to_be_bytes()[..], kind, &total, &edit].concat()
      } else {
         mp4_box(kind, &edit)
      };
      let bytes = fixture_with(false, TIMING, &[], &suffix);
      let end = moov(&bytes).len();
      let cut = end - edit.len();
      let probe = |n| SparseKeyframeIndex::probe_prefix(&bytes[..n], bytes.len() as u64).unwrap();
      assert!(probe(cut - 1).2.is_none());
      let (duration, rate, partial) = probe(cut);
      assert_eq!(duration, Duration::from_millis(327680));
      assert_eq!(rate, (25, 1));
      assert_eq!(first_keyframe(&full_index(&bytes)), 1);
      assert_eq!(partial.unwrap().sample(Duration::ZERO).unwrap().0, 1);

      let conflict = fixture_with(false, TIMING, &[earlier_stco()], &suffix);
      let cut = moov(&conflict).len() - edit.len();
      assert!(partial_index(&conflict, cut).is_none());
   }

   #[rstest]
   #[case::terminal_edit(Vec::new())]
   #[case::room_for_edit(mp4_box(b"free", &[0; 32]))]
   fn a_direct_edit_still_requires_the_full_index(#[case] preceding: Vec<u8>) {
      let suffix = [preceding, edit_list(1000)].concat();
      let bytes = fixture_with(false, TIMING, &[], &suffix);
      let end = moov(&bytes).len();
      let cut = end - suffix.len() + 8;
      let probe = |n| SparseKeyframeIndex::probe_prefix(&bytes[..n], bytes.len() as u64);
      assert!(probe(cut).unwrap().2.is_none());
      assert!(probe(end - 1).unwrap().2.is_none());
      assert!(probe(end).is_none());
      assert_eq!(first_keyframe(&full_index(&bytes)), 26);
   }

   #[rstest]
   #[case::zero(0, false)]
   #[case::too_small(7, false)]
   #[case::overrun(41, false)]
   #[case::invalid_extended(15, true)]
   #[case::overflow(u64::MAX, true)]
   fn an_invalid_tail_does_not_prove_the_absence_of_edits(
      #[case] size: u64,
      #[case] extended: bool,
   ) {
      let mut suffix = mp4_box(b"free", &[0; 32]);
      if extended {
         suffix[..4].copy_from_slice(&1u32.to_be_bytes());
         suffix[8..16].copy_from_slice(&size.to_be_bytes());
      } else {
         suffix[..4].copy_from_slice(&u32::try_from(size).unwrap().to_be_bytes());
      }
      let bytes = fixture_with(false, TIMING, &[], &suffix);
      let cut = moov(&bytes).len() - suffix.len() + 16;
      assert!(partial_index(&bytes, cut).is_none());
   }

   #[rstest]
   #[case::two_boxes(mp4_box(b"free", &[]))]
   #[case::three_boxes([mp4_box(b"free", &[]), mp4_box(b"skip", &[])].concat())]
   fn every_trailing_header_must_rule_out_an_edit(#[case] preceding: Vec<u8>) {
      let suffix = [preceding, mp4_box(b"free", &[0; 32])].concat();
      let mut bytes = fixture_with(false, TIMING, &[], &suffix);
      let cut = moov(&bytes).len() - 32;
      assert!(partial_index(&bytes, cut - 1).is_none());
      assert!(partial_index(&bytes, cut).is_some());

      bytes[cut - 8..cut - 4].fill(0);
      assert!(partial_index(&bytes, cut).is_none());
   }

   #[test]
   fn needs_the_full_index_if_the_first_edit_may_be_hidden() {
      let bytes = fixture_with(false, TIMING, &[], &mp4_box(b"free", &[]));
      assert!(partial_index(&bytes, 16 * 1024).is_none());
      assert!(SparseKeyframeIndex::from_prefix(moov(&bytes), bytes.len() as u64).is_some());
   }

   #[test]
   fn uses_the_stco_after_sizes_even_with_an_earlier_co64() {
      let mut offsets = vec![0, FIXTURE_SAMPLE_COUNT];
      offsets.extend((0..FIXTURE_SAMPLE_COUNT).flat_map(|i| [0, 170_000 + 10 * i]));
      let co64 = table(b"co64", &offsets);
      let expected_start = 100_000 + co64.len() as u64;
      let bytes = fixture_with(false, TIMING, &[co64], &[]);
      let sparse =
         SparseKeyframeIndex::from_prefix(&bytes[..68 * 1024], bytes.len() as u64).unwrap();
      let parts: Vec<_> = sparse
         .table_ranges(&[1])
         .into_iter()
         .map(|range| bytes[range.start as usize..range.end as usize].to_vec())
         .collect();
      let ranges = sparse.sample_ranges(&parts, &[1]).unwrap();
      assert_eq!(ranges.len(), 1);
      assert_eq!(ranges[0], expected_start..expected_start + 10);
   }

   #[rstest]
   #[case::ctts(Some(table(b"ctts", &[0, 1, FIXTURE_SAMPLE_COUNT, 0])))]
   #[case::multiple_chunk_mappings(Some(table(b"stsc", &[0, 2, 1, 1, 1, 2, 1, 1])))]
   #[case::missing_track_header(None)]
   fn a_new_fallback_does_not_skip_existing_validation(
      #[case] table_override: Option<Vec<u8>>,
      #[values(false, true)] hidden_edit: bool,
   ) {
      let mut tables = (!hidden_edit)
         .then(earlier_stco)
         .into_iter()
         .collect::<Vec<_>>();
      let suffix = if hidden_edit {
         edit_list(1000)
      } else {
         Vec::new()
      };
      if let Some(extra) = &table_override {
         tables.insert(0, extra.clone());
      }
      let mut bytes = fixture_with(false, TIMING, &tables, &suffix);
      if table_override.is_none() {
         let start = bytes.windows(4).position(|kind| kind == b"tkhd").unwrap();
         bytes[start..start + 4].copy_from_slice(b"free");
      }
      assert!(SparseKeyframeIndex::probe_prefix(&bytes[..48 * 1024], bytes.len() as u64).is_none());
   }

   #[rstest]
   #[case::multiple_samples(b"stsc", 20, 2)]
   #[case::truncated_timing(b"stts", 12, 2)]
   #[case::out_of_bounds_sync_sample(b"stss", 24, FIXTURE_SAMPLE_COUNT + 1)]
   #[case::bad_sample_count(b"stsz", 16, 1)]
   #[case::bad_size(b"stbl", 0, u32::MAX)]
   fn sparse_index_declines_unsupported_tables(
      #[case] name: &[u8; 4],
      #[case] offset: usize,
      #[case] value: u32,
   ) {
      let mut bytes = file();
      let tag = bytes.windows(4).position(|k| k == name).unwrap();
      let i = tag - 4 + offset;
      bytes[i..i + 4].copy_from_slice(&value.to_be_bytes());
      assert_eq!(&bytes[tag..tag + 4], name);
      assert!(SparseKeyframeIndex::from_prefix(&bytes[..16384], bytes.len() as u64).is_none());
   }

   #[test]
   fn sparse_index_declines_reordered_or_short_video() {
      let bframes = include_bytes!("../../../../tests/fixtures/bframes_video.mp4");
      assert!(SparseKeyframeIndex::from_prefix(bframes, bframes.len() as u64).is_none());
      let bytes = file();
      assert!(SparseKeyframeIndex::from_prefix(&bytes[..128], bytes.len() as u64).is_none());
   }

   #[tokio::test]
   async fn unsupported_range_reads_fall_back_but_cancellation_does_not() {
      let bytes = file();
      let index = SparseKeyframeIndex::from_prefix(&bytes[..16384], bytes.len() as u64).unwrap();
      let reader = super::super::native_test_cases::InMemoryReader(bytes);
      let attempt = |cancelled, timestamps| {
         index.try_keyframes_each(
            &reader,
            timestamps,
            ThumbnailOptions::default(),
            Arc::new(AtomicBool::new(cancelled)),
            |_, _| panic!("no frame should be emitted"),
         )
      };
      assert!(!attempt(false, &[Duration::ZERO]).await.unwrap());
      for timestamps in [
         &[Duration::ZERO][..],
         &[Duration::ZERO; 65],
         &[index.duration()],
      ] {
         assert!(matches!(
            attempt(true, timestamps).await,
            Err(MediaParserError::Cancelled)
         ));
      }
   }
}

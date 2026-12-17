//! Indexed keyframe reads for fast-start files with one sample per chunk.

use super::{
   DecodeJob, ExactTarget, Gop, ThumbnailOptions, VideoTrack, decode_jobs_each, extraction_permit,
   parse_avc_descriptions,
};
use crate::decoders::h264::{AvcConfig, FrameToken};
use crate::format::mp4::atoms::{
   Mp4Nav, duration_to_ticks, parse_hdlr, parse_mdhd, parse_stsc, parse_stss, parse_tkhd,
   prefix_payload, stts_duration_ticks, stts_frame_rate, stts_sample_count, sync_sample_times,
   ticks_to_duration, track_presentation_offset,
};
use crate::format::mp4::sample_io::SampleData;
use crate::helpers::read_u32_be;
use crate::{Frame, MediaParserError, Result, StreamReader};
use std::collections::BTreeMap;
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
      let moov = prefix_payload(prefix, 0..size, b"moov")?;
      let available = |range: Range<u64>| {
         let start = usize::try_from(range.start).ok()?;
         let end = usize::try_from(range.end).unwrap_or(usize::MAX);
         prefix.get(start..end.min(prefix.len()))
      };
      let mut next = moov.start;
      let (track, mdia) = loop {
         let trak = prefix_payload(prefix, next..moov.end, b"trak")?;
         let mdia = prefix_payload(prefix, trak.clone(), b"mdia")?;
         if parse_hdlr(available(mdia.clone())?.nav(&[*b"hdlr"])?)? == *b"vide" {
            break (available(trak)?, mdia);
         }
         next = trak.end;
      };
      let minf = prefix_payload(prefix, mdia.clone(), b"minf")?;
      let stbl = prefix_payload(prefix, minf, b"stbl")?;
      let stsz = prefix_payload(prefix, stbl.clone(), b"stsz")?;
      let mdia = available(mdia)?;
      let tables = available(stbl.clone())?;
      let header = available(stsz.clone())?;
      let mdhd = parse_mdhd(mdia.nav(&[*b"mdhd"])?)?;
      let stts = tables.nav(&[*b"stts"])?;
      let chunks = parse_stsc(tables.nav(&[*b"stsc"])?)?;
      let sync = parse_stss(tables.nav(&[*b"stss"])?)?;
      let count = stts_sample_count(stts)?;
      let table_bytes = 4 * u64::from(count);
      let duration = stts_duration_ticks(stts)?;
      // The last two children must be parallel stsz and stco tables. Check
      // the remote stco header together with the selected table entries.
      if track_presentation_offset(track) != 0
         || mdhd.timescale == 0
         || mdhd.duration != duration
         || duration == 0
         || read_u32_be(stts, 0)? != 0
         || tables.nav(&[*b"ctts"]).is_some()
         || chunks.len() != 1
         || chunks[0].first_chunk != 1
         || chunks[0].samples_per_chunk != 1
         || chunks[0].sample_description_index != 1
         || sync.first() != Some(&1)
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
      Some(Self {
         track: VideoTrack {
            id: parse_tkhd(track.nav(&[*b"tkhd"])?)?.id,
            timescale: mdhd.timescale,
            duration,
            presentation_offset: 0,
         },
         config,
         sync: sync_sample_times(stts, &sync)?,
         count,
         frame_rate: stts_frame_rate(stts, mdhd.timescale)?,
         sizes: stsz.start + 12,
         stco: stsz.end,
         media: moov.end..size,
      })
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
      if timestamps.is_empty() {
         return Ok(true);
      }
      if timestamps.len() > 64 {
         return Ok(false);
      }
      let mut counts = BTreeMap::new();
      let mut targets = Vec::with_capacity(timestamps.len());
      for &time in timestamps {
         let Some((sample, presentation_tick)) = self.sample(time) else {
            return Ok(false);
         };
         *counts.entry(sample).or_insert(0) += 1;
         targets.push(ExactTarget {
            gop: Gop {
               start_sample: sample,
               end_sample: sample,
            },
            sample_index: sample,
            presentation_tick,
            token: FrameToken::new(0),
         });
      }
      let samples: Vec<_> = counts.keys().copied().collect();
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
      let jobs = counts
         .into_iter()
         .zip(data)
         .map(|((sample, count), bytes)| DecodeJob {
            gop: Gop {
               start_sample: sample,
               end_sample: sample,
            },
            avc_config: Arc::clone(&self.config),
            samples: vec![SampleData::whole(bytes)],
            tokens: vec![FrameToken::new(0)],
            wanted: vec![(FrameToken::new(0), count)],
         })
         .collect();
      decode_jobs_each(self.track, targets, (permit, jobs), options, stop, on_frame).await?;
      Ok(true)
   }
}
#[cfg(test)]
mod tests {
   use super::*;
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

   // The sample size and offset tables extend well beyond the prefix.
   fn file() -> Vec<u8> {
      fixture(false, &[0, 1, 8192, 40])
   }

   fn fixture(audio_first: bool, timing: &[u32]) -> Vec<u8> {
      const COUNT: u32 = 8192;
      let fixture = include_bytes!("../../../../tests/fixtures/bframes_video.mp4");
      let track = fixture.nav(&[*b"moov", *b"trak"]).unwrap();
      let mdia = track.nav(&[*b"mdia"]).unwrap();
      let stsd = mdia.nav(&[*b"minf", *b"stbl", *b"stsd"]).unwrap();
      let mut sizes = vec![0, 0, COUNT];
      sizes.resize(COUNT as usize + 3, 10);
      let mut offsets = vec![0, COUNT];
      offsets.extend((0..COUNT).map(|i| 100_000 + 10 * i));
      let stbl = mp4_box(
         b"stbl",
         &[
            mp4_box(b"stsd", stsd),
            table(b"stts", timing),
            table(b"stss", &[0, 3, 1, 26, 5001]),
            table(b"stsc", &[0, 1, 1, 1, 1]),
            table(b"stsz", &sizes),
            table(b"stco", &offsets),
         ]
         .concat(),
      );
      let media = mp4_box(
         b"mdia",
         &[
            table(b"mdhd", &[0, 0, 0, 1000, COUNT * 40, 0]),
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
      tracks.extend(mp4_box(b"trak", &[tkhd, media].concat()));
      let mut bytes = mp4_box(b"moov", &tracks);
      assert_eq!(read_box(&bytes, 0).unwrap().total_size, bytes.len());
      bytes.resize(200_000, 0);
      bytes
   }

   #[test]
   fn sparse_ranges_select_the_same_sync_samples_as_the_full_index() {
      let bytes = file();
      let full = super::super::ThumbnailIndex::from_moov(
         &bytes[..read_box(&bytes, 0).unwrap().total_size],
         0,
      )
      .unwrap();
      let sparse = SparseKeyframeIndex::from_prefix(&bytes[..16384], bytes.len() as u64).unwrap();
      assert_eq!(sparse.duration(), Duration::from_millis(327680));
      assert_eq!(sparse.frame_rate(), (25, 1));
      let times = [201000, 1000, 0, 999, 2000].map(Duration::from_millis);
      let (targets, _) = full.keyframe_plans(&times).unwrap();
      let samples = times.map(|t| sparse.sample(t).unwrap());
      assert_eq!(
         samples.to_vec(),
         targets
            .iter()
            .map(|t| (t.sample_index, t.presentation_tick))
            .collect::<Vec<_>>()
      );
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

   #[test]
   fn sparse_index_follows_variable_sample_times_after_an_audio_track() {
      let bytes = fixture(true, &[0, 3, 25, 50, 25, 30, 8142, 40]);
      let full = super::super::ThumbnailIndex::from_moov(
         &bytes[..read_box(&bytes, 0).unwrap().total_size],
         0,
      )
      .unwrap();
      let sparse = SparseKeyframeIndex::from_prefix(&bytes[..16384], bytes.len() as u64).unwrap();
      let times = [0, 999, 1000, 1249, 1250, 200000, 327679].map(Duration::from_millis);
      let (targets, _) = full.keyframe_plans(&times).unwrap();
      assert_eq!(
         times.map(|t| sparse.sample(t).unwrap()).to_vec(),
         targets
            .iter()
            .map(|t| (t.sample_index, t.presentation_tick))
            .collect::<Vec<_>>()
      );
   }

   #[rstest]
   #[case::multiple_samples(b"stsc", 16, 2)]
   #[case::truncated_timing(b"stts", 8, 2)]
   #[case::out_of_bounds_sync_sample(b"stss", 20, 8193)]
   #[case::bad_sample_count(b"stsz", 12, 1)]
   #[case::bad_size(b"stbl", 0, u32::MAX)]
   fn sparse_index_declines_unsupported_tables(
      #[case] name: &[u8; 4],
      #[case] offset: usize,
      #[case] value: u32,
   ) {
      let mut bytes = file();
      let i = bytes.windows(4).position(|k| k == name).unwrap() + offset;
      bytes[i..i + 4].copy_from_slice(&value.to_be_bytes());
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
      let attempt = |cancelled| {
         index.try_keyframes_each(
            &reader,
            &[Duration::ZERO],
            ThumbnailOptions::default(),
            Arc::new(AtomicBool::new(cancelled)),
            |_, _| panic!("no frame should be emitted"),
         )
      };
      assert!(!attempt(false).await.unwrap());
      assert!(matches!(
         attempt(true).await,
         Err(MediaParserError::Cancelled)
      ));
   }
}

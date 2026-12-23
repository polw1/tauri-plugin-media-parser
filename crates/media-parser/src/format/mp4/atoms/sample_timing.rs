//! MP4 sample timing and presentation-order calculations.

use super::budget::{RetainedBudget, TableParseError, TableResult, budgeted_vec};
use super::nav::Mp4Nav;
use super::samples::table_entries;
use crate::helpers::{read_u32_be, read_u64_be};
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub(in crate::format::mp4) struct TimeToSampleEntry {
   pub sample_count: u32,
   pub sample_delta: u32,
}

#[derive(Clone, Debug)]
pub(in crate::format::mp4) struct SampleTimingTable {
   entries: Vec<TimeToSampleEntry>,
   sample_count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::format::mp4) struct SampleTiming {
   pub sample_index: u32,
   pub start_tick: u64,
   pub duration_ticks: u64,
}

impl SampleTimingTable {
   pub(in crate::format::mp4) fn parse(
      stts: &[u8],
      budget: &mut RetainedBudget,
   ) -> TableResult<Self> {
      let entry_count = usize::try_from(
         read_u32_be(stts, 4).ok_or(TableParseError::Invalid("malformed stts table"))?,
      )
      .map_err(|_| TableParseError::BudgetExceeded)?;

      let expected_len = entry_count
         .checked_mul(8)
         .and_then(|bytes| bytes.checked_add(8))
         .ok_or(TableParseError::Invalid("malformed stts table"))?;
      if expected_len != stts.len() {
         return Err(TableParseError::Invalid("malformed stts table"));
      }

      let mut entries = budgeted_vec(entry_count, budget)?;

      let mut sample_count = 0u32;
      for index in 0..entry_count {
         let offset = 8 + index * 8;
         let entry = TimeToSampleEntry {
            sample_count: read_u32_be(stts, offset)
               .ok_or(TableParseError::Invalid("malformed stts entry"))?,
            sample_delta: read_u32_be(stts, offset + 4)
               .ok_or(TableParseError::Invalid("malformed stts entry"))?,
         };
         if entry.sample_count == 0 {
            return Err(TableParseError::Invalid("zero stts sample count"));
         }
         // Capping the running sample count at `u32::MAX` also bounds any total
         // duration this table can express: the largest reachable sum is
         // `u32::MAX * u32::MAX`, which still fits `u64`. A separate duration
         // accumulator would therefore be arithmetic that can never fail.
         sample_count = sample_count
            .checked_add(entry.sample_count)
            .ok_or(TableParseError::Invalid("stts sample count overflow"))?;
         entries.push(entry);
      }

      Ok(Self {
         entries,
         sample_count,
      })
   }

   #[cfg(test)]
   pub(in crate::format::mp4) fn entries(&self) -> &[TimeToSampleEntry] {
      &self.entries
   }

   #[cfg(test)]
   pub(in crate::format::mp4) fn entries_capacity(&self) -> usize {
      self.entries.capacity()
   }

   pub(in crate::format::mp4) fn sample_count(&self) -> u32 {
      self.sample_count
   }

   pub(in crate::format::mp4) fn iter(&self) -> SampleTimingIter<'_> {
      SampleTimingIter {
         entries: self.entries.iter(),
         current_entry: None,
         remaining_in_entry: 0,
         remaining_samples: self.sample_count,
         next_sample_index: 1,
         next_start_tick: 0,
      }
   }
}

pub(in crate::format::mp4) struct SampleTimingIter<'a> {
   entries: std::slice::Iter<'a, TimeToSampleEntry>,
   current_entry: Option<TimeToSampleEntry>,
   remaining_in_entry: u32,
   remaining_samples: u32,
   next_sample_index: u32,
   next_start_tick: u64,
}

impl Iterator for SampleTimingIter<'_> {
   type Item = SampleTiming;

   fn next(&mut self) -> Option<Self::Item> {
      if self.remaining_in_entry == 0 {
         self.current_entry = self.entries.next().copied();
         self.remaining_in_entry = self.current_entry?.sample_count;
      }
      let entry = self.current_entry?;
      let timing = SampleTiming {
         sample_index: self.next_sample_index,
         start_tick: self.next_start_tick,
         duration_ticks: u64::from(entry.sample_delta),
      };
      self.remaining_in_entry -= 1;
      self.remaining_samples -= 1;
      self.next_sample_index = self
         .next_sample_index
         .checked_add(1)
         .unwrap_or(self.next_sample_index);
      self.next_start_tick = self
         .next_start_tick
         .checked_add(u64::from(entry.sample_delta))
         .expect("validated stts duration fits u64");
      Some(timing)
   }

   fn size_hint(&self) -> (usize, Option<usize>) {
      let remaining = usize::try_from(self.remaining_samples).unwrap_or(usize::MAX);
      (remaining, Some(remaining))
   }
}

impl ExactSizeIterator for SampleTimingIter<'_> {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositionOffset {
   pub sample_count: u32,
   pub sample_offset: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(any(test, h264_backend))]
pub struct SampleSelection {
   pub sample_index: u32,
   pub presentation_tick: u64,
}

#[cfg(any(test, h264_backend))]
const MAX_PRESENTATION_TIMELINE_BYTES: usize = 128 * 1024 * 1024;

#[cfg(any(test, h264_backend))]
// Both timelines hold one u32 sample index alongside each timing entry during construction.
fn timeline_sample_count_fits<T>(sample_count: usize) -> bool {
   let bytes_per_sample = size_of::<T>() + size_of::<u32>();
   sample_count != 0 && sample_count <= MAX_PRESENTATION_TIMELINE_BYTES / bytes_per_sample
}

/// Reusable presentation timestamps for a validated MP4 video sample table.
#[derive(Debug)]
#[cfg(any(test, h264_backend))]
pub struct PresentationTimeline {
   /// Signed presentation ticks in one-based MP4 sample order.
   ticks_by_sample: Vec<i128>,
   /// One-based sample indices ordered by `(presentation_tick, sample_index)`.
   samples_by_time: Vec<u32>,
}

#[cfg(any(test, h264_backend))]
impl PresentationTimeline {
   pub fn new(
      stts: &[u8],
      composition_offsets: Option<&[CompositionOffset]>,
      presentation_offset: i64,
      sample_count: u32,
   ) -> Option<Self> {
      let sample_count = usize::try_from(sample_count).ok()?;
      if !timeline_sample_count_fits::<i128>(sample_count)
         || composition_offsets
            .is_some_and(|offsets| offsets.iter().any(|entry| entry.sample_count == 0))
      {
         return None;
      }

      let mut ticks_by_sample = Vec::new();
      ticks_by_sample.try_reserve_exact(sample_count).ok()?;
      let mut samples_by_time = Vec::new();
      samples_by_time.try_reserve_exact(sample_count).ok()?;
      let mut walker = TimingWalker::new(stts, composition_offsets)?;

      loop {
         match walker.next_segment() {
            TimingStep::Segment(segment) => {
               for position in 0..segment.sample_count {
                  if ticks_by_sample.len() == sample_count {
                     return None;
                  }
                  let sample_index = segment.first_sample.checked_add(position)?;
                  let decode_tick = segment
                     .decode_tick
                     .checked_add(u64::from(position).checked_mul(segment.sample_delta)?)?;
                  let presentation_tick = i128::from(decode_tick)
                     .checked_add(i128::from(segment.composition_offset))?
                     .checked_sub(i128::from(presentation_offset))?;
                  ticks_by_sample.push(presentation_tick);
                  if u64::try_from(presentation_tick).is_ok() {
                     samples_by_time.push(sample_index);
                  } else if presentation_tick >= 0 {
                     return None;
                  }
               }
            }
            TimingStep::Exhausted => break,
            TimingStep::Invalid => return None,
         }
      }

      if walker.has_unconsumed_ctts() || ticks_by_sample.len() != sample_count {
         return None;
      }
      samples_by_time.sort_unstable_by_key(|sample_index| {
         let index = usize::try_from(*sample_index).expect("u32 fits usize") - 1;
         (ticks_by_sample[index], *sample_index)
      });
      Some(Self {
         ticks_by_sample,
         samples_by_time,
      })
   }

   pub fn select(&self, target_tick: u64) -> Option<SampleSelection> {
      let target = (i128::from(target_tick), u32::MAX);
      let upper = self.samples_by_time.partition_point(|sample_index| {
         let index = usize::try_from(*sample_index).expect("u32 fits usize") - 1;
         (self.ticks_by_sample[index], *sample_index) <= target
      });
      let sample_index = if upper == 0 {
         *self.samples_by_time.first()?
      } else {
         self.samples_by_time[upper - 1]
      };
      Some(SampleSelection {
         sample_index,
         presentation_tick: u64::try_from(self.tick(sample_index)?).ok()?,
      })
   }

   pub fn tick(&self, sample_index: u32) -> Option<i128> {
      let index = usize::try_from(sample_index).ok()?.checked_sub(1)?;
      self.ticks_by_sample.get(index).copied()
   }

   pub fn ticks_for_range(&self, start_sample: u32, end_sample: u32) -> Option<Vec<(u32, i128)>> {
      if start_sample > end_sample {
         return None;
      }
      let start = usize::try_from(start_sample).ok()?.checked_sub(1)?;
      let end = usize::try_from(end_sample).ok()?;
      let ticks = self.ticks_by_sample.get(start..end)?;
      let mut result = Vec::new();
      result.try_reserve_exact(ticks.len()).ok()?;
      for (offset, tick) in ticks.iter().copied().enumerate() {
         let sample_index = start_sample.checked_add(u32::try_from(offset).ok()?)?;
         result.push((sample_index, tick));
      }
      Some(result)
   }
}

#[cfg(any(test, h264_backend))]
pub fn parse_ctts(ctts: &[u8]) -> Option<Vec<CompositionOffset>> {
   let version = *ctts.first()?;
   if version > 1 {
      return None;
   }
   let entry_count = table_entries(ctts, 8)?;

   let mut offsets = Vec::new();
   offsets.try_reserve(entry_count).ok()?;
   for index in 0..entry_count {
      let offset = 8 + index * 8;
      let sample_count = read_u32_be(ctts, offset)?;
      if sample_count == 0 {
         return None;
      }
      let raw_offset = read_u32_be(ctts, offset + 4)?;
      offsets.push(CompositionOffset {
         sample_count,
         sample_offset: if version == 0 {
            i64::from(raw_offset)
         } else {
            i64::from(i32::from_be_bytes(raw_offset.to_be_bytes()))
         },
      });
   }
   Some(offsets)
}

/// One stts/ctts segment in decode order: `sample_count` samples starting at
/// `first_sample` that share one sample delta and one composition offset.
#[derive(Debug, Clone, Copy)]
#[cfg(any(test, h264_backend))]
struct TimingSegment {
   first_sample: u32,
   decode_tick: u64,
   sample_count: u32,
   sample_delta: u64,
   composition_offset: i64,
}

/// Result of advancing a [`TimingWalker`].
#[cfg(any(test, h264_backend))]
enum TimingStep {
   Segment(TimingSegment),
   /// All stts entries were consumed.
   Exhausted,
   /// The timing tables are malformed (zero count/delta, missing ctts entry,
   /// or tick overflow).
   Invalid,
}

/// Walks the stts/ctts sample timing tables segment by segment in decode
/// order, keeping the running sample index and decode tick.
#[cfg(any(test, h264_backend))]
struct TimingWalker<'a> {
   stts: &'a [u8],
   composition_offsets: Option<&'a [CompositionOffset]>,
   entry_count: usize,
   sample_index: u32,
   decode_tick: u64,
   stts_index: usize,
   stts_remaining: u32,
   sample_delta: u64,
   ctts_index: usize,
   ctts_remaining: u32,
   composition_offset: i64,
}

#[cfg(any(test, h264_backend))]
impl<'a> TimingWalker<'a> {
   fn new(stts: &'a [u8], composition_offsets: Option<&'a [CompositionOffset]>) -> Option<Self> {
      let entry_count = table_entries(stts, 8)?;
      Some(Self {
         stts,
         composition_offsets,
         entry_count,
         sample_index: 1,
         decode_tick: 0,
         stts_index: 0,
         stts_remaining: 0,
         sample_delta: 0,
         ctts_index: 0,
         ctts_remaining: 0,
         composition_offset: 0,
      })
   }

   fn next_segment(&mut self) -> TimingStep {
      if self.stts_remaining == 0 {
         if self.stts_index == self.entry_count {
            return TimingStep::Exhausted;
         }
         let offset = 8 + self.stts_index * 8;
         let (Some(remaining), Some(delta)) = (
            read_u32_be(self.stts, offset),
            read_u32_be(self.stts, offset + 4),
         ) else {
            return TimingStep::Invalid;
         };
         if remaining == 0 || delta == 0 {
            return TimingStep::Invalid;
         }
         self.stts_remaining = remaining;
         self.sample_delta = u64::from(delta);
         self.stts_index += 1;
      }

      if let Some(offsets) = self.composition_offsets {
         if self.ctts_remaining == 0 {
            let Some(entry) = offsets.get(self.ctts_index) else {
               return TimingStep::Invalid;
            };
            self.ctts_remaining = entry.sample_count;
            self.composition_offset = entry.sample_offset;
            self.ctts_index += 1;
         }
      } else {
         self.ctts_remaining = self.stts_remaining;
         self.composition_offset = 0;
      }

      let segment_count = self.stts_remaining.min(self.ctts_remaining);
      let segment = TimingSegment {
         first_sample: self.sample_index,
         decode_tick: self.decode_tick,
         sample_count: segment_count,
         sample_delta: self.sample_delta,
         composition_offset: self.composition_offset,
      };
      let advance = u64::from(segment_count)
         .checked_mul(self.sample_delta)
         .and_then(|duration| self.decode_tick.checked_add(duration))
         .and_then(|decode_tick| {
            self
               .sample_index
               .checked_add(segment_count)
               .map(|sample_index| (decode_tick, sample_index))
         });
      let Some((decode_tick, next_sample_index)) = advance else {
         return TimingStep::Invalid;
      };
      self.decode_tick = decode_tick;
      self.sample_index = next_sample_index;
      self.stts_remaining -= segment_count;
      self.ctts_remaining -= segment_count;
      TimingStep::Segment(segment)
   }

   /// Whether any ctts-described samples remain after the stts table ended.
   fn has_unconsumed_ctts(&self) -> bool {
      self.ctts_remaining != 0
         || self
            .composition_offsets
            .is_some_and(|offsets| self.ctts_index != offsets.len())
   }
}

/// Presentation times for just the sync samples of a track in decode order.
#[cfg(h264_backend)]
pub(in crate::format::mp4) fn sync_sample_times(
   stts: &[u8],
   stss: &[u8],
) -> Option<Vec<(u32, u64)>> {
   if !timeline_sample_count_fits::<(u32, u64)>(table_entries(stss, 4)?) {
      return None;
   }
   let sync = super::samples::parse_stss(stss)?;
   if sync.first() != Some(&1) {
      return None;
   }
   let mut walker = TimingWalker::new(stts, None)?;
   let mut times = Vec::new();
   times.try_reserve_exact(sync.len()).ok()?;
   loop {
      match walker.next_segment() {
         TimingStep::Segment(segment) => {
            while let Some(&sample) = sync.get(times.len()) {
               if sample >= walker.sample_index {
                  break;
               }
               let offset = u64::from(sample.checked_sub(segment.first_sample)?);
               times.push((sample, segment.decode_tick + offset * segment.sample_delta));
            }
         }
         TimingStep::Exhausted => return (times.len() == sync.len()).then_some(times),
         TimingStep::Invalid => return None,
      }
   }
}

/// Resolves the presentation offset an `edts`/`elst` applies to a track,
/// degrading to none for edit lists this parser does not model.
///
/// Only a single normal-rate segment maps to a scalar offset. A list with
/// several real segments can repeat, reorder or retime media, which one
/// offset cannot express — applying the first segment's `media_time` to the
/// whole timeline would silently misplace every later segment. Falling back
/// to zero instead leaves such a track behaving exactly like one carrying no
/// `edts` at all, which is the same degrade-rather-than-fail policy
/// `resolve_gop_color` applies to the colour hint.
///
/// The two-entry `empty edit + real edit` delay idiom is rejected by the same
/// rule even though it does reduce to a scalar: the real segment's
/// `media_time` minus the empty edit's `segment_duration`. That subtraction
/// needs a conversion this function cannot make, because `segment_duration`
/// counts in the `mvhd` timescale while `media_time` counts in the `mdhd` one
/// and only the track is in scope here. So a track delayed that way keeps a
/// zero offset and every sample lands earlier than authored, by the length of
/// the empty edit; modelling the idiom is left to a separate change.
pub fn track_presentation_offset(trak: &[u8]) -> i64 {
   first_edit_offset(trak).unwrap_or(0)
}

/// A complete first edts rules out later edits even when its offset defaults to zero.
pub(in crate::format::mp4) fn first_edit_offset(trak: &[u8]) -> Option<i64> {
   let elst = trak.nav(&[*b"edts"])?.nav(&[*b"elst"]);
   Some(elst.and_then(parse_elst_media_time).unwrap_or(0))
}

/// Reads the media time of an edit list, or `None` when the list is not a
/// single normal-rate segment. See [`track_presentation_offset`].
fn parse_elst_media_time(elst: &[u8]) -> Option<i64> {
   let version = *elst.first()?;
   let entry_size = match version {
      0 => 12usize,
      1 => 20usize,
      _ => return None,
   };
   if table_entries(elst, entry_size)? != 1 {
      return None;
   }

   let offset = 8;
   let (segment_duration, media_time, rate_offset) = if version == 0 {
      (
         u64::from(read_u32_be(elst, offset)?),
         i64::from(i32::from_be_bytes(
            read_u32_be(elst, offset + 4)?.to_be_bytes(),
         )),
         offset + 8,
      )
   } else {
      (
         read_u64_be(elst, offset)?,
         i64::from_be_bytes(read_u64_be(elst, offset + 8)?.to_be_bytes()),
         offset + 16,
      )
   };
   let media_rate = read_u32_be(elst, rate_offset)?;
   if segment_duration == 0 || media_rate != 0x0001_0000 || media_time < -1 {
      return None;
   }
   // An empty edit (media_time -1) only delays presentation; it does not shift
   // media timestamps, so it maps to no presentation offset.
   Some(media_time.max(0))
}

#[cfg(h264_backend)]
pub fn duration_to_ticks(duration: Duration, timescale: u32) -> u64 {
   let ticks = duration.as_nanos().saturating_mul(u128::from(timescale)) / 1_000_000_000;
   u64::try_from(ticks).unwrap_or(u64::MAX)
}

pub(in crate::format::mp4) fn stts_sample_count(stts: &[u8]) -> Option<u32> {
   let entry_count = table_entries(stts, 8)?;
   (0..entry_count).try_fold(0u32, |total, index| {
      total.checked_add(read_u32_be(stts, 8 + index * 8)?)
   })
}

/// Total duration in media ticks described by the stts table.
pub fn stts_duration_ticks(stts: &[u8]) -> Option<u64> {
   let entry_count = table_entries(stts, 8)?;
   (0..entry_count).try_fold(0u64, |total, index| {
      let count = u64::from(read_u32_be(stts, 8 + index * 8)?);
      let delta = u64::from(read_u32_be(stts, 8 + index * 8 + 4)?);
      total.checked_add(count.checked_mul(delta)?)
   })
}

/// Average FPS as a reduced numerator/denominator, sharing table validation
/// and accumulation with the sample count and duration helpers.
pub(in crate::format::mp4) fn stts_frame_rate(stts: &[u8], timescale: u32) -> Option<(u64, u64)> {
   if *stts.first()? != 0 {
      return None;
   }
   average_frame_rate(
      stts_sample_count(stts)?,
      stts_duration_ticks(stts)?,
      timescale,
   )
}

pub(in crate::format::mp4) fn average_frame_rate(
   samples: u32,
   ticks: u64,
   timescale: u32,
) -> Option<(u64, u64)> {
   if timescale == 0 || samples == 0 || ticks == 0 {
      return None;
   }
   // Both factors are u32, so the product fits u64 without rounding.
   let numerator = u64::from(samples) * u64::from(timescale);
   let (mut common_divisor, mut remainder) = (numerator, ticks);
   while remainder != 0 {
      (common_divisor, remainder) = (remainder, common_divisor % remainder);
   }
   Some((numerator / common_divisor, ticks / common_divisor))
}

pub fn ticks_to_duration(ticks: u64, timescale: u32) -> Duration {
   if timescale == 0 {
      return Duration::ZERO;
   }
   let nanos = u128::from(ticks).saturating_mul(1_000_000_000) / u128::from(timescale);
   Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::format::mp4::atoms::budget::RetainedBudget;
   use rstest::rstest;

   fn stts_entries(entries: &[(u32, u32)]) -> Vec<u8> {
      let mut bytes = vec![0; 8];
      bytes[4..8].copy_from_slice(&u32::try_from(entries.len()).unwrap().to_be_bytes());
      for (count, delta) in entries {
         bytes.extend_from_slice(&count.to_be_bytes());
         bytes.extend_from_slice(&delta.to_be_bytes());
      }
      bytes
   }

   fn stts(count: u32, delta: u32) -> Vec<u8> {
      stts_entries(&[(count, delta)])
   }

   fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
      let mut data = u32::try_from(payload.len() + 8)
         .unwrap()
         .to_be_bytes()
         .to_vec();
      data.extend_from_slice(fourcc);
      data.extend_from_slice(payload);
      data
   }

   /// Builds a version 0 `elst` payload from `(segment_duration, media_time)`
   /// pairs, all at normal rate.
   fn elst_payload(segments: &[(u32, i32)]) -> Vec<u8> {
      let mut payload = vec![0; 4];
      payload.extend_from_slice(&u32::try_from(segments.len()).unwrap().to_be_bytes());
      for (segment_duration, media_time) in segments {
         payload.extend_from_slice(&segment_duration.to_be_bytes());
         payload.extend_from_slice(&media_time.to_be_bytes());
         payload.extend_from_slice(&0x0001_0000u32.to_be_bytes());
      }
      payload
   }

   fn trak_with_edit_list(segments: &[(u32, i32)]) -> Vec<u8> {
      mp4_box(b"edts", &mp4_box(b"elst", &elst_payload(segments)))
   }

   #[test]
   fn compact_timing_retains_runs_and_expands_samples_lazily() {
      let mut budget = RetainedBudget::new(usize::MAX);
      let table = SampleTimingTable::parse(&stts(100_000, 1_000), &mut budget).unwrap();

      assert_eq!(table.entries().len(), 1);
      assert_eq!(
         budget.used_bytes(),
         table.entries.capacity() * std::mem::size_of::<TimeToSampleEntry>()
      );
      assert_eq!(table.sample_count(), 100_000);
      assert_eq!(
         table.iter().nth(2),
         Some(SampleTiming {
            sample_index: 3,
            start_tick: 2_000,
            duration_ticks: 1_000,
         })
      );
   }

   #[rstest]
   #[case::aggregate_sample_count_overflow(stts_entries(&[(u32::MAX, 1), (1, 1)]))]
   #[case::malformed_input(vec![0, 0, 0, 0, 0, 0, 0, 1])]
   fn compact_timing_reports_malformed_tables_as_invalid(#[case] stts: Vec<u8>) {
      let mut budget = RetainedBudget::new(usize::MAX);

      assert!(matches!(
         SampleTimingTable::parse(&stts, &mut budget),
         Err(TableParseError::Invalid(_))
      ));
   }

   #[test]
   fn compact_timing_keeps_committed_budget_between_parses() {
      let entry_bytes = std::mem::size_of::<TimeToSampleEntry>();
      let second_entry_count = 1_024usize;
      let mut budget = RetainedBudget::new(second_entry_count * entry_bytes);

      SampleTimingTable::parse(&stts(1, 1), &mut budget).unwrap();
      let first_charge = budget.used_bytes();
      let second_entries = vec![(1, 1); second_entry_count];
      assert!(matches!(
         SampleTimingTable::parse(&stts_entries(&second_entries), &mut budget),
         Err(TableParseError::BudgetExceeded)
      ));
      assert_eq!(budget.used_bytes(), first_charge);
   }

   #[test]
   fn compact_timing_does_not_refund_after_allocating_for_an_invalid_entry() {
      let entry_bytes = std::mem::size_of::<TimeToSampleEntry>();
      let mut budget = RetainedBudget::new(usize::MAX);

      assert!(matches!(
         SampleTimingTable::parse(&stts(0, 1), &mut budget),
         Err(TableParseError::Invalid(_))
      ));
      assert!(budget.used_bytes() >= entry_bytes);
   }

   #[test]
   fn compact_timing_allows_zero_sample_delta() {
      let mut budget = RetainedBudget::new(usize::MAX);
      let table = SampleTimingTable::parse(
         &stts_entries(&[(1, 1_000), (1, 0), (1, 1_000)]),
         &mut budget,
      )
      .expect("zero-duration subtitle samples are timing gaps");

      assert_eq!(table.sample_count(), 3);
      assert_eq!(
         table.iter().collect::<Vec<_>>(),
         vec![
            SampleTiming {
               sample_index: 1,
               start_tick: 0,
               duration_ticks: 1_000,
            },
            SampleTiming {
               sample_index: 2,
               start_tick: 1_000,
               duration_ticks: 0,
            },
            SampleTiming {
               sample_index: 3,
               start_tick: 1_000,
               duration_ticks: 1_000,
            },
         ]
      );
   }

   #[rstest]
   #[case::empty_edit(&[(1_000, -1)], Some(0))]
   #[case::multiple_edits(&[(1_000, 0), (1_000, 1_000)], None)]
   fn reads_edit_list_media_time_only_from_single_segment_lists(
      #[case] segments: &[(u32, i32)],
      #[case] media_time: Option<i64>,
   ) {
      assert_eq!(parse_elst_media_time(&elst_payload(segments)), media_time);
   }

   #[rstest]
   #[case::single_segment(trak_with_edit_list(&[(1_000, 512)]), 512)]
   #[case::several_segments(trak_with_edit_list(&[(1_000, 0), (1_000, 1_000)]), 0)]
   #[case::malformed(mp4_box(b"edts", &mp4_box(b"elst", &[0, 0])), 0)]
   #[case::no_edit_list(Vec::new(), 0)]
   fn track_presentation_offset_is_single_segment_media_time_or_zero(
      #[case] trak: Vec<u8>,
      #[case] presentation_offset: i64,
   ) {
      assert_eq!(track_presentation_offset(&trak), presentation_offset);
   }

   #[test]
   fn edit_list_media_time_defines_the_shared_cue_origin() {
      let trak = trak_with_edit_list(&[(1_000, 250)]);
      let presentation_offset = track_presentation_offset(&trak);
      let mut budget = RetainedBudget::new(usize::MAX);
      let timing = SampleTimingTable::parse(&stts(4, 100), &mut budget).unwrap();
      let fourth_sample = timing.iter().nth(3).unwrap();

      assert_eq!(presentation_offset, 250);
      assert_eq!(
         fourth_sample.start_tick - u64::try_from(presentation_offset).unwrap(),
         50
      );
      let thumbnail_timeline =
         PresentationTimeline::new(&stts(4, 100), None, presentation_offset, 4).unwrap();
      assert_eq!(thumbnail_timeline.tick(4), Some(50));
   }

   #[test]
   fn selects_sample_without_expanding_stts() {
      let timeline = PresentationTimeline::new(&stts(4, 1_000), None, 0, 4).unwrap();

      assert_eq!(
         timeline.select(2_500),
         Some(SampleSelection {
            sample_index: 3,
            presentation_tick: 2_000,
         })
      );
   }

   #[test]
   fn selects_sample_by_ctts_presentation_time() {
      let mut ctts = vec![0; 8];
      ctts[4..8].copy_from_slice(&3u32.to_be_bytes());
      for offset in [2_000u32, 3_000, 1_000] {
         ctts.extend_from_slice(&1u32.to_be_bytes());
         ctts.extend_from_slice(&offset.to_be_bytes());
      }
      let composition_offsets = parse_ctts(&ctts).unwrap();
      let timeline =
         PresentationTimeline::new(&stts(3, 1_000), Some(&composition_offsets), 2_000, 3).unwrap();

      assert_eq!(
         timeline.select(1_000),
         Some(SampleSelection {
            sample_index: 3,
            presentation_tick: 1_000,
         })
      );
   }

   #[rstest]
   #[case::at_first_tick(0, 2, 0)]
   #[case::after_first_tick(500, 2, 0)]
   #[case::at_reordered_tick(1_000, 1, 1_000)]
   #[case::after_reordered_tick(1_500, 1, 1_000)]
   #[case::at_equal_ticks(2_000, 5, 2_000)]
   #[case::after_equal_ticks(2_500, 5, 2_000)]
   #[case::far_past_last_tick(10_000, 5, 2_000)]
   fn presentation_timeline_handles_reordered_and_equal_ticks(
      #[case] target: u64,
      #[case] sample_index: u32,
      #[case] presentation_tick: u64,
   ) {
      let composition_offsets = vec![
         CompositionOffset {
            sample_count: 1,
            sample_offset: 2_000,
         },
         CompositionOffset {
            sample_count: 1,
            sample_offset: 0,
         },
         CompositionOffset {
            sample_count: 1,
            sample_offset: -2_000,
         },
         CompositionOffset {
            sample_count: 1,
            sample_offset: 0,
         },
         CompositionOffset {
            sample_count: 1,
            sample_offset: -1_000,
         },
      ];
      let timeline =
         PresentationTimeline::new(&stts(5, 1_000), Some(&composition_offsets), 1_000, 5).unwrap();

      assert_eq!(
         timeline.select(target),
         Some(SampleSelection {
            sample_index,
            presentation_tick,
         }),
         "target {target}"
      );
   }

   #[test]
   fn presentation_timeline_shifts_ticks_later_for_negative_offset() {
      let shifted = PresentationTimeline::new(&stts(5, 1_000), None, -1_000, 5).unwrap();
      assert_eq!(
         shifted.select(0),
         Some(SampleSelection {
            sample_index: 1,
            presentation_tick: 1_000,
         })
      );
   }

   #[rstest]
   #[case::whole_track(1, 3, Some(vec![(1, -1_500), (2, -500), (3, 500)]))]
   #[case::zero_start_sample(0, 1, None)]
   #[case::reversed_range(2, 1, None)]
   #[case::past_last_sample(1, 4, None)]
   fn presentation_timeline_returns_signed_ticks_only_for_valid_decode_order_ranges(
      #[case] start_sample: u32,
      #[case] end_sample: u32,
      #[case] ticks: Option<Vec<(u32, i128)>>,
   ) {
      let timeline = PresentationTimeline::new(&stts(3, 1_000), None, 1_500, 3).unwrap();

      assert_eq!(timeline.ticks_for_range(start_sample, end_sample), ticks);
   }

   #[test]
   fn presentation_timeline_preserves_signed_tick_of_a_single_sample() {
      let timeline = PresentationTimeline::new(&stts(3, 1_000), None, 1_500, 3).unwrap();

      assert_eq!(timeline.tick(2), Some(-500));
   }

   #[rstest]
   #[case::zero_sample_count(stts(0, 1), None, 1)]
   #[case::empty_stts_without_samples(Vec::new(), None, 0)]
   #[case::empty_stts_with_one_sample(Vec::new(), None, 1)]
   #[case::zero_sample_delta(stts(1, 0), None, 1)]
   #[case::ctts_shorter_than_stts(
      stts(2, 1),
      Some(vec![CompositionOffset {
         sample_count: 1,
         sample_offset: 0,
      }]),
      2,
   )]
   #[case::ctts_longer_than_stts(
      stts(1, 1),
      Some(vec![CompositionOffset {
         sample_count: 2,
         sample_offset: 0,
      }]),
      1,
   )]
   #[case::sample_count_beyond_stts(stts(1, 1), None, 2)]
   #[case::max_samples_over_storage_budget(stts(u32::MAX, u32::MAX), None, u32::MAX)]
   #[case::zero_sample_delta_over_two_samples(stts(2, 0), None, 2)]
   fn presentation_timeline_rejects_malformed_timing_tables(
      #[case] stts_table: Vec<u8>,
      #[case] composition_offsets: Option<Vec<CompositionOffset>>,
      #[case] sample_count: u32,
   ) {
      let timeline =
         PresentationTimeline::new(&stts_table, composition_offsets.as_deref(), 0, sample_count);

      assert!(timeline.is_none());
   }

   #[test]
   fn presentation_timeline_accepts_max_sample_delta() {
      assert!(PresentationTimeline::new(&stts(2, u32::MAX), None, 0, 2).is_some());
   }

   #[test]
   fn sparse_timeline_budget_includes_temporary_sync_samples() {
      let limit = MAX_PRESENTATION_TIMELINE_BYTES / (size_of::<u32>() + size_of::<(u32, u64)>());
      assert!(timeline_sample_count_fits::<(u32, u64)>(limit));
      assert!(!timeline_sample_count_fits::<(u32, u64)>(limit + 1));
   }

   fn max_presentation_timeline_samples() -> usize {
      let bytes_per_sample = std::mem::size_of::<i128>() + std::mem::size_of::<u32>();
      MAX_PRESENTATION_TIMELINE_BYTES / bytes_per_sample
   }

   #[rstest]
   #[case::no_samples(0, false)]
   #[case::max_samples(max_presentation_timeline_samples(), true)]
   #[case::one_past_max_samples(max_presentation_timeline_samples() + 1, false)]
   fn presentation_timeline_pins_the_storage_budget_boundary(
      #[case] sample_count: usize,
      #[case] fits: bool,
   ) {
      assert_eq!(timeline_sample_count_fits::<i128>(sample_count), fits);
   }

   #[rstest]
   #[case::two_runs(&[(3, 1_000), (2, 500)], 4_000)]
   #[case::max_count_and_delta(
      &[(u32::MAX, u32::MAX)],
      u64::from(u32::MAX) * u64::from(u32::MAX)
   )]
   fn sums_stts_duration_with_checked_arithmetic(
      #[case] entries: &[(u32, u32)],
      #[case] duration_ticks: u64,
   ) {
      assert_eq!(
         stts_duration_ticks(&stts_entries(entries)),
         Some(duration_ticks)
      );
   }

   #[test]
   fn frame_rate_preserves_large_exact_fractions() {
      let bytes = stts_entries(&[(u32::MAX - 1, 1), (1, 2)]);
      assert_eq!(
         stts_frame_rate(&bytes, u32::MAX),
         Some((18_446_744_065_119_617_025, 4_294_967_296))
      );
   }

   #[test]
   fn truncated_stts_has_no_sample_count_or_frame_rate() {
      let truncated = &stts(1, 40)[..12];
      assert_eq!(stts_sample_count(truncated), None);
      assert_eq!(stts_frame_rate(truncated, 1000), None);
   }

   #[test]
   fn parses_signed_ctts_v1_offsets() {
      let mut ctts = vec![1, 0, 0, 0, 0, 0, 0, 1];
      ctts.extend_from_slice(&2u32.to_be_bytes());
      ctts.extend_from_slice(&(-500i32).to_be_bytes());

      assert_eq!(
         parse_ctts(&ctts).unwrap(),
         vec![CompositionOffset {
            sample_count: 2,
            sample_offset: -500,
         }]
      );
   }
}

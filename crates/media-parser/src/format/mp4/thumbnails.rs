//! MP4 thumbnail extraction from H.264 video tracks.

mod sparse;
use super::INDEX_BUILD_PERMITS;
use super::atoms::{
   CompositionOffset, Mp4Nav, PresentationTimeline, SampleSizes, StscEntry, duration_to_ticks,
   find_and_read_moov_box, iter_boxes, nearest_sync_sample, next_sync_sample,
   parse_avc_config_checked, parse_chunk_offsets, parse_ctts, parse_hdlr, parse_mdhd,
   parse_moov_payload, parse_sample_sizes, parse_stsc, parse_stss, parse_tkhd,
   range_uses_description_index, sample_description_index, stts_duration_ticks, table_entries,
   ticks_to_duration, track_presentation_offset, validate_sample_tables,
};
#[cfg(test)]
use super::index_build_parallelism;
use super::sample_io::{SampleData, SampleReadBudget, SampleReadLimits, read_samples_coalesced};
use crate::decoders::h264::{
   AvcConfig, DecodeError, DecodedImage, FrameToken, H264DecodeBatch, JpegQuality, OutputBudget,
   ThumbnailSize, decode_native_frame_batches_to_jpeg, decode_native_frame_batches_to_jpeg_each,
};
use crate::errors::{MediaParserError, Result};
use crate::stream::StreamReader;
use crate::types::{Frame, PixelFormat};
pub use sparse::SparseKeyframeIndex;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, atomic::AtomicBool};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

// Native surfaces and retained compressed samples are memory-bound, unlike
// CPU-bound index builds. Keep their admission independent of core count and
// acquire before sample I/O so queued requests do not retain sample buffers.
const MAX_CONCURRENT_THUMBNAIL_EXTRACTIONS: usize = 2;
static EXTRACTION_PERMITS: LazyLock<Arc<Semaphore>> =
   LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_THUMBNAIL_EXTRACTIONS)));

pub const MAX_THUMBNAIL_OUTPUTS: usize = 4_096;
const MAX_SAMPLES_PER_THUMBNAIL_BATCH: usize = 16_384;
const THUMBNAIL_SAMPLE_READ_LIMITS: SampleReadLimits = SampleReadLimits {
   max_samples: MAX_SAMPLES_PER_THUMBNAIL_BATCH,
   max_sample_bytes: 64 * 1024 * 1024,
   max_logical_bytes: 128 * 1024 * 1024,
   max_physical_bytes: 128 * 1024 * 1024,
   max_regions: MAX_SAMPLES_PER_THUMBNAIL_BATCH,
   max_region_bytes: 64 * 1024 * 1024,
   max_coalesce_gap_bytes: 32 * 1024,
};

// Sample planning lets a lone sample form its own region without re-checking
// the region ceiling, so a per-sample ceiling above the per-region one would
// admit a region larger than max_region_bytes. The two literals happen to be
// equal today; this pins the order rather than the values.
const _: () = assert!(
   THUMBNAIL_SAMPLE_READ_LIMITS.max_sample_bytes <= THUMBNAIL_SAMPLE_READ_LIMITS.max_region_bytes
);

/// Encoding options for extracted thumbnails.
///
/// A struct rather than positional parameters because more knobs are expected
/// here (a target size, above all), and each one would otherwise have to be
/// threaded through five public entry points.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThumbnailOptions {
   /// JPEG quality of the encoded frames. Defaults to [`JpegQuality::DEFAULT`].
   pub quality: JpegQuality,
   /// Maximum output dimensions. Defaults to a 320×320 bounding box.
   pub size: ThumbnailSize,
   /// Maximum total bytes represented by returned JPEG payloads. `None`
   /// preserves the unbounded behavior for direct crate callers.
   pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
struct VideoTrack {
   id: u32,
   timescale: u32,
   duration: u64,
   presentation_offset: i64,
}

#[derive(Debug)]
struct VideoSampleTables {
   stts: Vec<u8>,
   composition_offsets: Option<Vec<CompositionOffset>>,
   sizes: SampleSizes,
   stsc: Vec<StscEntry>,
   chunk_offsets: Vec<u64>,
   sync_samples: Option<Vec<u32>>,
   avc_configs: Vec<Option<Arc<AvcConfig>>>,
}

/// Parsed MP4 video index that can be reused across thumbnail requests.
#[derive(Debug)]
pub struct ThumbnailIndex {
   track: VideoTrack,
   tables: VideoSampleTables,
   timeline: PresentationTimeline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Gop {
   start_sample: u32,
   end_sample: u32,
}

#[derive(Debug, Clone, Copy)]
struct ExactTarget {
   gop: Gop,
   sample_index: u32,
   presentation_tick: u64,
   token: FrameToken,
}

/// One decode unit: the samples of a single GOP plus the presentation-order
/// positions to keep as JPEG outputs.
#[derive(Debug)]
struct DecodeJob {
   gop: Gop,
   avc_config: Arc<AvcConfig>,
   samples: Vec<SampleData>,
   tokens: Vec<FrameToken>,
   wanted: Vec<(FrameToken, usize)>,
}

/// A planned decode job: the truncated GOP plus the presentation-order
/// positions of its targets within that range.
#[derive(Debug)]
struct JobPlan {
   gop: Gop,
   tokens: Vec<FrameToken>,
   wanted: Vec<(FrameToken, usize)>,
}

impl ThumbnailIndex {
   /// Reads and parses the selected video track's sample index.
   ///
   /// A `track_id` of `0` selects the first video track (`hdlr` = `vide`), in
   /// file order, that has `tkhd`, `mdhd`, and `stbl` boxes; [`Self::track_id`]
   /// reports the chosen id. An error while parsing that track's sample
   /// tables is returned without trying the next track, and the codec is
   /// validated only when frames are extracted.
   ///
   /// Reads the `moov` asynchronously, then builds its CPU-bound index on the
   /// blocking pool, limited to the process's available parallelism.
   pub async fn read(reader: &dyn StreamReader, track_id: u32) -> Result<Self> {
      let moov = find_and_read_moov_box(reader).await?;
      // Keep the permit until parsing finishes, even if the caller is aborted.
      let permit = Arc::clone(&INDEX_BUILD_PERMITS)
         .acquire_owned()
         .await
         .expect("the index-build semaphore is never closed");
      tokio::task::spawn_blocking(move || {
         let _permit = permit;
         Self::from_moov(&moov, track_id)
      })
      .await
      .map_err(|error| {
         MediaParserError::BlockingTask(format!("thumbnail index task failed: {error}"))
      })?
   }

   fn from_moov(moov: &[u8], track_id: u32) -> Result<Self> {
      let moov_payload = parse_moov_payload(moov)?;
      Self::from_moov_payload(moov_payload, track_id)
   }

   pub(super) fn from_moov_payload(moov_payload: &[u8], track_id: u32) -> Result<Self> {
      let (track, tables) = find_video_track(moov_payload, track_id)?.ok_or(
         MediaParserError::TrackNotFound(if track_id == 0 { 1 } else { track_id }),
      )?;
      let timeline = PresentationTimeline::new(
         &tables.stts,
         tables.composition_offsets.as_deref(),
         track.presentation_offset,
         tables.sizes.sample_count,
      )
      .ok_or_else(|| {
         MediaParserError::InvalidFormat("invalid video presentation timeline".to_string())
      })?;
      Ok(Self {
         track,
         tables,
         timeline,
      })
   }

   /// Returns the concrete MP4 track selected by this index.
   pub fn track_id(&self) -> u32 {
      self.track.id
   }

   /// Extracts exact frames while reusing the parsed index.
   pub async fn frames(
      &self,
      reader: &dyn StreamReader,
      timestamps: &[Duration],
      options: ThumbnailOptions,
   ) -> Result<Vec<Frame>> {
      let (targets, plans) = self.exact_plans(timestamps)?;
      self
         .execute_job_plans(reader, targets, plans, options, "too many thumbnail GOPs")
         .await
   }

   /// Like [`Self::frames`], but hands each decoded frame to `on_frame` as
   /// soon as it is ready, with the positions in `timestamps` it answers.
   ///
   /// Frames arrive in GOP order and, within a GOP, in presentation order. If
   /// `on_frame` fails, decoding stops and that error is returned; frames
   /// already handed over stay valid.
   ///
   /// Setting `stop` cancels the extraction with [`MediaParserError::Cancelled`]:
   /// no sample is submitted, no decoder is opened or drained, and no frame is
   /// handed over after the decode worker sees it. A native call already in
   /// progress still finishes, so there is no bound on how soon that happens.
   /// Dropping the returned future does not stop the worker; only `stop` does.
   pub async fn frames_each(
      &self,
      reader: &dyn StreamReader,
      timestamps: &[Duration],
      options: ThumbnailOptions,
      stop: Arc<AtomicBool>,
      on_frame: impl FnMut(&[usize], Frame) -> Result<()> + Send + 'static,
   ) -> Result<()> {
      let (targets, plans) = self.exact_plans(timestamps)?;
      self
         .execute_job_plans_each(
            reader,
            targets,
            plans,
            options,
            "too many thumbnail GOPs",
            stop,
            on_frame,
         )
         .await
   }

   fn exact_plans(&self, timestamps: &[Duration]) -> Result<(Vec<ExactTarget>, Vec<JobPlan>)> {
      self.validate_timestamps(timestamps)?;
      let mut targets = timestamps
         .iter()
         .copied()
         .map(|timestamp| exact_target(&self.track, &self.tables, &self.timeline, timestamp))
         .collect::<Result<Vec<_>>>()?;
      let mut targets_by_gop = BTreeMap::<Gop, Vec<usize>>::new();
      for (index, target) in targets.iter().enumerate() {
         targets_by_gop.entry(target.gop).or_default().push(index);
      }
      let truncated_gops = truncate_and_validate_gops(targets_by_gop, &targets)?;

      let mut plans = Vec::new();
      plans
         .try_reserve(truncated_gops.len())
         .map_err(|_| MediaParserError::InvalidFormat("too many thumbnail GOPs".to_string()))?;
      for (gop, target_indices) in truncated_gops {
         plans.push(plan_gop_job(
            &self.timeline,
            gop,
            &target_indices,
            &mut targets,
         )?);
      }
      Ok((targets, plans))
   }

   async fn execute_job_plans(
      &self,
      reader: &dyn StreamReader,
      targets: Vec<ExactTarget>,
      plans: Vec<JobPlan>,
      options: ThumbnailOptions,
      reserve_error: &'static str,
   ) -> Result<Vec<Frame>> {
      let (permit, jobs) = load_decode_jobs(reader, plans, &self.tables, reserve_error).await?;
      let images = run_decode_jobs(
         Arc::clone(&permit),
         jobs,
         options.quality,
         options.size,
         options.max_output_bytes,
      )
      .await?;
      assemble_frames(&self.track, targets, images)
   }

   #[allow(clippy::too_many_arguments)] // The stop flag and consumer travel with the plans.
   async fn execute_job_plans_each(
      &self,
      reader: &dyn StreamReader,
      targets: Vec<ExactTarget>,
      plans: Vec<JobPlan>,
      options: ThumbnailOptions,
      reserve_error: &'static str,
      stop: Arc<AtomicBool>,
      on_frame: impl FnMut(&[usize], Frame) -> Result<()> + Send + 'static,
   ) -> Result<()> {
      let (permit, jobs) = load_decode_jobs(reader, plans, &self.tables, reserve_error).await?;
      decode_jobs_each(self.track, targets, (permit, jobs), options, stop, on_frame).await
   }

   /// Extracts the nearest preceding keyframe for each timestamp.
   pub async fn keyframes(
      &self,
      reader: &dyn StreamReader,
      timestamps: &[Duration],
      options: ThumbnailOptions,
   ) -> Result<Vec<Frame>> {
      let (targets, plans) = self.keyframe_plans(timestamps)?;
      self
         .execute_job_plans(
            reader,
            targets,
            plans,
            options,
            "too many thumbnail keyframes",
         )
         .await
   }

   /// Like [`Self::keyframes`], streaming each keyframe as in
   /// [`Self::frames_each`], including how `stop` cancels it.
   pub async fn keyframes_each(
      &self,
      reader: &dyn StreamReader,
      timestamps: &[Duration],
      options: ThumbnailOptions,
      stop: Arc<AtomicBool>,
      on_frame: impl FnMut(&[usize], Frame) -> Result<()> + Send + 'static,
   ) -> Result<()> {
      let (targets, plans) = self.keyframe_plans(timestamps)?;
      self
         .execute_job_plans_each(
            reader,
            targets,
            plans,
            options,
            "too many thumbnail keyframes",
            stop,
            on_frame,
         )
         .await
   }

   fn keyframe_plans(&self, timestamps: &[Duration]) -> Result<(Vec<ExactTarget>, Vec<JobPlan>)> {
      self.validate_timestamps(timestamps)?;
      let targets = timestamps
         .iter()
         .copied()
         .map(|timestamp| keyframe_target(&self.track, &self.tables, &self.timeline, timestamp))
         .collect::<Result<Vec<_>>>()?;
      let mut unique_samples = targets
         .iter()
         .map(|target| target.sample_index)
         .collect::<Vec<_>>();
      unique_samples.sort_unstable();
      unique_samples.dedup();
      let mut output_count_by_sample = HashMap::new();
      for target in &targets {
         *output_count_by_sample
            .entry(target.sample_index)
            .or_insert(0) += 1usize;
      }

      let mut plans = Vec::new();
      plans.try_reserve(unique_samples.len()).map_err(|_| {
         MediaParserError::InvalidFormat("too many thumbnail keyframes".to_string())
      })?;
      for sample_index in unique_samples {
         plans.push(JobPlan {
            gop: Gop {
               start_sample: sample_index,
               end_sample: sample_index,
            },
            tokens: vec![FrameToken::new(0)],
            wanted: vec![(FrameToken::new(0), output_count_by_sample[&sample_index])],
         });
      }
      Ok((targets, plans))
   }

   fn validate_timestamps(&self, timestamps: &[Duration]) -> Result<()> {
      if timestamps.len() > MAX_THUMBNAIL_OUTPUTS {
         return Err(MediaParserError::InvalidFormat(format!(
            "too many thumbnail timestamps: {}",
            timestamps.len()
         )));
      }
      for timestamp in timestamps {
         if self.track.duration != 0
            && duration_to_ticks(*timestamp, self.track.timescale) >= self.track.duration
         {
            return Err(MediaParserError::InvalidFormat(format!(
               "thumbnail timestamp {timestamp:?} is outside the video track duration"
            )));
         }
      }
      Ok(())
   }
}

async fn decode_jobs_each(
   track: VideoTrack,
   targets: Vec<ExactTarget>,
   (permit, jobs): (Arc<OwnedSemaphorePermit>, Vec<DecodeJob>),
   options: ThumbnailOptions,
   stop: Arc<AtomicBool>,
   mut on_frame: impl FnMut(&[usize], Frame) -> Result<()> + Send + 'static,
) -> Result<()> {
   let mut answers = HashMap::<(Gop, FrameToken), (u64, Vec<usize>)>::new();
   for (index, target) in targets.iter().enumerate() {
      answers
         .entry((target.gop, target.token))
         .or_insert_with(|| (target.presentation_tick, Vec::new()))
         .1
         .push(index);
   }
   spawn_decode_task(Arc::clone(&permit), move || {
      let output_budget = OutputBudget::new(options.max_output_bytes);
      let batches = decode_batches(&jobs);
      // The pipeline only carries `DecodeError`; keep the caller's own error.
      let mut consumer_error = None;
      let decoded = decode_native_frame_batches_to_jpeg_each(
         &batches,
         options.quality,
         options.size,
         &output_budget,
         &stop,
         |batch, token, image| {
            let (tick, indices) = answers.remove(&(jobs[batch].gop, token)).ok_or_else(|| {
               DecodeError::BackendContract("decoded an unrequested thumbnail".to_string())
            })?;
            on_frame(&indices, frame_from_image(&track, tick, image)).map_err(|error| {
               consumer_error = Some(error);
               DecodeError::OutputLimit("thumbnail consumer stopped".to_string())
            })
         },
      );
      match consumer_error {
         Some(error) => Err(error),
         None => decoded.map_err(map_decode_error),
      }
   })
   .await
}

async fn extraction_permit() -> Arc<OwnedSemaphorePermit> {
   Arc::new(
      Arc::clone(&EXTRACTION_PERMITS)
         .acquire_owned()
         .await
         .expect("the thumbnail-extraction semaphore is never closed"),
   )
}

/// Returns the permit with the jobs so callers retain admission through decode and assembly.
async fn load_decode_jobs(
   reader: &dyn StreamReader,
   plans: Vec<JobPlan>,
   tables: &VideoSampleTables,
   reserve_error: &'static str,
) -> Result<(Arc<OwnedSemaphorePermit>, Vec<DecodeJob>)> {
   let permit = extraction_permit().await;
   let wanted_samples = samples_for_gops(plans.iter().map(|plan| plan.gop))?;
   let mut sample_read_budget = SampleReadBudget::default();
   let mut samples = read_samples_coalesced(
      reader,
      &wanted_samples,
      &tables.sizes,
      &tables.stsc,
      &tables.chunk_offsets,
      THUMBNAIL_SAMPLE_READ_LIMITS,
      &mut sample_read_budget,
   )
   .await?;

   let mut jobs = Vec::new();
   jobs
      .try_reserve(plans.len())
      .map_err(|_| MediaParserError::InvalidFormat(reserve_error.to_string()))?;
   for plan in plans {
      let avc_config =
         avc_config_for_range(tables, plan.gop.start_sample, plan.gop.end_sample)?.clone();
      let gop_len = gop_sample_count(plan.gop)
         .map_err(|_| MediaParserError::InvalidFormat("thumbnail GOP is too large".to_string()))?;
      let mut gop_samples = Vec::new();
      gop_samples
         .try_reserve(gop_len)
         .map_err(|_| MediaParserError::InvalidFormat("thumbnail GOP is too large".to_string()))?;
      for sample_index in plan.gop.start_sample..=plan.gop.end_sample {
         gop_samples.push(samples.remove(&sample_index).ok_or_else(|| {
            MediaParserError::InvalidFormat(format!("missing thumbnail sample {sample_index}"))
         })?);
      }
      jobs.push(DecodeJob {
         gop: plan.gop,
         avc_config,
         samples: gop_samples,
         tokens: plan.tokens,
         wanted: plan.wanted,
      });
   }
   Ok((permit, jobs))
}

/// Native backends keep one compatible decoder alive across
/// GOPs. Recreating MediaCodec, Media Foundation, or VideoToolbox for every
/// requested thumbnail is substantially more expensive than decoding a GOP.
async fn run_decode_jobs(
   permit: Arc<OwnedSemaphorePermit>,
   jobs: Vec<DecodeJob>,
   quality: JpegQuality,
   size: ThumbnailSize,
   max_output_bytes: Option<usize>,
) -> Result<HashMap<(Gop, FrameToken), DecodedImage>> {
   let decoded = spawn_decode_task(permit, move || {
      let output_budget = OutputBudget::new(max_output_bytes);
      let batches = decode_batches(&jobs);
      let outputs = decode_native_frame_batches_to_jpeg(&batches, quality, size, &output_budget)
         .map_err(map_decode_error)?;
      drop(batches);
      Ok::<_, MediaParserError>(
         jobs
            .into_iter()
            .zip(outputs)
            .map(|(job, decoded)| (job.gop, decoded))
            .collect::<Vec<_>>(),
      )
   })
   .await?;

   Ok(collect_decoded_images(decoded))
}

fn decode_batches(jobs: &[DecodeJob]) -> Vec<H264DecodeBatch<'_, SampleData>> {
   jobs
      .iter()
      .map(|job| H264DecodeBatch {
         config: &job.avc_config,
         samples: &job.samples,
         tokens: &job.tokens,
         wanted: &job.wanted,
      })
      .collect()
}

/// The worker owns a permit as well as its caller: dropping the async future
/// cannot admit more work while an already-started blocking decode is running.
async fn spawn_decode_task<T: Send + 'static>(
   permit: Arc<OwnedSemaphorePermit>,
   decode: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
   tokio::task::spawn_blocking(move || {
      let _permit = permit;
      decode()
   })
   .await
   .map_err(|error| {
      MediaParserError::BlockingTask(format!("thumbnail decode task failed: {error}"))
   })?
}

fn collect_decoded_images(
   decoded: Vec<(Gop, Vec<(FrameToken, DecodedImage)>)>,
) -> HashMap<(Gop, FrameToken), DecodedImage> {
   let mut images = HashMap::new();
   for (gop, decoded_images) in decoded {
      for (token, image) in decoded_images {
         images.insert((gop, token), image);
      }
   }
   images
}

fn map_decode_error(error: DecodeError) -> MediaParserError {
   match error {
      DecodeError::Bitstream(message) => MediaParserError::InvalidFormat(message),
      DecodeError::UnsupportedFormat(message) => MediaParserError::UnsupportedCodec(message),
      DecodeError::Backend(message)
      | DecodeError::BackendContract(message)
      | DecodeError::Convert(message) => MediaParserError::Decode(message),
      DecodeError::OutputLimit(message) => MediaParserError::OutputLimit(message),
      DecodeError::ResourceLimit(message) => MediaParserError::ResourceLimit(message),
      DecodeError::Cancelled => MediaParserError::Cancelled,
   }
}

/// Maps each target to its decoded image, preserving the request order.
///
/// Consumes `images`: JPEG payloads are megabytes each, so an image is cloned
/// only while another target still needs it and moved out on its last use.
fn assemble_frames(
   track: &VideoTrack,
   targets: Vec<ExactTarget>,
   mut images: HashMap<(Gop, FrameToken), DecodedImage>,
) -> Result<Vec<Frame>> {
   let mut pending = HashMap::new();
   for target in &targets {
      *pending.entry((target.gop, target.token)).or_insert(0) += 1usize;
   }

   let mut frames = Vec::new();
   frames
      .try_reserve(targets.len())
      .map_err(|_| MediaParserError::InvalidFormat("too many thumbnail timestamps".to_string()))?;
   for target in targets {
      let key = (target.gop, target.token);
      let remaining = pending.get_mut(&key).map_or(0, |count| {
         *count -= 1;
         *count
      });
      let image = if remaining == 0 {
         images.remove(&key)
      } else {
         images.get(&key).cloned()
      };
      let image = image.ok_or_else(|| {
         MediaParserError::InvalidFormat(format!(
            "missing decoded thumbnail sample {}",
            target.sample_index
         ))
      })?;
      frames.push(frame_from_image(track, target.presentation_tick, image));
   }
   Ok(frames)
}

pub async fn read_frame(
   reader: &dyn StreamReader,
   track_id: u32,
   timestamp: Duration,
   options: ThumbnailOptions,
) -> Result<Frame> {
   read_frames(reader, track_id, &[timestamp], options)
      .await?
      .into_iter()
      .next()
      .ok_or_else(|| MediaParserError::InvalidFormat("no thumbnail extracted".to_string()))
}

/// Extracts multiple frames while parsing the MP4 index only once.
pub async fn read_frames(
   reader: &dyn StreamReader,
   track_id: u32,
   timestamps: &[Duration],
   options: ThumbnailOptions,
) -> Result<Vec<Frame>> {
   if timestamps.is_empty() {
      return Ok(Vec::new());
   }

   ThumbnailIndex::read(reader, track_id)
      .await?
      .frames(reader, timestamps, options)
      .await
}

/// Extracts nearest preceding keyframes while parsing the MP4 index once.
pub async fn read_keyframes(
   reader: &dyn StreamReader,
   track_id: u32,
   timestamps: &[Duration],
   options: ThumbnailOptions,
) -> Result<Vec<Frame>> {
   if timestamps.is_empty() {
      return Ok(Vec::new());
   }
   ThumbnailIndex::read(reader, track_id)
      .await?
      .keyframes(reader, timestamps, options)
      .await
}

fn find_video_track(
   moov_payload: &[u8],
   requested_track_id: u32,
) -> Result<Option<(VideoTrack, VideoSampleTables)>> {
   for (_, trak) in iter_boxes(moov_payload).filter(|(fourcc, _)| fourcc == b"trak") {
      let Some(tkhd) = trak.nav(&[*b"tkhd"]).and_then(parse_tkhd) else {
         continue;
      };
      if requested_track_id != 0 && tkhd.id != requested_track_id {
         continue;
      }

      let Some(mdia) = trak.nav(&[*b"mdia"]) else {
         continue;
      };
      let Some(handler) = mdia.nav(&[*b"hdlr"]).and_then(parse_hdlr) else {
         continue;
      };
      if &handler != b"vide" {
         continue;
      }
      let Some(mdhd) = mdia.nav(&[*b"mdhd"]).and_then(parse_mdhd) else {
         continue;
      };
      let Some(stbl) = mdia.nav(&[*b"minf", *b"stbl"]) else {
         continue;
      };
      let presentation_offset = track_presentation_offset(trak);

      let tables = parse_video_sample_tables(stbl)?;
      // Some files carry a zero mdhd duration; fall back to the duration
      // described by the sample timing table so timestamp validation and
      // clamping still work.
      let duration = if mdhd.duration == 0 {
         stts_duration_ticks(&tables.stts).unwrap_or(0)
      } else {
         mdhd.duration
      };
      return Ok(Some((
         VideoTrack {
            id: tkhd.id,
            timescale: mdhd.timescale,
            duration,
            presentation_offset,
         },
         tables,
      )));
   }
   Ok(None)
}

fn parse_video_sample_tables(stbl: &[u8]) -> Result<VideoSampleTables> {
   let stts = stbl
      .nav(&[*b"stts"])
      .ok_or_else(|| MediaParserError::InvalidFormat("video track missing stts".to_string()))?;
   let sizes = stbl
      .nav(&[*b"stsz"])
      .and_then(parse_sample_sizes)
      .ok_or_else(|| MediaParserError::InvalidFormat("video track missing stsz".to_string()))?;
   let stsc = stbl
      .nav(&[*b"stsc"])
      .and_then(parse_stsc)
      .ok_or_else(|| MediaParserError::InvalidFormat("video track missing stsc".to_string()))?;
   let chunk_offsets = parse_chunk_offsets(stbl).ok_or_else(|| {
      MediaParserError::InvalidFormat("video track missing stco/co64".to_string())
   })?;
   let sync_samples = stbl
      .nav(&[*b"stss"])
      .map(|stss| {
         parse_stss(stss)
            .filter(|samples| !samples.is_empty())
            .ok_or_else(|| MediaParserError::InvalidFormat("invalid video stss".to_string()))
      })
      .transpose()?;
   let composition_offsets = stbl
      .nav(&[*b"ctts"])
      .map(|ctts| {
         parse_ctts(ctts)
            .ok_or_else(|| MediaParserError::InvalidFormat("invalid video ctts".to_string()))
      })
      .transpose()?;
   let stsd = stbl
      .nav(&[*b"stsd"])
      .ok_or_else(|| MediaParserError::InvalidFormat("video track missing stsd".to_string()))?;
   let avc_configs = parse_avc_descriptions(stsd)?
      .ok_or_else(|| MediaParserError::InvalidFormat("video track missing stsd".to_string()))?;
   validate_sample_tables(
      stts,
      composition_offsets.as_deref(),
      &sizes,
      &stsc,
      &chunk_offsets,
      sync_samples.as_deref(),
      avc_configs.len(),
   )
   .ok_or_else(|| {
      MediaParserError::InvalidFormat("inconsistent video sample tables".to_string())
   })?;

   Ok(VideoSampleTables {
      stts: stts.to_vec(),
      composition_offsets,
      sizes,
      stsc,
      chunk_offsets,
      sync_samples,
      avc_configs,
   })
}

fn exact_target(
   track: &VideoTrack,
   tables: &VideoSampleTables,
   timeline: &PresentationTimeline,
   timestamp: Duration,
) -> Result<ExactTarget> {
   let target_tick = duration_to_ticks(timestamp, track.timescale);
   let selection = timeline.select(target_tick).ok_or_else(|| {
      MediaParserError::InvalidFormat("could not select video sample".to_string())
   })?;
   let sync_sample = nearest_sync_sample(selection.sample_index, tables.sync_samples.as_deref());
   let end_sample = next_sync_sample(
      sync_sample,
      tables.sync_samples.as_deref(),
      tables.sizes.sample_count,
   )
   .and_then(|sample| sample.checked_sub(1))
   .unwrap_or(tables.sizes.sample_count);
   Ok(ExactTarget {
      gop: Gop {
         start_sample: sync_sample,
         end_sample,
      },
      sample_index: selection.sample_index,
      presentation_tick: selection.presentation_tick,
      // Assigned by plan_gop_job once the GOP is truncated to its targets.
      token: FrameToken::new(0),
   })
}

/// Truncates a GOP at its last targeted sample and assigns each target its
/// presentation-order position within the truncated range.
///
/// Decoding is causal in decode order, so samples past the last target are
/// not needed to reconstruct any target. The presentation positions must be
/// computed over the truncated range: trailing B-frames can present before
/// earlier samples, so positions differ from the full-GOP order.
fn plan_gop_job(
   timeline: &PresentationTimeline,
   truncated: Gop,
   target_indices: &[usize],
   targets: &mut [ExactTarget],
) -> Result<JobPlan> {
   let gop_len = gop_sample_count(truncated)?;
   if gop_len > MAX_SAMPLES_PER_THUMBNAIL_BATCH {
      return Err(too_many_thumbnail_samples());
   }
   let mut presentation_order = timeline
      .ticks_for_range(truncated.start_sample, truncated.end_sample)
      .ok_or_else(|| MediaParserError::InvalidFormat("invalid video timing tables".to_string()))?;
   presentation_order.sort_unstable_by_key(|(sample_index, tick)| (*tick, *sample_index));

   // `ticks_for_range` emits exactly one entry per sample of the truncated
   // range, so sorting only permutes it and each sample has a single position.
   // Inverting the permutation once per GOP keeps the per-target lookup O(1)
   // instead of rescanning the whole range for every target.
   let mut output_index_by_sample = Vec::new();
   output_index_by_sample
      .try_reserve_exact(gop_len)
      .map_err(|_| too_many_thumbnail_samples())?;
   output_index_by_sample.resize(gop_len, None);
   for (output_index, (sample_index, _)) in presentation_order.iter().enumerate() {
      let slot = sample_offset(*sample_index, truncated.start_sample)
         .and_then(|offset| output_index_by_sample.get_mut(offset))
         .ok_or_else(|| {
            MediaParserError::InvalidFormat("invalid video timing tables".to_string())
         })?;
      *slot = Some(output_index);
   }

   let tokens = output_index_by_sample
      .iter()
      .map(|output_index| {
         output_index
            .and_then(|index| u64::try_from(index).ok())
            .map(FrameToken::new)
            .ok_or_else(|| {
               MediaParserError::InvalidFormat("invalid video timing tables".to_string())
            })
      })
      .collect::<Result<Vec<_>>>()?;
   let mut wanted_tokens = Vec::new();
   wanted_tokens
      .try_reserve(target_indices.len())
      .map_err(|_| MediaParserError::InvalidFormat("too many thumbnail targets".to_string()))?;
   for index in target_indices {
      let target = &mut targets[*index];
      let output_index = sample_offset(target.sample_index, truncated.start_sample)
         .and_then(|offset| output_index_by_sample.get(offset).copied().flatten())
         .ok_or_else(|| {
            MediaParserError::InvalidFormat("selected sample is outside its GOP".to_string())
         })?;
      target.gop = truncated;
      let token = FrameToken::new(u64::try_from(output_index).map_err(|_| {
         MediaParserError::InvalidFormat("thumbnail token is too large".to_string())
      })?);
      target.token = token;
      wanted_tokens.push(token);
   }
   wanted_tokens.sort_unstable();
   let mut wanted = Vec::new();
   for token in wanted_tokens {
      if let Some((last_token, count)) = wanted.last_mut()
         && *last_token == token
      {
         *count += 1;
      } else {
         wanted.push((token, 1));
      }
   }
   Ok(JobPlan {
      gop: truncated,
      tokens,
      wanted,
   })
}

fn truncated_gop(gop: Gop, target_indices: &[usize], targets: &[ExactTarget]) -> Result<Gop> {
   let mut end_sample = None;
   for index in target_indices {
      let sample_index = targets
         .get(*index)
         .ok_or_else(|| MediaParserError::InvalidFormat("invalid thumbnail target".to_string()))?
         .sample_index;
      end_sample = Some(end_sample.map_or(sample_index, |end: u32| end.max(sample_index)));
   }
   let end_sample = end_sample
      .ok_or_else(|| MediaParserError::InvalidFormat("thumbnail GOP has no targets".to_string()))?;
   Ok(Gop {
      start_sample: gop.start_sample,
      end_sample,
   })
}

/// Position of `sample_index` within a GOP starting at `start_sample`, or
/// `None` when the sample precedes the GOP.
fn sample_offset(sample_index: u32, start_sample: u32) -> Option<usize> {
   usize::try_from(sample_index.checked_sub(start_sample)?).ok()
}

fn gop_sample_count(gop: Gop) -> Result<usize> {
   gop.end_sample
      .checked_sub(gop.start_sample)
      .and_then(|count| count.checked_add(1))
      .and_then(|count| usize::try_from(count).ok())
      .ok_or_else(too_many_thumbnail_samples)
}

fn too_many_thumbnail_samples() -> MediaParserError {
   MediaParserError::InvalidFormat("too many thumbnail samples".to_string())
}

fn truncate_and_validate_gops(
   targets_by_gop: BTreeMap<Gop, Vec<usize>>,
   targets: &[ExactTarget],
) -> Result<Vec<(Gop, Vec<usize>)>> {
   let mut total = 0usize;
   let mut truncated_gops = Vec::new();
   truncated_gops
      .try_reserve(targets_by_gop.len())
      .map_err(|_| too_many_thumbnail_samples())?;
   for (gop, target_indices) in targets_by_gop {
      let truncated = truncated_gop(gop, &target_indices, targets)?;
      total = total
         .checked_add(gop_sample_count(truncated)?)
         .ok_or_else(too_many_thumbnail_samples)?;
      if total > MAX_SAMPLES_PER_THUMBNAIL_BATCH {
         return Err(too_many_thumbnail_samples());
      }
      truncated_gops.push((truncated, target_indices));
   }
   Ok(truncated_gops)
}

fn keyframe_target(
   track: &VideoTrack,
   tables: &VideoSampleTables,
   timeline: &PresentationTimeline,
   timestamp: Duration,
) -> Result<ExactTarget> {
   let target_tick = duration_to_ticks(timestamp, track.timescale);
   let selection = timeline.select(target_tick).ok_or_else(|| {
      MediaParserError::InvalidFormat("could not select video sample".to_string())
   })?;
   let sync_sample = nearest_sync_sample(selection.sample_index, tables.sync_samples.as_deref());
   // The timeline keeps negative ticks for samples preceding a non-empty
   // edit's media time, and walking back to the enclosing sync sample can land
   // on one when a clip is trimmed mid-GOP. Such a keyframe presents at the
   // start of the edited timeline, so clamp rather than fail the request.
   let presentation_tick = timeline
      .tick(sync_sample)
      .and_then(|tick| u64::try_from(tick.max(0)).ok())
      .ok_or_else(|| MediaParserError::InvalidFormat("invalid video timing tables".to_string()))?;
   Ok(ExactTarget {
      gop: Gop {
         start_sample: sync_sample,
         end_sample: sync_sample,
      },
      sample_index: sync_sample,
      presentation_tick,
      token: FrameToken::new(0),
   })
}

fn frame_from_image(track: &VideoTrack, presentation_tick: u64, image: DecodedImage) -> Frame {
   Frame {
      track_id: track.id,
      width: image.width,
      height: image.height,
      timestamp: ticks_to_duration(presentation_tick, track.timescale),
      format: PixelFormat::Jpeg,
      data: image.data,
      strides: None,
   }
}

fn samples_for_gops(gops: impl Iterator<Item = Gop>) -> Result<Vec<u32>> {
   let gops = gops.collect::<Vec<_>>();
   let sample_count = gops.iter().try_fold(0usize, |total, gop| {
      total.checked_add(gop_sample_count(*gop).ok()?)
   });
   let sample_count = sample_count
      .filter(|count| *count <= MAX_SAMPLES_PER_THUMBNAIL_BATCH)
      .ok_or_else(|| MediaParserError::InvalidFormat("too many thumbnail samples".to_string()))?;
   let mut samples = Vec::new();
   samples
      .try_reserve(sample_count)
      .map_err(|_| MediaParserError::InvalidFormat("too many thumbnail samples".to_string()))?;
   for gop in gops {
      samples.extend(gop.start_sample..=gop.end_sample);
   }
   Ok(samples)
}

fn avc_config_for_range(
   tables: &VideoSampleTables,
   start_sample: u32,
   end_sample: u32,
) -> Result<&Arc<AvcConfig>> {
   let description_index = sample_description_index(
      start_sample,
      &tables.sizes,
      &tables.stsc,
      &tables.chunk_offsets,
   )
   .ok_or_else(|| {
      MediaParserError::InvalidFormat("could not resolve sample description".to_string())
   })?;
   // Stsc runs tile the sample space contiguously, so the whole range shares
   // the description index iff the runs overlapping it do — one O(stsc) walk
   // instead of one sample lookup per sample in the range.
   if !range_uses_description_index(
      start_sample,
      end_sample,
      description_index,
      &tables.stsc,
      &tables.chunk_offsets,
   ) {
      return Err(MediaParserError::UnsupportedCodec(
         "a thumbnail GOP uses multiple sample descriptions".to_string(),
      ));
   }
   usize::try_from(description_index)
      .ok()
      .and_then(|index| index.checked_sub(1))
      .and_then(|index| tables.avc_configs.get(index))
      .and_then(Option::as_ref)
      .ok_or_else(|| MediaParserError::UnsupportedCodec("video track is not H.264/AVC".to_string()))
}

fn parse_avc_descriptions(stsd: &[u8]) -> Result<Option<Vec<Option<Arc<AvcConfig>>>>> {
   // Each sample description is a box, so an 8-byte minimum header bounds the count.
   let Some(entry_count) = table_entries(stsd, 8) else {
      return Ok(None);
   };
   if entry_count == 0 {
      return Ok(None);
   }
   let Some(entries) = stsd.get(8..) else {
      return Ok(None);
   };
   let mut descriptions = Vec::new();
   descriptions.try_reserve(entry_count).map_err(|_| {
      MediaParserError::ResourceLimit("too many AVC sample descriptions".to_string())
   })?;
   for (fourcc, payload) in iter_boxes(entries).take(entry_count) {
      let config = if &fourcc == b"avc1" || &fourcc == b"avc3" {
         parse_avc_config_checked(payload)
            .map_err(|_| {
               MediaParserError::ResourceLimit(
                  "AVC parameter sets exceed the resource limit".to_string(),
               )
            })?
            .map(Arc::new)
      } else {
         None
      };
      descriptions.push(config);
   }
   Ok((descriptions.len() == entry_count).then_some(descriptions))
}

#[cfg(test)]
mod tests {
   use super::*;
   use rstest::rstest;

   struct FailingSampleReader(std::sync::atomic::AtomicUsize);

   #[async_trait::async_trait]
   impl StreamReader for FailingSampleReader {
      async fn read_at(&self, _: u64, _: &mut [u8]) -> Result<usize> {
         self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
         Err(MediaParserError::InvalidFormat("sample read failed".into()))
      }
      async fn size(&self) -> Result<u64> {
         Ok(u64::MAX)
      }
   }

   #[tokio::test]
   async fn extraction_admission_precedes_reads_and_returns_permits_on_error_or_cancel() {
      let fixture =
         InMemoryReader(include_bytes!("../../../tests/fixtures/bframes_video.mp4").to_vec());
      let moov = find_and_read_moov_box(&fixture).await.unwrap();
      let index = ThumbnailIndex::from_moov(&moov, 0).unwrap();
      let held = Arc::clone(&EXTRACTION_PERMITS)
         .acquire_many_owned(MAX_CONCURRENT_THUMBNAIL_EXTRACTIONS as u32)
         .await
         .unwrap();
      let reader = FailingSampleReader(std::sync::atomic::AtomicUsize::new(0));
      let times = [Duration::ZERO];
      let mut exact = Box::pin(index.frames(&reader, &times, ThumbnailOptions::default()));
      let mut keyframes = Box::pin(index.keyframes(&reader, &times, ThumbnailOptions::default()));
      let mut exact_each = Box::pin(index.frames_each(
         &reader,
         &times,
         ThumbnailOptions::default(),
         Arc::new(AtomicBool::new(false)),
         |_, _| panic!("a failing reader must not deliver frames"),
      ));
      let mut keyframes_each = Box::pin(index.keyframes_each(
         &reader,
         &times,
         ThumbnailOptions::default(),
         Arc::new(AtomicBool::new(false)),
         |_, _| panic!("a failing reader must not deliver frames"),
      ));
      assert!(
         tokio::time::timeout(Duration::from_millis(25), &mut exact)
            .await
            .is_err()
      );
      assert!(
         tokio::time::timeout(Duration::from_millis(25), &mut keyframes)
            .await
            .is_err()
      );
      assert_eq!(reader.0.load(std::sync::atomic::Ordering::SeqCst), 0);
      assert!(
         tokio::time::timeout(Duration::from_millis(25), &mut exact_each)
            .await
            .is_err()
      );
      assert!(
         tokio::time::timeout(Duration::from_millis(25), &mut keyframes_each)
            .await
            .is_err()
      );
      assert_eq!(reader.0.load(std::sync::atomic::Ordering::SeqCst), 0);
      drop(exact); // Cancellation while queued must not consume a permit later.
      drop(exact_each);
      drop(held);
      assert!(keyframes.await.is_err());
      assert!(keyframes_each.await.is_err());
      assert!(reader.0.load(std::sync::atomic::Ordering::SeqCst) > 0);
      let returned = tokio::time::timeout(
         Duration::from_secs(5),
         Arc::clone(&EXTRACTION_PERMITS)
            .acquire_many_owned(MAX_CONCURRENT_THUMBNAIL_EXTRACTIONS as u32),
      )
      .await
      .expect("error/cancellation must return every permit")
      .unwrap();
      assert_eq!(returned.num_permits(), MAX_CONCURRENT_THUMBNAIL_EXTRACTIONS);
   }

   use super::native_test_cases::InMemoryReader;

   #[tokio::test]
   async fn cancelled_decode_keeps_its_permit_until_the_worker_finishes() {
      let semaphore = Arc::new(Semaphore::new(1));
      let permit = Arc::new(Arc::clone(&semaphore).acquire_owned().await.unwrap());
      let (started_tx, started_rx) = tokio::sync::oneshot::channel();
      let (finish_tx, finish_rx) = std::sync::mpsc::channel();
      let task = tokio::spawn(spawn_decode_task(permit, move || {
         started_tx.send(()).unwrap();
         finish_rx.recv_timeout(Duration::from_secs(5)).unwrap();
         Ok(())
      }));
      started_rx.await.unwrap();
      task.abort();
      assert!(task.await.unwrap_err().is_cancelled());
      let still_held = semaphore.available_permits() == 0;
      finish_tx.send(()).unwrap();
      assert!(
         still_held,
         "cancelling the caller must not release the worker's permit"
      );
      let _returned = tokio::time::timeout(Duration::from_secs(5), semaphore.acquire())
         .await
         .expect("worker must return its permit on completion")
         .unwrap();
   }

   #[tokio::test]
   async fn failing_decode_returns_its_permit() {
      let semaphore = Arc::new(Semaphore::new(1));
      let permit = Arc::new(Arc::clone(&semaphore).acquire_owned().await.unwrap());
      let result: Result<()> = spawn_decode_task(permit, || {
         Err(MediaParserError::InvalidFormat("decode failed".into()))
      })
      .await;
      assert!(result.is_err());
      assert_eq!(semaphore.available_permits(), 1);
   }

   fn empty_moov_file() -> Vec<u8> {
      let mut file = 8u32.to_be_bytes().to_vec();
      file.extend_from_slice(b"moov");
      file
   }

   // Verifies that index builds wait for and return the global concurrency permit.
   #[tokio::test]
   async fn index_builds_wait_for_a_permit_and_return_it() {
      let total = index_build_parallelism();
      let total_permits = u32::try_from(total).expect("parallelism fits u32");
      let held = Arc::clone(&INDEX_BUILD_PERMITS)
         .acquire_many_owned(total_permits)
         .await
         .expect("the index-build semaphore is never closed");
      assert_eq!(INDEX_BUILD_PERMITS.available_permits(), 0);

      let mut build = tokio::spawn(async move {
         let reader = InMemoryReader(empty_moov_file());
         ThumbnailIndex::read(&reader, 0).await
      });
      let mut subtitle_build = tokio::spawn(async move {
         let reader = InMemoryReader(empty_moov_file());
         crate::format::mp4::SubtitleIndex::read(&reader).await
      });

      assert!(
         tokio::time::timeout(Duration::from_millis(100), &mut build)
            .await
            .is_err(),
         "the thumbnail index build ran while every permit was held"
      );
      assert!(
         tokio::time::timeout(Duration::from_millis(100), &mut subtitle_build)
            .await
            .is_err(),
         "the subtitle index build ran while every permit was held"
      );

      drop(held);
      let error = build
         .await
         .expect("the index build task did not panic")
         .expect_err("an empty moov describes no video track");
      assert!(matches!(error, MediaParserError::TrackNotFound(_)));
      subtitle_build
         .await
         .expect("the subtitle index build task did not panic")
         .expect("an empty moov describes no subtitle tracks");
      let returned = tokio::time::timeout(
         Duration::from_secs(5),
         Arc::clone(&INDEX_BUILD_PERMITS).acquire_many_owned(total_permits),
      )
      .await
      .expect("all index-build permits were not returned")
      .expect("the index-build semaphore is never closed");
      assert_eq!(returned.num_permits(), total);
   }

   fn append_test_box(target: &mut Vec<u8>, fourcc: &[u8; 4], payload: &[u8]) {
      let size = u32::try_from(payload.len() + 8).expect("test box fits u32");
      target.extend_from_slice(&size.to_be_bytes());
      target.extend_from_slice(fourcc);
      target.extend_from_slice(payload);
   }

   #[rstest]
   #[case::bitstream(DecodeError::Bitstream("x".into()), "Invalid MP4 format: x")]
   #[case::unsupported_format(DecodeError::UnsupportedFormat("x".into()), "Unsupported codec: x")]
   #[case::backend(DecodeError::Backend("x".into()), "Decoder error: x")]
   #[case::backend_contract(DecodeError::BackendContract("x".into()), "Decoder error: x")]
   #[case::convert(DecodeError::Convert("x".into()), "Decoder error: x")]
   #[case::output_limit(DecodeError::OutputLimit("x".into()), "Output limit exceeded: x")]
   #[case::resource_limit(DecodeError::ResourceLimit("x".into()), "Resource limit reached: x")]
   #[case::cancelled(DecodeError::Cancelled, "Operation cancelled")]
   fn maps_each_decode_error_without_collapsing_the_taxonomy(
      #[case] decode: DecodeError,
      #[case] expected: &str,
   ) {
      assert_eq!(map_decode_error(decode).to_string(), expected);
   }

   #[test]
   fn maps_oversized_avc_parameter_sets_to_a_resource_limit() {
      const LARGE_SET_LEN: usize = u16::MAX as usize;
      let limit = crate::decoders::h264::MAX_AVC_PARAMETER_SET_BYTES;
      let mut avcc = vec![1, 66, 0, 30, 0xff, 0xe0 | 16];
      let large_sps = vec![0x67; LARGE_SET_LEN];
      for _ in 0..16 {
         avcc.extend_from_slice(&u16::MAX.to_be_bytes());
         avcc.extend_from_slice(&large_sps);
      }
      avcc.push(1);
      let pps_len = limit - LARGE_SET_LEN * 16 + 1;
      avcc.extend_from_slice(&u16::try_from(pps_len).unwrap().to_be_bytes());
      avcc.extend(std::iter::repeat_n(0x68, pps_len));

      let mut sample_entry = vec![0; 78];
      sample_entry[24..26].copy_from_slice(&2u16.to_be_bytes());
      sample_entry[26..28].copy_from_slice(&2u16.to_be_bytes());
      append_test_box(&mut sample_entry, b"avcC", &avcc);
      let mut stsd = vec![0; 4];
      stsd.extend_from_slice(&1u32.to_be_bytes());
      append_test_box(&mut stsd, b"avc1", &sample_entry);

      let error =
         parse_avc_descriptions(&stsd).expect_err("oversized avcC must be a resource limit");

      assert!(matches!(error, MediaParserError::ResourceLimit(_)));
   }

   fn test_track() -> VideoTrack {
      VideoTrack {
         id: 1,
         timescale: 1_000,
         duration: 10_000,
         presentation_offset: 0,
      }
   }

   fn test_image(byte: u8) -> DecodedImage {
      DecodedImage {
         width: 2,
         height: 2,
         data: vec![byte; 4],
      }
   }

   fn test_target(gop_start: u32, output_index: usize, presentation_tick: u64) -> ExactTarget {
      ExactTarget {
         gop: Gop {
            start_sample: gop_start,
            end_sample: gop_start,
         },
         sample_index: gop_start,
         presentation_tick,
         token: FrameToken::new(output_index as u64),
      }
   }

   fn stts_bytes(sample_count: u32, sample_delta: u32) -> Vec<u8> {
      let mut stts = vec![0; 8];
      stts[4..8].copy_from_slice(&1u32.to_be_bytes());
      stts.extend_from_slice(&sample_count.to_be_bytes());
      stts.extend_from_slice(&sample_delta.to_be_bytes());
      stts
   }

   fn test_timeline(sample_count: u32) -> PresentationTimeline {
      PresentationTimeline::new(&stts_bytes(sample_count, 1), None, 0, sample_count).unwrap()
   }

   #[test]
   fn rejects_oversized_gop_before_materializing_its_timeline_range() {
      let timeline = test_timeline(1);
      let oversized_end = u32::try_from(MAX_SAMPLES_PER_THUMBNAIL_BATCH).unwrap() + 1;
      let mut targets = vec![ExactTarget {
         gop: Gop {
            start_sample: 1,
            end_sample: oversized_end,
         },
         sample_index: oversized_end,
         presentation_tick: 0,
         token: FrameToken::new(0),
      }];

      let error = plan_gop_job(&timeline, targets[0].gop, &[0], &mut targets)
         .expect_err("an oversized GOP must be rejected before reading the timeline range");

      assert_eq!(
         error.to_string(),
         "Invalid MP4 format: too many thumbnail samples"
      );
   }

   #[test]
   fn rejects_combined_gop_ranges_before_planning_jobs() {
      let first_end = u32::try_from(MAX_SAMPLES_PER_THUMBNAIL_BATCH / 2).unwrap();
      let second_start = first_end + 1;
      let second_end = u32::try_from(MAX_SAMPLES_PER_THUMBNAIL_BATCH).unwrap() + 1;
      let targets = vec![
         ExactTarget {
            gop: Gop {
               start_sample: 1,
               end_sample: first_end,
            },
            sample_index: first_end,
            presentation_tick: 0,
            token: FrameToken::new(0),
         },
         ExactTarget {
            gop: Gop {
               start_sample: second_start,
               end_sample: second_end,
            },
            sample_index: second_end,
            presentation_tick: 0,
            token: FrameToken::new(0),
         },
      ];
      let targets_by_gop = BTreeMap::from([(targets[0].gop, vec![0]), (targets[1].gop, vec![1])]);

      let error = truncate_and_validate_gops(targets_by_gop, &targets)
         .expect_err("the combined sample budget must be checked before planning jobs");

      assert_eq!(
         error.to_string(),
         "Invalid MP4 format: too many thumbnail samples"
      );
   }

   #[test]
   fn accepts_the_exact_gop_sample_budget() {
      let end_sample = u32::try_from(MAX_SAMPLES_PER_THUMBNAIL_BATCH).unwrap();
      let targets = vec![ExactTarget {
         gop: Gop {
            start_sample: 1,
            end_sample,
         },
         sample_index: end_sample,
         presentation_tick: 0,
         token: FrameToken::new(0),
      }];
      let targets_by_gop = BTreeMap::from([(targets[0].gop, vec![0])]);

      truncate_and_validate_gops(targets_by_gop, &targets).unwrap();
   }

   #[test]
   fn maps_repeated_targets_to_presentation_positions_when_reordered() {
      // Decode order I P B B presents as I B B P, so every sample but the
      // first sits at a presentation position that differs from its decode one.
      let mut stts = vec![0; 8];
      stts[4..8].copy_from_slice(&1u32.to_be_bytes());
      stts.extend_from_slice(&4u32.to_be_bytes());
      stts.extend_from_slice(&1u32.to_be_bytes());
      let composition_offsets = [
         CompositionOffset {
            sample_count: 1,
            sample_offset: 0,
         },
         CompositionOffset {
            sample_count: 1,
            sample_offset: 2,
         },
         CompositionOffset {
            sample_count: 2,
            sample_offset: -1,
         },
      ];
      let timeline = PresentationTimeline::new(&stts, Some(&composition_offsets), 0, 4).unwrap();
      let gop = Gop {
         start_sample: 1,
         end_sample: 4,
      };
      let target = |sample_index, presentation_tick| ExactTarget {
         gop,
         sample_index,
         presentation_tick,
         token: FrameToken::new(0),
      };
      let mut targets = vec![target(4, 2), target(2, 3), target(4, 2)];

      let plan = plan_gop_job(&timeline, gop, &[0, 1, 2], &mut targets).unwrap();

      // Presentation order is samples 1, 3, 4, 2.
      assert_eq!(targets[0].token, FrameToken::new(2));
      assert_eq!(targets[1].token, FrameToken::new(3));
      assert_eq!(targets[2].token, FrameToken::new(2));
      assert_eq!(plan.gop, gop);
      assert_eq!(
         plan.tokens,
         vec![
            FrameToken::new(0),
            FrameToken::new(3),
            FrameToken::new(1),
            FrameToken::new(2)
         ]
      );
      assert_eq!(
         plan.wanted,
         vec![(FrameToken::new(2), 2), (FrameToken::new(3), 1)]
      );
   }

   #[test]
   fn rejects_a_target_that_precedes_its_gop() {
      let timeline = test_timeline(4);
      let gop = Gop {
         start_sample: 2,
         end_sample: 4,
      };
      let target = |sample_index| ExactTarget {
         gop,
         sample_index,
         presentation_tick: 0,
         token: FrameToken::new(0),
      };
      let mut targets = vec![target(1), target(4)];

      let error = plan_gop_job(&timeline, gop, &[0, 1], &mut targets)
         .expect_err("a target before its GOP start has no presentation position");

      assert_eq!(
         error.to_string(),
         "Invalid MP4 format: selected sample is outside its GOP"
      );
   }

   #[test]
   fn assembles_one_frame_per_target_in_request_order() {
      let targets = vec![test_target(5, 0, 200), test_target(0, 1, 100)];
      let images = HashMap::from([
         ((targets[0].gop, FrameToken::new(0)), test_image(0xaa)),
         ((targets[1].gop, FrameToken::new(1)), test_image(0xbb)),
      ]);

      let frames = assemble_frames(&test_track(), targets, images).unwrap();

      assert_eq!(frames.len(), 2);
      assert_eq!(frames[0].data, vec![0xaa; 4]);
      assert_eq!(frames[0].timestamp, Duration::from_millis(200));
      assert_eq!(frames[1].data, vec![0xbb; 4]);
      assert_eq!(frames[1].timestamp, Duration::from_millis(100));
   }

   #[test]
   fn shares_one_image_across_targets_that_resolve_to_the_same_frame() {
      // Distinct timestamps can land on the same decoded frame: every target
      // still gets its own payload, and only the last use moves the image.
      let targets = vec![
         test_target(0, 0, 100),
         test_target(0, 0, 140),
         test_target(0, 0, 180),
      ];
      let images = HashMap::from([((targets[0].gop, FrameToken::new(0)), test_image(0xcc))]);

      let frames = assemble_frames(&test_track(), targets, images).unwrap();

      assert_eq!(frames.len(), 3);
      assert!(frames.iter().all(|frame| frame.data == vec![0xcc; 4]));
      assert_eq!(
         frames
            .iter()
            .map(|frame| frame.timestamp)
            .collect::<Vec<_>>(),
         vec![
            Duration::from_millis(100),
            Duration::from_millis(140),
            Duration::from_millis(180),
         ]
      );
   }

   #[test]
   fn errors_when_a_target_has_no_decoded_image() {
      let targets = vec![test_target(7, 0, 100)];

      let error = assemble_frames(&test_track(), targets, HashMap::new())
         .expect_err("a target without a decoded image must not be silently dropped");

      assert!(matches!(error, MediaParserError::InvalidFormat(_)));
   }

   #[test]
   fn uses_the_stsc_selected_sample_description() {
      let stts = [0; 16];
      let tables = VideoSampleTables {
         stts: stts.to_vec(),
         composition_offsets: None,
         sizes: SampleSizes::fixed(1, 1).unwrap(),
         stsc: vec![StscEntry {
            first_chunk: 1,
            samples_per_chunk: 1,
            sample_description_index: 2,
         }],
         chunk_offsets: vec![0],
         sync_samples: None,
         avc_configs: vec![
            Some(
               AvcConfig {
                  length_size: 4,
                  sps: vec![vec![1]],
                  pps: vec![vec![2]],
                  color: Default::default(),
                  display_width: 2,
                  display_height: 2,
                  max_input_size: None,
                  resolved_full_range: None,
                  resolved_codec_dimensions: None,
               }
               .into(),
            ),
            None,
         ],
      };

      let error = avc_config_for_range(&tables, 1, 1)
         .expect_err("description 2 is not AVC and must not reuse description 1");

      assert!(matches!(error, MediaParserError::UnsupportedCodec(_)));
   }

   #[test]
   fn clamps_a_keyframe_preceding_the_edit_to_zero() {
      // Four samples 100 ticks apart, trimmed 250 ticks in. Only the last
      // sample presents at or after the edit; the sole sync sample is the
      // first, three positions behind it in decode order.
      let stts = stts_bytes(4, 100);
      let timeline = PresentationTimeline::new(&stts, None, 250, 4).unwrap();
      let track = VideoTrack {
         id: 1,
         timescale: 1_000,
         duration: 400,
         presentation_offset: 250,
      };
      let tables = VideoSampleTables {
         stts,
         composition_offsets: None,
         sizes: SampleSizes::fixed(4, 1).unwrap(),
         stsc: vec![StscEntry {
            first_chunk: 1,
            samples_per_chunk: 4,
            sample_description_index: 1,
         }],
         chunk_offsets: vec![0],
         sync_samples: Some(vec![1]),
         avc_configs: vec![Some(
            AvcConfig {
               length_size: 4,
               sps: vec![vec![1]],
               pps: vec![vec![2]],
               color: Default::default(),
               display_width: 2,
               display_height: 2,
               max_input_size: None,
               resolved_full_range: None,
               resolved_codec_dimensions: None,
            }
            .into(),
         )],
      };

      let target = keyframe_target(&track, &tables, &timeline, Duration::from_millis(50))
         .expect("a keyframe before the edit must not fail the request");

      assert_eq!(target.sample_index, 1);
      assert_eq!(target.presentation_tick, 0);
   }

   #[cfg(not(target_os = "android"))]
   #[tokio::test]
   async fn real_decode_job_produces_an_image_from_a_shared_sample_region() {
      native_test_cases::real_decode_job_produces_an_image_from_a_shared_sample_region_case().await;
   }
}

#[cfg(any(test, all(target_os = "android", feature = "android-jvm-test-harness")))]
// On Android these cases run through the JVM harness, so the native test binary
// compiles them without calling them.
#[cfg_attr(all(test, target_os = "android"), allow(dead_code))]
pub(crate) mod native_test_cases {
   use super::*;
   pub(super) struct InMemoryReader(pub(super) Vec<u8>);
   #[async_trait::async_trait]
   impl StreamReader for InMemoryReader {
      async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
         let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.0.len());
         let read = buf.len().min(self.0.len() - start);
         buf[..read].copy_from_slice(&self.0[start..start + read]);
         Ok(read)
      }

      async fn size(&self) -> Result<u64> {
         Ok(self.0.len() as u64)
      }
   }
   pub(crate) async fn real_decode_job_produces_an_image_from_a_shared_sample_region_case() {
      let reader =
         InMemoryReader(include_bytes!("../../../tests/fixtures/bframes_video.mp4").to_vec());
      let moov = find_and_read_moov_box(&reader).await.unwrap();
      let index = ThumbnailIndex::from_moov(&moov, 0).unwrap();
      let target =
         keyframe_target(&index.track, &index.tables, &index.timeline, Duration::ZERO).unwrap();
      let mut budget = SampleReadBudget::default();
      let mut samples = read_samples_coalesced(
         &reader,
         &[target.sample_index],
         &index.tables.sizes,
         &index.tables.stsc,
         &index.tables.chunk_offsets,
         THUMBNAIL_SAMPLE_READ_LIMITS,
         &mut budget,
      )
      .await
      .unwrap();
      let job = DecodeJob {
         gop: target.gop,
         avc_config: avc_config_for_range(&index.tables, target.sample_index, target.sample_index)
            .unwrap()
            .clone(),
         samples: vec![samples.remove(&target.sample_index).unwrap()],
         tokens: vec![FrameToken::new(0)],
         wanted: vec![(FrameToken::new(0), 1)],
      };

      let images = run_decode_jobs(
         Arc::new(
            Arc::clone(&EXTRACTION_PERMITS)
               .acquire_owned()
               .await
               .unwrap(),
         ),
         vec![job],
         JpegQuality::default(),
         ThumbnailSize::default(),
         None,
      )
      .await
      .expect("the fixture-backed decode job must succeed");

      assert!(images.contains_key(&(target.gop, FrameToken::new(0))));
   }
}

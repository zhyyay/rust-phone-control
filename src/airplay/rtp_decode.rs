//! Dedicated Media Foundation worker for clear H.264 access units received
//! from the optional loopback RTP/GStreamer adapter.
//!
//! This adapter expects the external receiver to output clear H.264. It does
//! not implement FairPlay key negotiation or decrypt protected AirPlay media.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use super::decoder::{H264FramePipeline, MediaFoundationRuntime};
use super::video::{
    AvcConfiguration, NalUnitKind, VideoCodec, access_unit_contains_h264_idr,
    annex_b_has_empty_nal, annex_b_has_invalid_leading_bytes, classify_nal, split_annex_b,
};

const IDLE_SLEEP: Duration = Duration::from_millis(3);
const MAX_PARAMETER_SET_BYTES: usize = 64 * 1024;
const STREAM_IDLE_RESET_AFTER: Duration = Duration::from_secs(2);
/// Match the decoder's hard input limit and reject oversized units before
/// scanning Annex-B start codes or allocating parameter-set candidates.
const MAX_EXTERNAL_ACCESS_UNIT_BYTES: usize = 64 * 1024 * 1024;

fn access_unit_exceeds_decode_limit(byte_len: usize) -> bool {
    byte_len > MAX_EXTERNAL_ACCESS_UNIT_BYTES
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExternalDecodeStats {
    pub access_units_received: u64,
    pub bytes_received: u64,
    pub sps_nals_seen: u64,
    pub pps_nals_seen: u64,
    pub idr_access_units_seen: u64,
    pub access_units_waiting_for_idr: u64,
    pub decoder_input_access_units: u64,
    /// Successfully submitted access units that produced no immediately available output frame.
    pub decoder_access_units_without_output: u64,
    /// Consecutive successfully submitted access units with no immediate output.
    pub decoder_consecutive_access_units_without_output: u64,
    /// MFT ProcessInput calls that returned success.
    pub mft_input_accepted: u64,
    /// MFT ProcessOutput calls that returned MF_E_TRANSFORM_NEED_MORE_INPUT.
    pub mft_need_more_input: u64,
    /// Successful MFT ProcessOutput calls that returned a sample.
    pub mft_output_samples: u64,
    /// Successful MFT ProcessOutput calls that returned no sample.
    pub mft_output_without_sample: u64,
    /// Failed MFT ProcessInput calls.
    pub mft_input_failures: u64,
    /// Failed MFT ProcessOutput calls, excluding NEED_MORE_INPUT and stream changes.
    pub mft_output_failures: u64,
    /// MFT output stream renegotiation events.
    pub mft_stream_changes: u64,
    pub decoder_initializations: u64,
    pub decoder_reinitializations: u64,
    pub decoder_initialization_failures: u64,
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub output_width: u32,
    pub output_height: u32,
    pub first_frame_ms: u64,
    pub last_frame_unix_ms: u64,
}

static DECODE_AUS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DECODE_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SPS_NALS_SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PPS_NALS_SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static IDR_AUS_SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AUS_WAITING_FOR_IDR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DECODER_INPUT_AUS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DECODER_AUS_WITHOUT_OUTPUT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static DECODER_NO_OUTPUT_STREAK: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static DECODER_INITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DECODER_REINITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DECODER_INIT_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DECODED_FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DECODE_ERRORS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static OUTPUT_WIDTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static OUTPUT_HEIGHT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static FIRST_FRAME_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_FRAME_UNIX_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn stats() -> ExternalDecodeStats {
    use std::sync::atomic::Ordering::Relaxed;
    let (
        mft_input_accepted,
        mft_need_more_input,
        mft_output_samples,
        mft_output_without_sample,
        mft_input_failures,
        mft_output_failures,
        mft_stream_changes,
    ) = super::decoder::mft_diagnostics();
    ExternalDecodeStats {
        access_units_received: DECODE_AUS.load(Relaxed),
        bytes_received: DECODE_BYTES.load(Relaxed),
        sps_nals_seen: SPS_NALS_SEEN.load(Relaxed),
        pps_nals_seen: PPS_NALS_SEEN.load(Relaxed),
        idr_access_units_seen: IDR_AUS_SEEN.load(Relaxed),
        access_units_waiting_for_idr: AUS_WAITING_FOR_IDR.load(Relaxed),
        decoder_input_access_units: DECODER_INPUT_AUS.load(Relaxed),
        decoder_access_units_without_output: DECODER_AUS_WITHOUT_OUTPUT.load(Relaxed),
        decoder_consecutive_access_units_without_output: DECODER_NO_OUTPUT_STREAK.load(Relaxed),
        mft_input_accepted,
        mft_need_more_input,
        mft_output_samples,
        mft_output_without_sample,
        mft_input_failures,
        mft_output_failures,
        mft_stream_changes,
        decoder_initializations: DECODER_INITS.load(Relaxed),
        decoder_reinitializations: DECODER_REINITS.load(Relaxed),
        decoder_initialization_failures: DECODER_INIT_FAILURES.load(Relaxed),
        decoded_frames: DECODED_FRAMES.load(Relaxed),
        decode_errors: DECODE_ERRORS.load(Relaxed),
        output_width: OUTPUT_WIDTH.load(Relaxed),
        output_height: OUTPUT_HEIGHT.load(Relaxed),
        first_frame_ms: FIRST_FRAME_MS.load(Relaxed),
        last_frame_unix_ms: LAST_FRAME_UNIX_MS.load(Relaxed),
    }
}

fn reset_stats() {
    use std::sync::atomic::Ordering::Relaxed;
    DECODE_AUS.store(0, Relaxed);
    DECODE_BYTES.store(0, Relaxed);
    SPS_NALS_SEEN.store(0, Relaxed);
    PPS_NALS_SEEN.store(0, Relaxed);
    IDR_AUS_SEEN.store(0, Relaxed);
    AUS_WAITING_FOR_IDR.store(0, Relaxed);
    DECODER_INPUT_AUS.store(0, Relaxed);
    DECODER_AUS_WITHOUT_OUTPUT.store(0, Relaxed);
    DECODER_NO_OUTPUT_STREAK.store(0, Relaxed);
    super::decoder::reset_mft_diagnostics();
    DECODER_INITS.store(0, Relaxed);
    DECODER_REINITS.store(0, Relaxed);
    DECODER_INIT_FAILURES.store(0, Relaxed);
    DECODED_FRAMES.store(0, Relaxed);
    DECODE_ERRORS.store(0, Relaxed);
    OUTPUT_WIDTH.store(0, Relaxed);
    OUTPUT_HEIGHT.store(0, Relaxed);
    FIRST_FRAME_MS.store(0, Relaxed);
    LAST_FRAME_UNIX_MS.store(0, Relaxed);
}

fn decoder_init_retry_delay(failures: u8) -> Duration {
    let exponent = u32::from(failures.saturating_sub(1)).min(5);
    Duration::from_millis(250u64.saturating_mul(1u64 << exponent)).min(Duration::from_secs(5))
}

fn stream_idle_reset_due(
    last_access_unit_at: Option<std::time::Instant>,
    last_packet_unix_ms: u64,
    now: std::time::Instant,
    now_unix_ms: u64,
) -> bool {
    let access_unit_idle =
        last_access_unit_at.is_some_and(|last| now.duration_since(last) >= STREAM_IDLE_RESET_AFTER);
    let packet_idle = last_packet_unix_ms > 0
        && now_unix_ms.saturating_sub(last_packet_unix_ms)
            >= STREAM_IDLE_RESET_AFTER.as_millis() as u64;
    access_unit_idle && packet_idle
}

fn decoder_retry_is_deferred(
    failed_configuration_matches: bool,
    retry_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    failed_configuration_matches && retry_at.is_some_and(|deadline| now < deadline)
}

fn h264_parameter_and_keyframe_counts(bytes: &[u8]) -> (u64, u64, bool) {
    let mut sps = 0;
    let mut pps = 0;
    let mut idr = false;
    for unit in super::video::split_annex_b(bytes) {
        if let Some(header) = unit.bytes.first() {
            match header & 0x1f {
                5 => idr = true,
                7 => sps += 1,
                8 => pps += 1,
                _ => {}
            }
        }
    }
    (sps, pps, idr)
}

#[derive(Debug)]
struct H264BitReader<'a> {
    bytes: &'a [u8],
    bit_offset: usize,
}

impl<'a> H264BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            bit_offset: 0,
        }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte = *self.bytes.get(self.bit_offset / 8)?;
        let bit = u32::from((byte >> (7 - self.bit_offset % 8)) & 1);
        self.bit_offset += 1;
        Some(bit)
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.read_bit()?;
        }
        Some(value)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zero_bits = 0usize;
        while self.read_bit()? == 0 {
            leading_zero_bits += 1;
            if leading_zero_bits > 31 {
                return None;
            }
        }
        let suffix = self.read_bits(leading_zero_bits)?;
        Some(((1u32 << leading_zero_bits) - 1).checked_add(suffix)?)
    }
}

fn h264_rbsp(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.len() < 2 || nal[0] & 0x80 != 0 {
        return None;
    }
    let mut rbsp = Vec::with_capacity(nal.len() - 1);
    let mut zero_count = 0usize;
    let payload = &nal[1..];
    for (index, &byte) in payload.iter().enumerate() {
        if zero_count >= 2 {
            if byte == 0x03 {
                // emulation_prevention_three_byte is legal only when followed
                // by 0x00, 0x01, 0x02, or 0x03.
                let next = payload.get(index + 1).copied()?;
                if next > 0x03 {
                    return None;
                }
                zero_count = 0;
                continue;
            }
            // In EBSP, 00 00 00/01/02 must be escaped. Reject an unescaped
            // start-code-like sequence instead of parsing a shifted RBSP.
            if byte <= 0x02 {
                return None;
            }
        }
        rbsp.push(byte);
        if byte == 0 {
            zero_count += 1;
        } else {
            zero_count = 0;
        }
    }
    Some(rbsp)
}

/// Parse seq_parameter_set_id from an H.264 SPS NAL (7.3.2.1).
fn h264_sps_id(nal: &[u8]) -> Option<u32> {
    if nal.first().map(|header| header & 0x1f) != Some(7) {
        return None;
    }
    let rbsp = h264_rbsp(nal)?;
    let mut bits = H264BitReader::new(&rbsp);
    bits.read_bits(24)?; // profile_idc, constraint flags, level_idc
    let id = bits.read_ue()?;
    (id <= 31).then_some(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct H264SliceInfo {
    nal_type: u8,
    nal_ref_idc: u8,
    slice_type: u32,
    pps_id: u32,
}

/// Parse the fields needed to identify the parameter set used by a primary
/// H.264 coded slice. Keep this intentionally narrow: later slice-header
/// fields depend on the PPS/SPS and are not safe to parse without first
/// resolving that configuration.
fn h264_slice_info(nal: &[u8]) -> Option<H264SliceInfo> {
    let header = *nal.first()?;
    if header & 0x80 != 0 {
        return None;
    }
    let nal_type = header & 0x1f;
    // Slice data partitions B/C do not carry the primary slice header.
    // Extension slice types need additional header parsing and are intentionally
    // ignored.
    if !matches!(nal_type, 1 | 2 | 5) {
        return None;
    }
    let nal_ref_idc = (header >> 5) & 0x03;
    // IDR pictures are reference pictures by definition; accepting an IDR NAL
    // with nal_ref_idc == 0 would make malformed/random payloads look valid.
    if nal_type == 5 && nal_ref_idc == 0 {
        return None;
    }

    let rbsp = h264_rbsp(nal)?;
    let mut bits = H264BitReader::new(&rbsp);
    let _first_mb_in_slice = bits.read_ue()?;
    let slice_type = bits.read_ue()?;
    // slice_type is ue(v) in the range 0..=9. Values 5..=9 repeat the
    // corresponding 0..=4 slice classes with all-slices semantics.
    if slice_type > 9 {
        return None;
    }
    let pps_id = bits.read_ue()?;
    if pps_id > 255 {
        return None;
    }

    Some(H264SliceInfo {
        nal_type,
        nal_ref_idc,
        slice_type,
        pps_id,
    })
}

fn h264_slice_pps_id(nal: &[u8]) -> Option<u32> {
    h264_slice_info(nal).map(|slice| slice.pps_id)
}

/// Parse pic_parameter_set_id and seq_parameter_set_id from an H.264 PPS NAL.
fn h264_pps_ids(nal: &[u8]) -> Option<(u32, u32)> {
    if nal.first().map(|header| header & 0x1f) != Some(8) {
        return None;
    }
    let rbsp = h264_rbsp(nal)?;
    let mut bits = H264BitReader::new(&rbsp);
    let pps_id = bits.read_ue()?;
    let sps_id = bits.read_ue()?;
    (pps_id <= 255 && sps_id <= 31).then_some((pps_id, sps_id))
}

/// Collect SPS and PPS as a pair. A lone update is kept pending instead
/// of being combined with the other half of the previously active config.
#[derive(Debug, Default)]
struct H264ParameterSetStager {
    // H.264 permits up to 32 SPS and 256 PPS identifiers. Retain candidates
    // independently so an access unit carrying several configurations does
    // not silently overwrite all but its last parameter set.
    sps_by_id: std::collections::BTreeMap<u32, Vec<u8>>,
    pps_by_id: std::collections::BTreeMap<u32, (u32, Vec<u8>)>,
    last_pair_ids: Option<(u32, u32)>,
}

impl H264ParameterSetStager {
    /// Cache all valid parameter sets in the access unit and return a complete
    /// SPS/PPS pair only when the PPS references that SPS identifier.
    fn push(
        &mut self,
        bytes: &[u8],
        active: Option<&(Vec<u8>, Vec<u8>)>,
    ) -> (bool, Option<(Vec<u8>, Vec<u8>)>) {
        // split_annex_b intentionally skips empty NALs for general parsing;
        // the decoder configuration path must reject such malformed AUs
        // rather than silently accepting the remaining parameter sets.
        if annex_b_has_empty_nal(bytes) || annex_b_has_invalid_leading_bytes(bytes) {
            return (false, None);
        }

        let mut changed = false;
        let mut observed_sps_ids = Vec::new();
        let mut observed_pps_ids = Vec::new();
        let mut observed_slice_pps_ids = Vec::new();
        let mut observed_slice_class: Option<u32> = None;
        let mut observed_idr_slice: Option<bool> = None;
        let mut observed_nal_ref_idc: Option<u8> = None;
        let mut has_unparsed_primary_slice = false;
        let mut has_inconsistent_slice_headers = false;
        let mut sps_candidates = Vec::new();
        let mut pps_candidates = Vec::new();

        // Collect first, then apply SPS updates before PPS updates. This makes
        // invalidation independent of NAL order within the access unit.
        for unit in split_annex_b(bytes) {
            let nal_type = unit.bytes.first().map(|header| header & 0x1f);
            if matches!(nal_type, Some(1 | 2 | 5)) {
                match h264_slice_info(unit.bytes) {
                    Some(slice) => {
                        // 5..=9 are the all-slices aliases of 0..=4. Compare
                        // the normalized slice class so equivalent aliases do
                        // not make an otherwise consistent AU look mixed.
                        let slice_class = slice.slice_type % 5;
                        if observed_slice_class.is_some_and(|class| class != slice_class) {
                            has_inconsistent_slice_headers = true;
                        } else {
                            observed_slice_class = Some(slice_class);
                        }

                        let is_idr = slice.nal_type == 5;
                        if observed_idr_slice.is_some_and(|idr| idr != is_idr) {
                            has_inconsistent_slice_headers = true;
                        } else {
                            observed_idr_slice = Some(is_idr);
                        }

                        // All VCL NAL units belonging to one coded picture
                        // carry the same nal_ref_idc value. A disagreement
                        // makes this access unit structurally ambiguous.
                        if observed_nal_ref_idc
                            .is_some_and(|nal_ref_idc| nal_ref_idc != slice.nal_ref_idc)
                        {
                            has_inconsistent_slice_headers = true;
                        } else {
                            observed_nal_ref_idc = Some(slice.nal_ref_idc);
                        }

                        if !observed_slice_pps_ids.contains(&slice.pps_id) {
                            observed_slice_pps_ids.push(slice.pps_id);
                        }
                    }
                    None => has_unparsed_primary_slice = true,
                }
            }
            match classify_nal(VideoCodec::H264, unit.bytes) {
                NalUnitKind::H264Sps if unit.bytes.len() <= MAX_PARAMETER_SET_BYTES => {
                    if let Some(id) = h264_sps_id(unit.bytes) {
                        sps_candidates.push((id, unit.bytes.to_vec()));
                    }
                }
                NalUnitKind::H264Pps if unit.bytes.len() <= MAX_PARAMETER_SET_BYTES => {
                    if let Some((pps_id, sps_id)) = h264_pps_ids(unit.bytes) {
                        pps_candidates.push((pps_id, sps_id, unit.bytes.to_vec()));
                    }
                }
                _ => {}
            }
        }

        for (id, candidate) in sps_candidates {
            if self.sps_by_id.get(&id) != Some(&candidate) {
                changed |= active.map_or(true, |(sps, _)| sps != &candidate);
                self.sps_by_id.insert(id, candidate);
                // A PPS parsed against the previous contents of this SPS ID
                // must be observed again before it can be paired with the new
                // SPS. Do not let an old cached PPS silently become active.
                self.pps_by_id
                    .retain(|_, (referenced_sps_id, _)| *referenced_sps_id != id);
                if self
                    .last_pair_ids
                    .is_some_and(|(_, pps_id)| !self.pps_by_id.contains_key(&pps_id))
                {
                    self.last_pair_ids = None;
                }
            }
            observed_sps_ids.push(id);
        }

        for (pps_id, sps_id, candidate) in pps_candidates {
            let differs = self
                .pps_by_id
                .get(&pps_id)
                .map_or(true, |(old_sps_id, old_pps)| {
                    *old_sps_id != sps_id || old_pps != &candidate
                });
            if differs {
                changed |= active.map_or(true, |(_, pps)| pps != &candidate);
                self.pps_by_id.insert(pps_id, (sps_id, candidate));
            }
            observed_pps_ids.push(pps_id);
        }

        // Only consider pairs touched by this access unit: either its PPS
        // arrived now, or its referenced SPS arrived now. This avoids reviving
        // an unrelated stale cached pair after a partial configuration update.
        // Every primary slice in an access unit must resolve to the same PPS.
        // A mixed or malformed slice header makes the whole AU ambiguous; do
        // not select whichever configuration happened to be visited first.
        if has_unparsed_primary_slice
            || has_inconsistent_slice_headers
            || observed_slice_pps_ids.len() > 1
        {
            return (changed, None);
        }
        // A coded slice names the PPS it actually uses. When present, do
        // not fall back to a different cached PPS if that identifier is absent.
        let mut candidate_pps_ids = if observed_slice_pps_ids.is_empty() {
            observed_pps_ids
        } else {
            observed_slice_pps_ids.clone()
        };
        if candidate_pps_ids.is_empty() && active.is_none() {
            if let Some((_, last_pps_id)) = self.last_pair_ids {
                if self.pps_by_id.contains_key(&last_pps_id)
                    && !candidate_pps_ids.contains(&last_pps_id)
                {
                    candidate_pps_ids.push(last_pps_id);
                }
            }
        }
        if observed_slice_pps_ids.is_empty() {
            for (pps_id, (sps_id, _)) in &self.pps_by_id {
                if observed_sps_ids.contains(sps_id) && !candidate_pps_ids.contains(pps_id) {
                    candidate_pps_ids.push(*pps_id);
                }
            }
        }
        let mut pair = None;
        for pps_id in candidate_pps_ids {
            let Some((sps_id, pps)) = self.pps_by_id.get(&pps_id) else {
                continue;
            };
            let Some(sps) = self.sps_by_id.get(sps_id) else {
                continue;
            };
            if active.is_some_and(|(active_sps, active_pps)| active_sps == sps && active_pps == pps)
            {
                continue;
            }
            pair = Some((sps.clone(), pps.clone()));
            self.last_pair_ids = Some((*sps_id, pps_id));
            break;
        }
        (changed, pair)
    }
}

fn should_submit_access_unit(waiting_for_idr: &mut bool, bytes: &[u8]) -> bool {
    let is_idr = access_unit_contains_h264_idr(bytes);
    if *waiting_for_idr && !is_idr {
        return false;
    }
    if is_idr {
        *waiting_for_idr = false;
    }
    true
}

fn build_avcc(sps: &[u8], pps: &[u8]) -> anyhow::Result<Vec<u8>> {
    if sps.len() < 4
        || sps.len() > u16::MAX as usize
        || pps.len() < 2
        || pps.len() > u16::MAX as usize
    {
        anyhow::bail!("invalid H.264 SPS/PPS length for AVC configuration");
    }
    // Parameter-set buffers include their NAL headers. Reject a wrong NAL
    // type or forbidden_zero_bit before copying bytes into the avcC record.
    if sps[0] & 0x80 != 0 || sps[0] & 0x1f != 7 {
        anyhow::bail!("AVC configuration SPS buffer is not an SPS NAL unit");
    }
    if pps[0] & 0x80 != 0 || pps[0] & 0x1f != 8 {
        anyhow::bail!("AVC configuration PPS buffer is not a PPS NAL unit");
    }
    let total = 8usize
        .checked_add(sps.len())
        .and_then(|size| size.checked_add(3))
        .and_then(|size| size.checked_add(pps.len()))
        .ok_or_else(|| anyhow::anyhow!("AVC configuration size overflow"))?;
    if total > MAX_PARAMETER_SET_BYTES {
        anyhow::bail!("H.264 parameter sets exceed the configuration size limit");
    }

    let mut avcc = Vec::with_capacity(total);
    avcc.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(sps);
    avcc.push(1);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(pps);
    Ok(avcc)
}

/// Run until the AirPlay receiver shuts down. Must be called on a dedicated
/// thread because Media Foundation decoder COM objects are thread-affine.
pub(super) fn run(media_foundation: Arc<MediaFoundationRuntime>, running: Arc<AtomicBool>) {
    reset_stats();
    let mut first_access_unit_at: Option<std::time::Instant> = None;
    let frames = match super::media_pipeline_context() {
        Ok((_, frames)) => frames,
        Err(error) => {
            tracing::warn!(%error, "Could not acquire AirPlay preview mailbox for external decoder");
            return;
        }
    };
    let mut parameter_set_stager = H264ParameterSetStager::default();
    let mut last_access_unit_at: Option<std::time::Instant> = None;
    let mut active_configuration: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut pipeline: Option<H264FramePipeline<'_>> = None;
    let mut decoder_waiting_for_idr = true;
    let mut failed_configuration: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut decoder_recovery_failures = 0u8;
    let mut decoder_init_retry_at: Option<std::time::Instant> = None;
    let initial_rtp_stats = super::external_rtp_stats().ok();
    let mut decoder_stream_generation = initial_rtp_stats
        .map(|stats| stats.stream_generation)
        .unwrap_or_default();
    let mut decoder_recovery_events = initial_rtp_stats
        .map(|stats| stats.recovery_events)
        .unwrap_or_default();

    tracing::info!("External RTP H.264 decode worker started");
    while running.load(Ordering::Acquire) {
        let latest_rtp_stats = super::external_rtp_stats().ok();
        let latest_generation = latest_rtp_stats
            .map(|stats| stats.stream_generation)
            .unwrap_or(decoder_stream_generation);
        let latest_recovery_events = latest_rtp_stats
            .map(|stats| stats.recovery_events)
            .unwrap_or(decoder_recovery_events);
        if latest_generation != decoder_stream_generation {
            tracing::info!(
                previous_generation = decoder_stream_generation,
                stream_generation = latest_generation,
                "External RTP stream identity changed; rebuilding decoder session"
            );
            if let Err(error) = frames.clear() {
                tracing::warn!(%error, "Could not clear stale frame after RTP stream change");
            }
            pipeline = None;
            active_configuration = None;
            parameter_set_stager = H264ParameterSetStager::default();
            failed_configuration = None;
            decoder_recovery_failures = 0;
            decoder_init_retry_at = None;
            decoder_waiting_for_idr = true;
            last_access_unit_at = None;
            first_access_unit_at = None;
            FIRST_FRAME_MS.store(0, Ordering::Relaxed);
            OUTPUT_WIDTH.store(0, Ordering::Relaxed);
            OUTPUT_HEIGHT.store(0, Ordering::Relaxed);
            LAST_FRAME_UNIX_MS.store(0, Ordering::Relaxed);
            decoder_stream_generation = latest_generation;
            decoder_recovery_events = latest_recovery_events;
        } else if latest_recovery_events != decoder_recovery_events {
            tracing::warn!(
                previous_recovery_events = decoder_recovery_events,
                recovery_events = latest_recovery_events,
                "RTP packet loss or queue overflow; resetting decoder and waiting for an IDR"
            );
            // Keep SPS/PPS: packet loss invalidates the reference chain, not
            // necessarily the codec configuration. A new IDR can resume with
            // the already cached parameter sets.
            pipeline = None;
            active_configuration = None;
            failed_configuration = None;
            decoder_recovery_failures = 0;
            decoder_init_retry_at = None;
            decoder_waiting_for_idr = true;
            last_access_unit_at = None;
            first_access_unit_at = None;
            if let Err(error) = frames.clear() {
                tracing::warn!(%error, "Could not clear stale frame after RTP recovery event");
            }
            FIRST_FRAME_MS.store(0, Ordering::Relaxed);
            OUTPUT_WIDTH.store(0, Ordering::Relaxed);
            OUTPUT_HEIGHT.store(0, Ordering::Relaxed);
            LAST_FRAME_UNIX_MS.store(0, Ordering::Relaxed);
            decoder_recovery_events = latest_recovery_events;
        }
        let access_unit = match super::try_take_external_rtp_access_unit() {
            Ok(Some(access_unit)) => access_unit,
            Ok(None) => {
                let now = std::time::Instant::now();
                let now_unix_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                let last_packet_unix_ms = super::external_rtp_stats()
                    .map(|stats| stats.last_packet_unix_ms)
                    .unwrap_or_default();
                if stream_idle_reset_due(last_access_unit_at, last_packet_unix_ms, now, now_unix_ms)
                {
                    tracing::info!(
                        idle_ms = STREAM_IDLE_RESET_AFTER.as_millis(),
                        "External H.264 stream went idle; clearing decoder session"
                    );
                    if let Err(error) = frames.clear() {
                        tracing::warn!(%error, "Could not clear stale frame after H.264 stream idle");
                    }
                    pipeline = None;
                    active_configuration = None;
                    parameter_set_stager = H264ParameterSetStager::default();
                    failed_configuration = None;
                    decoder_recovery_failures = 0;
                    decoder_init_retry_at = None;
                    decoder_waiting_for_idr = true;
                    last_access_unit_at = None;
                    first_access_unit_at = None;
                    FIRST_FRAME_MS.store(0, Ordering::Relaxed);
                    OUTPUT_WIDTH.store(0, Ordering::Relaxed);
                    OUTPUT_HEIGHT.store(0, Ordering::Relaxed);
                    LAST_FRAME_UNIX_MS.store(0, Ordering::Relaxed);
                }
                thread::sleep(IDLE_SLEEP);
                continue;
            }
            Err(error) => {
                if running.load(Ordering::Acquire) {
                    tracing::debug!(%error, "External RTP IPC stopped; ending decode worker");
                }
                break;
            }
        };

        if access_unit.stream_generation != decoder_stream_generation {
            // The RTP worker may publish a new-generation IDR between the
            // loop's stats snapshot and dequeue. Adopt it immediately rather
            // than dropping the only keyframe of the new stream.
            let current_rtp_stats = super::external_rtp_stats().ok();
            let current_generation = current_rtp_stats
                .map(|stats| stats.stream_generation)
                .unwrap_or(decoder_stream_generation);
            if access_unit.stream_generation == current_generation
                && current_generation > decoder_stream_generation
            {
                tracing::info!(
                    previous_generation = decoder_stream_generation,
                    stream_generation = current_generation,
                    "Adopting newly dequeued RTP stream generation"
                );
                pipeline = None;
                active_configuration = None;
                parameter_set_stager = H264ParameterSetStager::default();
                failed_configuration = None;
                decoder_recovery_failures = 0;
                decoder_init_retry_at = None;
                decoder_waiting_for_idr = true;
                last_access_unit_at = None;
                first_access_unit_at = None;
                if let Err(error) = frames.clear() {
                    tracing::warn!(%error, "Could not clear stale frame after dequeued RTP stream change");
                }
                FIRST_FRAME_MS.store(0, Ordering::Relaxed);
                OUTPUT_WIDTH.store(0, Ordering::Relaxed);
                OUTPUT_HEIGHT.store(0, Ordering::Relaxed);
                LAST_FRAME_UNIX_MS.store(0, Ordering::Relaxed);
                decoder_stream_generation = current_generation;
                decoder_recovery_events = current_rtp_stats
                    .map(|stats| stats.recovery_events)
                    .unwrap_or(decoder_recovery_events);
            } else {
                tracing::debug!(
                    access_unit_generation = access_unit.stream_generation,
                    decoder_generation = decoder_stream_generation,
                    current_generation,
                    "Discarding stale H.264 access unit from previous RTP stream"
                );
                continue;
            }
        }

        first_access_unit_at.get_or_insert_with(std::time::Instant::now);
        last_access_unit_at = Some(std::time::Instant::now());
        DECODE_AUS.fetch_add(1, Ordering::Relaxed);
        DECODE_BYTES.fetch_add(access_unit.bytes.len() as u64, Ordering::Relaxed);
        if access_unit_exceeds_decode_limit(access_unit.bytes.len()) {
            DECODE_ERRORS.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                access_unit_bytes = access_unit.bytes.len(),
                max_bytes = MAX_EXTERNAL_ACCESS_UNIT_BYTES,
                "Dropping oversized external H.264 access unit before parsing"
            );
            decoder_waiting_for_idr = true;
            continue;
        }
        let (sps_count, pps_count, contains_idr) =
            h264_parameter_and_keyframe_counts(&access_unit.bytes);
        SPS_NALS_SEEN.fetch_add(sps_count, Ordering::Relaxed);
        PPS_NALS_SEEN.fetch_add(pps_count, Ordering::Relaxed);
        if contains_idr {
            IDR_AUS_SEEN.fetch_add(1, Ordering::Relaxed);
        }
        let (saw_parameter_set, completed_pair) =
            parameter_set_stager.push(&access_unit.bytes, active_configuration.as_ref());
        let Some((sps, pps)) = completed_pair else {
            if saw_parameter_set {
                // Never decode with a mixed new/old SPS+PPS pair. A partial
                // update invalidates the old reference chain until its mate
                // arrives and a complete replacement configuration is built.
                decoder_waiting_for_idr = true;
                pipeline = None;
                active_configuration = None;
                failed_configuration = None;
                decoder_recovery_failures = 0;
                decoder_init_retry_at = None;
                if let Err(error) = frames.clear() {
                    tracing::warn!(%error, "Could not clear stale frame while awaiting paired H.264 parameter sets");
                }
                FIRST_FRAME_MS.store(0, Ordering::Relaxed);
                OUTPUT_WIDTH.store(0, Ordering::Relaxed);
                OUTPUT_HEIGHT.store(0, Ordering::Relaxed);
                LAST_FRAME_UNIX_MS.store(0, Ordering::Relaxed);
            }
            tracing::debug!(
                saw_parameter_set,
                "Waiting for a complete H.264 SPS/PPS pair"
            );
            continue;
        };
        let configuration_changed = active_configuration
            .as_ref()
            .map_or(true, |(active_sps, active_pps)| {
                active_sps != &sps || active_pps != &pps
            });

        if configuration_changed {
            if decoder_retry_is_deferred(
                failed_configuration
                    .as_ref()
                    .is_some_and(|(failed_sps, failed_pps)| {
                        failed_sps == &sps && failed_pps == &pps
                    }),
                decoder_init_retry_at,
                std::time::Instant::now(),
            ) {
                continue;
            }
            decoder_waiting_for_idr = true;
            let is_reinitialization = active_configuration.is_some();
            if is_reinitialization {
                // A new SPS/PPS pair invalidates both decoder reference state
                // and any frame still waiting in the preview mailbox. Do not
                // keep displaying the previous stream configuration while
                // the replacement decoder waits for its first IDR.
                if let Err(error) = frames.clear() {
                    tracing::warn!(%error, "Could not clear stale frame after H.264 configuration change");
                }
                FIRST_FRAME_MS.store(0, Ordering::Relaxed);
                OUTPUT_WIDTH.store(0, Ordering::Relaxed);
                OUTPUT_HEIGHT.store(0, Ordering::Relaxed);
                LAST_FRAME_UNIX_MS.store(0, Ordering::Relaxed);
            }
            let avcc = match build_avcc(&sps, &pps)
                .and_then(|bytes| AvcConfiguration::parse(&bytes).map_err(anyhow::Error::from))
            {
                Ok(configuration) => configuration,
                Err(error) => {
                    DECODE_ERRORS.fetch_add(1, Ordering::Relaxed);
                    DECODER_INIT_FAILURES.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(%error, "Invalid external H.264 parameter sets");
                    active_configuration = None;
                    pipeline = None;
                    failed_configuration = Some((sps.clone(), pps.clone()));
                    decoder_recovery_failures = decoder_recovery_failures.saturating_add(1);
                    decoder_init_retry_at = Some(
                        std::time::Instant::now()
                            + decoder_init_retry_delay(decoder_recovery_failures),
                    );
                    continue;
                }
            };

            match H264FramePipeline::from_avc_configuration(
                &media_foundation,
                &avcc,
                Arc::clone(&frames),
                Arc::clone(&running),
            ) {
                Ok(new_pipeline) => {
                    let dimensions = avcc.video_dimensions().ok().flatten();
                    tracing::info!(
                        width = dimensions
                            .as_ref()
                            .map(|value| value.width)
                            .unwrap_or_default(),
                        height = dimensions
                            .as_ref()
                            .map(|value| value.height)
                            .unwrap_or_default(),
                        "External H.264 Media Foundation decoder initialized"
                    );
                    pipeline = Some(new_pipeline);
                    active_configuration = Some((sps.clone(), pps.clone()));
                    failed_configuration = None;
                    decoder_recovery_failures = 0;
                    decoder_init_retry_at = None;
                    DECODER_INITS.fetch_add(1, Ordering::Relaxed);
                    if is_reinitialization {
                        DECODER_REINITS.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Some(dimensions) = dimensions {
                        OUTPUT_WIDTH.store(dimensions.width, Ordering::Relaxed);
                        OUTPUT_HEIGHT.store(dimensions.height, Ordering::Relaxed);
                    }
                }
                Err(error) => {
                    DECODE_ERRORS.fetch_add(1, Ordering::Relaxed);
                    DECODER_INIT_FAILURES.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(%error, "Could not initialize Media Foundation for external H.264 stream");
                    pipeline = None;
                    active_configuration = None;
                    failed_configuration = Some((sps.clone(), pps.clone()));
                    decoder_recovery_failures = decoder_recovery_failures.saturating_add(1);
                    decoder_init_retry_at = Some(
                        std::time::Instant::now()
                            + decoder_init_retry_delay(decoder_recovery_failures),
                    );
                    continue;
                }
            }
        }

        if !should_submit_access_unit(&mut decoder_waiting_for_idr, &access_unit.bytes) {
            AUS_WAITING_FOR_IDR.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        DECODER_INPUT_AUS.fetch_add(1, Ordering::Relaxed);
        let decode_result = match pipeline.as_mut() {
            Some(active_pipeline) => active_pipeline.submit_access_unit(&access_unit.bytes),
            None => continue,
        };
        match decode_result {
            Ok(published) if published > 0 => {
                DECODED_FRAMES.fetch_add(published as u64, Ordering::Relaxed);
                DECODER_NO_OUTPUT_STREAK.store(0, Ordering::Relaxed);
                let elapsed_ms = first_access_unit_at
                    .map(|started| started.elapsed().as_millis().min(u64::MAX as u128) as u64)
                    .unwrap_or_default();
                let _ = FIRST_FRAME_MS.compare_exchange(
                    0,
                    elapsed_ms.max(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                let unix_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                LAST_FRAME_UNIX_MS.store(unix_ms, Ordering::Relaxed);
                tracing::debug!(
                    timestamp = access_unit.timestamp,
                    published,
                    "External H.264 access unit decoded"
                );
            }
            Ok(_) => {
                DECODER_AUS_WITHOUT_OUTPUT.fetch_add(1, Ordering::Relaxed);
                let streak = DECODER_NO_OUTPUT_STREAK.fetch_add(1, Ordering::Relaxed) + 1;
                if streak == 120 || (streak > 120 && streak % 120 == 0) {
                    tracing::warn!(
                        timestamp = access_unit.timestamp,
                        consecutive_access_units = streak,
                        "Media Foundation accepted H.264 input but has not produced an output frame"
                    );
                }
            }
            Err(error) => {
                DECODE_ERRORS.fetch_add(1, Ordering::Relaxed);
                DECODER_NO_OUTPUT_STREAK.store(0, Ordering::Relaxed);
                tracing::warn!(%error, "External H.264 decode failed; scheduling decoder recovery with backoff");
                failed_configuration = active_configuration.clone();
                decoder_recovery_failures = decoder_recovery_failures.saturating_add(1);
                decoder_init_retry_at = Some(
                    std::time::Instant::now() + decoder_init_retry_delay(decoder_recovery_failures),
                );
                pipeline = None;
                active_configuration = None;
                decoder_waiting_for_idr = true;
                if let Err(clear_error) = frames.clear() {
                    tracing::warn!(%clear_error, "Could not clear stale frame after H.264 decode failure");
                }
                OUTPUT_WIDTH.store(0, Ordering::Relaxed);
                OUTPUT_HEIGHT.store(0, Ordering::Relaxed);
                LAST_FRAME_UNIX_MS.store(0, Ordering::Relaxed);
            }
        }
    }

    if let Some(pipeline) = pipeline.as_ref() {
        if let Err(error) = pipeline.clear_pending_frame() {
            tracing::debug!(%error, "Could not clear external decode frame on worker shutdown");
        }
    }
    tracing::info!("External RTP H.264 decode worker stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_parameter_set_ids_are_parsed_from_rbsp() {
        let sps_id_zero = [0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps_ids_zero_zero = [0x68, 0xce];
        let pps_ids_zero_one = [0x68, 0xa0];

        assert_eq!(h264_sps_id(&sps_id_zero), Some(0));
        assert_eq!(h264_pps_ids(&pps_ids_zero_zero), Some((0, 0)));
        assert_eq!(h264_pps_ids(&pps_ids_zero_one), Some((0, 1)));
        assert_eq!(h264_sps_id(&[0x67]), None);
        assert_eq!(h264_pps_ids(&[0x68]), None);
    }

    #[test]
    fn h264_parameter_set_stager_keeps_multiple_parameter_set_ids() {
        let sps_zero = [0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let sps_one = [0, 0, 0, 1, 0x67, 0x4d, 0, 0x28, 0x4a, 0xa8, 0x14, 0x01];
        let pps_zero = [0, 0, 0, 1, 0x68, 0xce];
        let pps_one = [0, 0, 0, 1, 0x68, 0x4a];
        let mut stager = H264ParameterSetStager::default();

        let (_, first_pair) = stager.push(
            &[sps_zero.as_slice(), sps_one.as_slice(), pps_zero.as_slice()].concat(),
            None,
        );
        let active = first_pair.expect("PPS id 0 should pair with SPS id 0");
        assert_eq!(h264_sps_id(&active.0), Some(0));
        assert_eq!(h264_pps_ids(&active.1), Some((0, 0)));

        // The second PPS can arrive later and use the separately cached SPS id 1.
        let (_, second_pair) = stager.push(&pps_one, Some(&active));
        let second = second_pair.expect("PPS id 1 should pair with cached SPS id 1");
        assert_eq!(h264_sps_id(&second.0), Some(1));
        assert_eq!(h264_pps_ids(&second.1), Some((1, 1)));

        // An SPS update without a matching PPS must not revive an unrelated pair.
        let sps_two = [0, 0, 0, 1, 0x67, 0x64, 0, 0x32, 0x60, 0xa8, 0x14, 0x01];
        let (_, no_pair) = stager.push(&sps_two, Some(&second));
        assert!(no_pair.is_none());
    }

    #[test]
    fn h264_access_unit_with_multiple_slices_using_one_pps_is_accepted() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps_zero = [0, 0, 0, 1, 0x68, 0xce];
        let pps_one = [0, 0, 0, 1, 0x68, 0x50];
        let slice_pps_one = [0, 0, 0, 1, 0x41, 0xd0];
        let mut stager = H264ParameterSetStager::default();
        let config = [sps.as_slice(), pps_zero.as_slice(), pps_one.as_slice()].concat();
        let (_, active) = stager.push(&config, None);
        let active = active.expect("initial configuration");

        let access_unit = [slice_pps_one.as_slice(), slice_pps_one.as_slice()].concat();
        let (_, selected) = stager.push(&access_unit, Some(&active));
        let selected = selected.expect("consistent slices should select their shared PPS");
        assert_eq!(h264_pps_ids(&selected.1), Some((1, 0)));
    }

    #[test]
    fn h264_slice_with_unknown_pps_does_not_fall_back_to_cached_pair() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        // pic_parameter_set_id=2; no PPS with that identifier is cached.
        let slice_unknown_pps = [0, 0, 0, 1, 0x41, 0xb0];
        let mut stager = H264ParameterSetStager::default();
        let (_, active) = stager.push(&[sps.as_slice(), pps.as_slice()].concat(), None);
        let active = active.expect("initial configuration");

        let (_, selected) = stager.push(&slice_unknown_pps, Some(&active));
        assert!(
            selected.is_none(),
            "unknown PPS must not use an unrelated cached pair"
        );
    }

    #[test]
    fn h264_access_unit_with_multiple_slice_pps_ids_is_rejected() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps_zero = [0, 0, 0, 1, 0x68, 0xce];
        let pps_one = [0, 0, 0, 1, 0x68, 0x50];
        // Both slices are valid but reference different PPS identifiers.
        let slice_pps_zero = [0, 0, 0, 1, 0x41, 0xe0];
        let slice_pps_one = [0, 0, 0, 1, 0x41, 0xd0];
        let mut stager = H264ParameterSetStager::default();
        let config = [sps.as_slice(), pps_zero.as_slice(), pps_one.as_slice()].concat();
        let (_, active) = stager.push(&config, None);
        let active = active.expect("initial configuration");

        let access_unit = [slice_pps_zero.as_slice(), slice_pps_one.as_slice()].concat();
        let (_, selected) = stager.push(&access_unit, Some(&active));
        assert!(
            selected.is_none(),
            "mixed PPS references must not select a decoder configuration"
        );
    }

    #[test]
    fn h264_access_unit_with_mixed_slice_classes_is_rejected() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        // first_mb_in_slice=0, PPS id=0:
        // slice_type=0 (P) vs slice_type=2 (B).
        let p_slice = [0, 0, 0, 1, 0x41, 0xe0];
        let b_slice = [0, 0, 0, 1, 0x41, 0xb8];
        let mut stager = H264ParameterSetStager::default();
        let (_, active) = stager.push(&[sps.as_slice(), pps.as_slice()].concat(), None);
        let active = active.expect("initial configuration");

        let access_unit = [p_slice.as_slice(), b_slice.as_slice()].concat();
        let (_, selected) = stager.push(&access_unit, Some(&active));
        assert!(
            selected.is_none(),
            "mixed slice classes must not be accepted"
        );
    }

    #[test]
    fn h264_access_unit_with_mixed_idr_and_non_idr_slices_is_rejected() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        let non_idr = [0, 0, 0, 1, 0x41, 0xe0];
        let idr = [0, 0, 0, 1, 0x65, 0xe0];
        let mut stager = H264ParameterSetStager::default();
        let (_, active) = stager.push(&[sps.as_slice(), pps.as_slice()].concat(), None);
        let active = active.expect("initial configuration");

        let access_unit = [non_idr.as_slice(), idr.as_slice()].concat();
        let (_, selected) = stager.push(&access_unit, Some(&active));
        assert!(
            selected.is_none(),
            "IDR and non-IDR slices must not be mixed"
        );
    }

    #[test]
    fn h264_access_unit_with_inconsistent_nal_ref_idc_is_rejected() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        // Both are non-IDR P slices with the same PPS, but their NAL
        // reference IDC values differ (1 versus 2).
        let reference_one = [0, 0, 0, 1, 0x21, 0xe0];
        let reference_two = [0, 0, 0, 1, 0x41, 0xe0];
        let mut stager = H264ParameterSetStager::default();
        let (_, active) = stager.push(&[sps.as_slice(), pps.as_slice()].concat(), None);
        let active = active.expect("initial configuration");

        let access_unit = [reference_one.as_slice(), reference_two.as_slice()].concat();
        let (_, selected) = stager.push(&access_unit, Some(&active));
        assert!(
            selected.is_none(),
            "inconsistent nal_ref_idc values must be rejected"
        );
    }

    #[test]
    fn h264_parameter_set_stager_rejects_nonzero_annex_b_prefix() {
        let malformed = [0x55, 0, 0, 1, 0x67, 0x4d, 0, 0x28, 0x4a, 0xa8, 0x14, 0x01];
        let mut stager = H264ParameterSetStager::default();
        let (changed, pair) = stager.push(&malformed, None);
        assert!(!changed);
        assert!(pair.is_none());
        assert!(stager.sps_by_id.is_empty());
        assert!(stager.pps_by_id.is_empty());
    }

    #[test]
    fn h264_parameter_set_stager_rejects_empty_annex_b_nal() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let empty_nal = [0, 0, 1];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        let mut stager = H264ParameterSetStager::default();

        let malformed = [sps.as_slice(), empty_nal.as_slice(), pps.as_slice()].concat();
        let (changed, pair) = stager.push(&malformed, None);
        assert!(!changed);
        assert!(pair.is_none());
        assert!(stager.sps_by_id.is_empty());
        assert!(stager.pps_by_id.is_empty());
    }

    #[test]
    fn h264_access_unit_with_unparseable_primary_slice_is_rejected() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        let malformed_slice = [0, 0, 0, 1, 0x41, 0x00];
        let mut stager = H264ParameterSetStager::default();
        let (_, active) = stager.push(&[sps.as_slice(), pps.as_slice()].concat(), None);
        let active = active.expect("initial configuration");

        let (_, selected) = stager.push(&malformed_slice, Some(&active));
        assert!(
            selected.is_none(),
            "malformed slice header must not guess a PPS"
        );
    }

    #[test]
    fn h264_rbsp_rejects_invalid_emulation_prevention_byte() {
        let malformed = [0x41, 0x00, 0x00, 0x03, 0x04];
        assert!(h264_rbsp(&malformed).is_none());
    }

    #[test]
    fn h264_rbsp_accepts_valid_emulation_prevention_byte() {
        let valid = [0x41, 0x00, 0x00, 0x03, 0x00];
        assert_eq!(h264_rbsp(&valid), Some(vec![0x00, 0x00, 0x00]));
    }

    #[test]
    fn h264_rbsp_rejects_unescaped_start_code_like_sequences() {
        for malformed in [
            &[0x41, 0x00, 0x00, 0x00][..],
            &[0x41, 0x00, 0x00, 0x01][..],
            &[0x41, 0x00, 0x00, 0x02][..],
        ] {
            assert!(
                h264_rbsp(malformed).is_none(),
                "unescaped EBSP sequence must be rejected: {malformed:02x?}"
            );
        }
    }

    #[test]
    fn h264_rbsp_accepts_escaped_start_code_like_sequences() {
        assert_eq!(
            h264_rbsp(&[0x41, 0x00, 0x00, 0x03, 0x01]),
            Some(vec![0x00, 0x00, 0x01])
        );
        assert_eq!(
            h264_rbsp(&[0x41, 0x00, 0x00, 0x03, 0x02]),
            Some(vec![0x00, 0x00, 0x02])
        );
    }

    #[test]
    fn h264_slice_accepts_all_valid_slice_type_values() {
        // first_mb_in_slice=0, pps_id=0; slice_type covers the full legal
        // ue(v) range 0..=9, including the all-slices variants 5..=9.
        let rbsp_by_slice_type: &[(u8, &[u8])] = &[
            (0, &[0xe0]),
            (1, &[0xa8]),
            (2, &[0xb8]),
            (3, &[0x92]),
            (4, &[0x96]),
            (5, &[0x9a]),
            (6, &[0x9e]),
            (7, &[0x88, 0x80]),
            (8, &[0x89, 0x80]),
            (9, &[0x8a, 0x80]),
        ];

        for &(slice_type, payload) in rbsp_by_slice_type {
            let mut nal = vec![0x41];
            nal.extend_from_slice(payload);
            assert_eq!(
                h264_slice_pps_id(&nal),
                Some(0),
                "slice_type {slice_type} should be accepted"
            );
        }
    }

    #[test]
    fn h264_slice_rejects_out_of_range_slice_type() {
        // first_mb_in_slice=0, slice_type=10, pps_id=0.
        let malformed = [0x41, 0x8b, 0x80];
        assert_eq!(h264_slice_pps_id(&malformed), None);
    }

    #[test]
    fn h264_idr_slice_header_uses_the_same_pps_parser() {
        // IDR NAL type 5, nal_ref_idc=3, first_mb_in_slice=0,
        // slice_type=0, pps_id=0.
        let idr = [0x65, 0xe0];
        assert_eq!(
            h264_slice_info(&idr),
            Some(H264SliceInfo {
                nal_type: 5,
                nal_ref_idc: 3,
                slice_type: 0,
                pps_id: 0,
            })
        );
        assert_eq!(h264_slice_pps_id(&idr), Some(0));
    }

    #[test]
    fn h264_idr_slice_rejects_zero_nal_ref_idc() {
        // NAL type 5 with nal_ref_idc=0 is not a valid IDR slice header.
        let malformed_idr = [0x05, 0xe0];
        assert_eq!(h264_slice_info(&malformed_idr), None);
    }

    #[test]
    fn h264_non_idr_slice_preserves_nal_ref_idc() {
        let non_idr = [0x21, 0xe0];
        assert_eq!(
            h264_slice_info(&non_idr),
            Some(H264SliceInfo {
                nal_type: 1,
                nal_ref_idc: 1,
                slice_type: 0,
                pps_id: 0,
            })
        );
    }

    #[test]
    fn h264_non_idr_slice_header_uses_the_same_pps_parser() {
        // Non-IDR NAL type 1, first_mb_in_slice=0, slice_type=0, pps_id=0.
        let non_idr = [0x41, 0xe0];
        assert_eq!(h264_slice_pps_id(&non_idr), Some(0));
    }

    #[test]
    fn h264_slice_selects_the_pps_identifier_it_references() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps_zero = [0, 0, 0, 1, 0x68, 0xce];
        // ue(1), ue(0): PPS id 1 references SPS id 0.
        let pps_one = [0, 0, 0, 1, 0x68, 0x50];
        // first_mb_in_slice=0, slice_type=0, pic_parameter_set_id=1.
        let slice_pps_one = [0, 0, 0, 1, 0x41, 0xd0];
        let mut stager = H264ParameterSetStager::default();

        let config = [sps.as_slice(), pps_zero.as_slice(), pps_one.as_slice()].concat();
        let (_, first_pair) = stager.push(&config, None);
        let first_pair = first_pair.expect("first complete configuration");
        assert_eq!(h264_pps_ids(&first_pair.1), Some((0, 0)));

        let (_, selected_pair) = stager.push(&slice_pps_one, Some(&first_pair));
        let selected_pair = selected_pair.expect("slice-referenced PPS configuration");
        assert_eq!(h264_pps_ids(&selected_pair.1), Some((1, 0)));
    }

    #[test]
    fn h264_parameter_set_stager_reuses_last_valid_pair_after_recovery() {
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        let slice = [0, 0, 0, 1, 0x41, 0xe0];
        let mut stager = H264ParameterSetStager::default();

        let (_, initial) = stager.push(&[sps.as_slice(), pps.as_slice()].concat(), None);
        let active = initial.expect("initial configuration");
        let (_, resumed) = stager.push(&slice, None);
        let resumed = resumed.expect("cached configuration should resume decoder");
        assert_eq!(resumed, active);

        // Keep seq_parameter_set_id=0 while changing SPS bytes. The cached
        // PPS references SPS 0 and must be invalidated by this replacement.
        let replacement_sps = [0, 0, 0, 1, 0x67, 0x42, 0, 0x1f, 0x95, 0xa8, 0x14, 0x01];
        let (_, incomplete) = stager.push(&replacement_sps, Some(&active));
        assert!(incomplete.is_none());
        let (_, after_invalidation) = stager.push(&slice, None);
        assert!(
            after_invalidation.is_none(),
            "invalidated PPS must not be reused"
        );
    }

    #[test]
    fn h264_sps_replacement_requires_a_fresh_referencing_pps() {
        let sps_old = [0, 0, 0, 1, 0x67, 0x4d, 0, 0x28, 0x4a, 0xa8, 0x14, 0x01];
        let sps_new = [0, 0, 0, 1, 0x67, 0x4d, 0, 0x29, 0x4a, 0xa8, 0x14, 0x01];
        let pps_ref_sps_one = [0, 0, 0, 1, 0x68, 0x4a];
        let mut stager = H264ParameterSetStager::default();

        let (_, initial) = stager.push(
            &[sps_old.as_slice(), pps_ref_sps_one.as_slice()].concat(),
            None,
        );
        let active = initial.expect("initial SPS/PPS pair");
        assert_eq!(h264_sps_id(&active.0), Some(1));
        assert_eq!(h264_pps_ids(&active.1), Some((1, 1)));

        let (_, stale_pair) = stager.push(&sps_new, Some(&active));
        assert!(stale_pair.is_none(), "old PPS must be invalidated");

        let (_, refreshed) = stager.push(&pps_ref_sps_one, Some(&active));
        let refreshed = refreshed.expect("fresh PPS completes replacement");
        assert_eq!(refreshed.0, sps_new[4..]);
        assert_eq!(refreshed.1, pps_ref_sps_one[4..]);
    }

    #[test]
    fn h264_sps_replacement_and_pps_in_same_access_unit_are_order_independent() {
        let sps_old = [0, 0, 0, 1, 0x67, 0x4d, 0, 0x28, 0x4a, 0xa8, 0x14, 0x01];
        let sps_new = [0, 0, 0, 1, 0x67, 0x4d, 0, 0x29, 0x4a, 0xa8, 0x14, 0x01];
        let pps = [0, 0, 0, 1, 0x68, 0x4a];

        for access_unit in [
            [sps_new.as_slice(), pps.as_slice()].concat(),
            [pps.as_slice(), sps_new.as_slice()].concat(),
        ] {
            let mut stager = H264ParameterSetStager::default();
            let (_, initial) = stager.push(&[sps_old.as_slice(), pps.as_slice()].concat(), None);
            let active = initial.expect("initial pair");
            let (_, updated) = stager.push(&access_unit, Some(&active));
            let updated = updated.expect("same-AU replacement pair");
            assert_eq!(updated.0, sps_new[4..]);
            assert_eq!(updated.1, pps[4..]);
        }
    }

    #[test]
    fn h264_parameter_set_stager_waits_for_matching_sps_reference_id() {
        let sps_id_zero = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps_refers_to_sps_one = [0, 0, 0, 1, 0x68, 0xa0];
        let pps_refers_to_sps_zero = [0, 0, 0, 1, 0x68, 0xce];
        let mut stager = H264ParameterSetStager::default();

        let (_, mismatch) = stager.push(
            &[sps_id_zero.as_slice(), pps_refers_to_sps_one.as_slice()].concat(),
            None,
        );
        assert!(mismatch.is_none());

        let (_, matched) = stager.push(&pps_refers_to_sps_zero, None);
        let pair = matched.expect("matching SPS/PPS identifiers should complete config");
        assert_eq!(h264_sps_id(&pair.0), Some(0));
        assert_eq!(h264_pps_ids(&pair.1), Some((0, 0)));
    }

    #[test]
    fn h264_parameter_set_stager_never_mixes_a_partial_new_pair_with_old_config() {
        let sps_a = [0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        let pps_a = [0, 0, 0, 1, 0x68, 0xce];
        let sps_b = [0, 0, 0, 1, 0x67, 0x4d, 0, 0x28, 0x4a, 0xa8, 0x14, 0x01];
        let pps_b = [0, 0, 0, 1, 0x68, 0xaa];
        let mut stager = H264ParameterSetStager::default();

        let (_, pair_a) = stager.push(&[sps_a.as_slice(), pps_a.as_slice()].concat(), None);
        let active_a = pair_a.expect("initial pair");
        assert_eq!(active_a.0, sps_a[4..]);
        assert_eq!(active_a.1, pps_a[4..]);

        let (saw_sps, partial) = stager.push(&sps_b, Some(&active_a));
        assert!(saw_sps);
        assert!(partial.is_none());

        // An unchanged PPS that references SPS id 0 cannot complete an
        // SPS id 1 update. The matching PPS arrives in a later access unit.
        let (saw_old_pps, old_pair) = stager.push(&pps_a, Some(&active_a));
        assert!(!saw_old_pps, "an unchanged cached PPS is not a new update");
        assert!(old_pair.is_none());
        let (saw_new_pps, pair_b) = stager.push(&pps_b, Some(&active_a));
        assert!(saw_new_pps);
        let active_b = pair_b.expect("matching replacement pair");
        assert_eq!(active_b.0, sps_b[4..]);
        assert_eq!(active_b.1, pps_b[4..]);

        // Repeated unchanged parameter sets do not create a false reconfigure.
        let (saw_unchanged, unchanged_pair) = stager.push(
            &[sps_b.as_slice(), pps_b.as_slice()].concat(),
            Some(&active_b),
        );
        assert!(!saw_unchanged);
        assert!(unchanged_pair.is_none());

        // The reverse case is also handled when only PPS changes and the
        // unchanged SPS appears earlier in the same access unit.
        let pps_c = [0, 0, 0, 1, 0x68, 0x4a];
        let (saw_pps_change, pair_c) = stager.push(
            &[sps_b.as_slice(), pps_c.as_slice()].concat(),
            Some(&active_b),
        );
        assert!(saw_pps_change);
        let active_c = pair_c.expect("PPS-only update still forms a complete pair");
        assert_eq!(active_c.0, sps_b[4..]);
        assert_eq!(active_c.1, pps_c[4..]);
    }

    #[test]
    fn decoder_initialization_retry_uses_bounded_exponential_backoff() {
        assert_eq!(decoder_init_retry_delay(0), Duration::from_millis(250));
        assert_eq!(decoder_init_retry_delay(1), Duration::from_millis(250));
        assert_eq!(decoder_init_retry_delay(2), Duration::from_millis(500));
        assert_eq!(decoder_init_retry_delay(3), Duration::from_secs(1));
        assert_eq!(decoder_init_retry_delay(4), Duration::from_secs(2));
        assert_eq!(decoder_init_retry_delay(5), Duration::from_secs(4));
        assert_eq!(decoder_init_retry_delay(6), Duration::from_secs(5));
        assert_eq!(decoder_init_retry_delay(u8::MAX), Duration::from_secs(5));
    }

    #[test]
    fn stream_idle_reset_requires_a_previous_access_unit_and_timeout() {
        let now = std::time::Instant::now();
        let unix_now = 1_000_000;
        assert!(!stream_idle_reset_due(None, unix_now, now, unix_now));
        assert!(!stream_idle_reset_due(Some(now), unix_now, now, unix_now));
        assert!(!stream_idle_reset_due(
            Some(now),
            unix_now + STREAM_IDLE_RESET_AFTER.as_millis() as u64,
            now + STREAM_IDLE_RESET_AFTER,
            unix_now + STREAM_IDLE_RESET_AFTER.as_millis() as u64
        ));
        assert!(!stream_idle_reset_due(
            Some(now),
            unix_now,
            now + STREAM_IDLE_RESET_AFTER,
            unix_now + STREAM_IDLE_RESET_AFTER.as_millis() as u64 - 1
        ));
        assert!(stream_idle_reset_due(
            Some(now),
            unix_now,
            now + STREAM_IDLE_RESET_AFTER,
            unix_now + STREAM_IDLE_RESET_AFTER.as_millis() as u64
        ));
    }

    #[test]
    fn decoder_recovery_backoff_defers_only_the_same_failed_configuration() {
        let now = std::time::Instant::now();
        let deadline = now + Duration::from_secs(1);

        assert!(decoder_retry_is_deferred(true, Some(deadline), now));
        assert!(!decoder_retry_is_deferred(false, Some(deadline), now));
        assert!(!decoder_retry_is_deferred(true, None, now));
        assert!(!decoder_retry_is_deferred(true, Some(deadline), deadline));
        assert!(!decoder_retry_is_deferred(
            true,
            Some(deadline),
            deadline + Duration::from_nanos(1)
        ));
    }

    #[test]
    fn decoder_waits_for_idr_after_startup_and_releases_reference_frames() {
        let non_idr = [0, 0, 0, 1, 0x41, 0xbb];
        let idr = [0, 0, 0, 1, 0x65, 0xbb];
        let mut waiting_for_idr = true;

        assert!(!should_submit_access_unit(&mut waiting_for_idr, &non_idr));
        assert!(waiting_for_idr);
        assert!(should_submit_access_unit(&mut waiting_for_idr, &idr));
        assert!(!waiting_for_idr);
        assert!(should_submit_access_unit(&mut waiting_for_idr, &non_idr));
    }

    #[test]
    fn external_access_unit_limit_matches_decoder_boundary() {
        assert!(!access_unit_exceeds_decode_limit(
            MAX_EXTERNAL_ACCESS_UNIT_BYTES
        ));
        assert!(access_unit_exceeds_decode_limit(
            MAX_EXTERNAL_ACCESS_UNIT_BYTES + 1
        ));
    }

    #[test]
    fn decoder_reenters_idr_gate_after_stream_reconfiguration() {
        let non_idr = [0, 0, 0, 1, 0x41, 0xbb];
        let idr = [0, 0, 0, 1, 0x65, 0xbb];
        let mut waiting_for_idr = false;

        assert!(should_submit_access_unit(&mut waiting_for_idr, &non_idr));
        waiting_for_idr = true;
        assert!(!should_submit_access_unit(&mut waiting_for_idr, &non_idr));
        assert!(should_submit_access_unit(&mut waiting_for_idr, &idr));
        assert!(!waiting_for_idr);
    }

    #[test]
    fn counts_h264_parameter_sets_and_idr_nals() {
        let access_unit = [
            0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0, 0, 0, 1, 0x65, 0xaa,
        ];
        assert_eq!(
            h264_parameter_and_keyframe_counts(&access_unit),
            (1, 1, true)
        );
        assert_eq!(
            h264_parameter_and_keyframe_counts(&[0, 0, 0, 1, 0x41, 0xbb]),
            (0, 0, false)
        );
    }

    #[test]
    fn builds_avcc_from_annex_b_parameter_sets() {
        let sps = [0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01, 0x6e, 0x40];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let avcc = build_avcc(&sps, &pps).expect("build avcC");
        let parsed = AvcConfiguration::parse(&avcc).expect("parse avcC");
        assert_eq!(parsed.sequence_parameter_sets, vec![sps.to_vec()]);
        assert_eq!(parsed.picture_parameter_sets, vec![pps.to_vec()]);
    }

    #[test]
    fn rejects_invalid_parameter_set_lengths() {
        assert!(build_avcc(&[0x67, 1, 2], &[0x68, 1]).is_err());
        assert!(build_avcc(&[0x67, 1, 2, 3], &[]).is_err());
        assert!(build_avcc(&[0x67, 1, 2, 3], &[0x68]).is_err());
    }

    #[test]
    fn rejects_parameter_sets_with_wrong_nal_types_or_forbidden_bit() {
        let valid_sps = [0x67, 0x42, 0x00, 0x1e];
        let valid_pps = [0x68, 0xce];

        assert!(build_avcc(&[0x68, 0x42, 0x00, 0x1e], &valid_pps).is_err());
        assert!(build_avcc(&[0xe7, 0x42, 0x00, 0x1e], &valid_pps).is_err());
        assert!(build_avcc(&valid_sps, &[0x67, 0xce]).is_err());
        assert!(build_avcc(&valid_sps, &[0xe8, 0xce]).is_err());
    }
}

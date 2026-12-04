//! AirPlay screen-mirroring video transport helpers.
//!
//! This module handles codec configuration, encrypted access-unit conversion,
//! bounded assembly, frame conversion, and the decoded-frame mailbox. FairPlay
//! key recovery is deliberately delegated to the authorized SAP provider boundary.

use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Unknown,
}

/// Parsed H.264 AVCDecoderConfigurationRecord (avcC) from AirPlay codec packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcConfiguration {
    pub profile: u8,
    pub compatibility: u8,
    pub level: u8,
    /// Number of bytes used for each NAL length in AVCC samples (1, 2, or 4).
    pub nal_length_size: usize,
    pub sequence_parameter_sets: Vec<Vec<u8>>,
    pub picture_parameter_sets: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvcConfigError {
    TooShort,
    UnsupportedVersion(u8),
    InvalidReservedBits,
    UnsupportedNalLengthSize,
    MissingSps,
    MissingPps,
    TruncatedSpsCount,
    TruncatedSpsLength,
    EmptySps,
    TruncatedSps,
    TruncatedPpsCount,
    TruncatedPpsLength,
    EmptyPps,
    TruncatedPps,
    TooManyParameterSets,
    TrailingData,
    InvalidNalLength,
    InvalidNalHeader,
    TruncatedNal,
    OutputTooLarge,
    InvalidSps,
    InvalidPps,
    InvalidSpsNalType(u8),
    InvalidPpsNalType(u8),
    ForbiddenSpsNalHeader,
    ForbiddenPpsNalHeader,
    InvalidSpsExtensionNalType(u8),
    SizeOverflow,
}

impl std::fmt::Display for AvcConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid AVC configuration: {self:?}")
    }
}

impl std::error::Error for AvcConfigError {}

const MAX_ANNEX_B_ACCESS_UNIT_BYTES: usize = 64 * 1024 * 1024;
const MAX_AVC_PARAMETER_SETS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptedAccessUnitError {
    MissingConfiguration,
    Crypto(super::mirror_crypto::MirrorCryptoError),
    Avc(AvcConfigError),
}

impl std::fmt::Display for EncryptedAccessUnitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingConfiguration => {
                formatter.write_str("cannot decrypt video before receiving AVC configuration")
            }
            Self::Crypto(error) => write!(formatter, "mirror payload decryption failed: {error}"),
            Self::Avc(error) => write!(formatter, "decrypted AVCC access unit is invalid: {error}"),
        }
    }
}

impl std::error::Error for EncryptedAccessUnitError {}

impl AvcConfiguration {
    /// Parse an ISO/IEC 14496-15 AVCDecoderConfigurationRecord.
    /// Parsing is bounded by the supplied slice and rejects malformed lengths.
    pub fn parse(data: &[u8]) -> Result<Self, AvcConfigError> {
        if data.len() < 7 {
            return Err(AvcConfigError::TooShort);
        }
        if data[0] != 1 {
            return Err(AvcConfigError::UnsupportedVersion(data[0]));
        }
        if data[4] & 0xfc != 0xfc || data[5] & 0xe0 != 0xe0 {
            return Err(AvcConfigError::InvalidReservedBits);
        }
        let nal_length_size = usize::from((data[4] & 0x03) + 1);
        if nal_length_size == 3 {
            return Err(AvcConfigError::UnsupportedNalLengthSize);
        }

        let mut offset = 6usize;
        let sps_count = usize::from(data[5] & 0x1f);
        if sps_count == 0 {
            return Err(AvcConfigError::MissingSps);
        }
        if sps_count > MAX_AVC_PARAMETER_SETS {
            return Err(AvcConfigError::TooManyParameterSets);
        }
        let mut sequence_parameter_sets = Vec::with_capacity(sps_count);
        for _ in 0..sps_count {
            if data.len().saturating_sub(offset) < 2 {
                return Err(AvcConfigError::TruncatedSpsLength);
            }
            let length = usize::from(u16::from_be_bytes([data[offset], data[offset + 1]]));
            offset += 2;
            if length == 0 {
                return Err(AvcConfigError::EmptySps);
            }
            let end = offset
                .checked_add(length)
                .ok_or(AvcConfigError::SizeOverflow)?;
            if end > data.len() {
                return Err(AvcConfigError::TruncatedSps);
            }
            let nal = &data[offset..end];
            if nal[0] & 0x80 != 0 {
                return Err(AvcConfigError::ForbiddenSpsNalHeader);
            }
            let nal_type = nal[0] & 0x1f;
            if nal_type != 7 {
                return Err(AvcConfigError::InvalidSpsNalType(nal_type));
            }
            sequence_parameter_sets.push(nal.to_vec());
            offset = end;
        }

        if offset >= data.len() {
            return Err(AvcConfigError::TruncatedPpsCount);
        }
        let pps_count = usize::from(data[offset]);
        offset += 1;
        if pps_count == 0 {
            return Err(AvcConfigError::MissingPps);
        }
        if pps_count > MAX_AVC_PARAMETER_SETS {
            return Err(AvcConfigError::TooManyParameterSets);
        }
        let mut picture_parameter_sets = Vec::with_capacity(pps_count);
        for _ in 0..pps_count {
            if data.len().saturating_sub(offset) < 2 {
                return Err(AvcConfigError::TruncatedPpsLength);
            }
            let length = usize::from(u16::from_be_bytes([data[offset], data[offset + 1]]));
            offset += 2;
            if length == 0 {
                return Err(AvcConfigError::EmptyPps);
            }
            let end = offset
                .checked_add(length)
                .ok_or(AvcConfigError::SizeOverflow)?;
            if end > data.len() {
                return Err(AvcConfigError::TruncatedPps);
            }
            let nal = &data[offset..end];
            if nal[0] & 0x80 != 0 {
                return Err(AvcConfigError::ForbiddenPpsNalHeader);
            }
            let nal_type = nal[0] & 0x1f;
            if nal_type != 8 {
                return Err(AvcConfigError::InvalidPpsNalType(nal_type));
            }
            picture_parameter_sets.push(nal.to_vec());
            offset = end;
        }

        // High-profile avcC records may append chroma/bit-depth and SPS-extension
        // fields. They are not needed for the H.264 decoder input path; retain
        // strict framing by accepting only the standard optional extension shape.
        if offset < data.len() {
            let profile_has_extension = matches!(
                data[1],
                100 | 110 | 122 | 144 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
            );
            if !profile_has_extension || data.len() - offset < 4 {
                return Err(AvcConfigError::TrailingData);
            }
            // Apple AirPlay senders may emit this optional high-profile
            // extension with the three reserved-bit groups cleared to zero
            // instead of the ISO/IEC all-ones pattern. Accept that narrowly
            // defined variant, but reject mixed/other reserved-bit patterns.
            let extension_reserved = [
                data[offset] & 0xfc,
                data[offset + 1] & 0xf8,
                data[offset + 2] & 0xf8,
            ];
            if extension_reserved != [0xfc, 0xf8, 0xf8] && extension_reserved != [0x00, 0x00, 0x00]
            {
                return Err(AvcConfigError::InvalidReservedBits);
            }
            offset += 3;
            let extension_count = usize::from(data[offset]);
            offset += 1;
            if extension_count > MAX_AVC_PARAMETER_SETS {
                return Err(AvcConfigError::TooManyParameterSets);
            }
            for _ in 0..extension_count {
                if data.len().saturating_sub(offset) < 2 {
                    return Err(AvcConfigError::TruncatedSpsLength);
                }
                let length = usize::from(u16::from_be_bytes([data[offset], data[offset + 1]]));
                offset += 2;
                if length == 0 {
                    return Err(AvcConfigError::EmptySps);
                }
                let end = offset
                    .checked_add(length)
                    .ok_or(AvcConfigError::SizeOverflow)?;
                if end > data.len() {
                    return Err(AvcConfigError::TruncatedSps);
                }
                let nal_type = data[offset] & 0x1f;
                if data[offset] & 0x80 != 0 || nal_type != 13 {
                    return Err(AvcConfigError::InvalidSpsExtensionNalType(nal_type));
                }
                offset = end;
            }
        }
        if offset != data.len() {
            return Err(AvcConfigError::TrailingData);
        }

        Ok(Self {
            profile: data[1],
            compatibility: data[2],
            level: data[3],
            nal_length_size,
            sequence_parameter_sets,
            picture_parameter_sets,
        })
    }

    /// Return SPS/PPS with Annex-B start codes for decoder initialization.
    pub fn parameter_sets_annex_b(&self) -> Vec<u8> {
        let mut output = Vec::new();
        for nal in self
            .sequence_parameter_sets
            .iter()
            .chain(self.picture_parameter_sets.iter())
        {
            output.extend_from_slice(&[0, 0, 0, 1]);
            output.extend_from_slice(nal);
        }
        output
    }

    /// Convert one AVCC length-prefixed access unit to Annex-B.
    pub fn access_unit_to_annex_b(&self, data: &[u8]) -> Result<Vec<u8>, AvcConfigError> {
        // AvcConfiguration is public and may be constructed without parse(),
        // so validate the prefix width again at this API boundary.
        if !matches!(self.nal_length_size, 1 | 2 | 4) {
            return Err(AvcConfigError::UnsupportedNalLengthSize);
        }
        if data.is_empty() {
            return Err(AvcConfigError::InvalidNalLength);
        }
        if data.len() > MAX_ANNEX_B_ACCESS_UNIT_BYTES {
            return Err(AvcConfigError::OutputTooLarge);
        }

        let mut offset = 0usize;
        // The four-byte start codes are accounted for incrementally below;
        // don't reserve an unchecked input-size-plus-overhead allocation.
        let mut output = Vec::with_capacity(data.len());
        while offset < data.len() {
            if data.len().saturating_sub(offset) < self.nal_length_size {
                return Err(AvcConfigError::InvalidNalLength);
            }
            let mut length = 0usize;
            for byte in &data[offset..offset + self.nal_length_size] {
                length = length
                    .checked_mul(256)
                    .and_then(|value| value.checked_add(usize::from(*byte)))
                    .ok_or(AvcConfigError::SizeOverflow)?;
            }
            offset += self.nal_length_size;
            if length == 0 {
                return Err(AvcConfigError::InvalidNalLength);
            }
            let end = offset
                .checked_add(length)
                .ok_or(AvcConfigError::SizeOverflow)?;
            if end > data.len() {
                return Err(AvcConfigError::TruncatedNal);
            }
            // AVCC carries complete H.264 NAL units, not RTP packetization
            // units. Reject forbidden_zero_bit and the unspecified type 0
            // before forwarding bytes to the decoder.
            let nal_header = data[offset];
            let nal_type = nal_header & 0x1f;
            if nal_header & 0x80 != 0 || nal_type == 0 {
                return Err(AvcConfigError::InvalidNalHeader);
            }
            let next_length = output
                .len()
                .checked_add(4)
                .and_then(|value| value.checked_add(length))
                .ok_or(AvcConfigError::SizeOverflow)?;
            if next_length > MAX_ANNEX_B_ACCESS_UNIT_BYTES {
                return Err(AvcConfigError::OutputTooLarge);
            }
            output.extend_from_slice(&[0, 0, 0, 1]);
            output.extend_from_slice(&data[offset..end]);
            offset = end;
        }
        Ok(output)
    }
}

/// Coded picture dimensions parsed from an H.264 sequence parameter set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvcVideoDimensions {
    pub width: u32,
    pub height: u32,
}

/// H.264 VUI matrix coefficients relevant to NV12-to-RGB conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvcColorMatrix {
    /// BT.601 matrix with studio/limited-range luma.
    Bt601,
    /// BT.709 matrix with studio/limited-range luma.
    Bt709,
    /// BT.601 matrix with full-range luma.
    Bt601Full,
    /// BT.709 matrix with full-range luma.
    Bt709Full,
    /// Matrix unspecified; renderer may use its resolution-based fallback.
    Unspecified,
    /// Full-range signal with unspecified matrix; renderer may infer only the matrix.
    UnspecifiedFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AvcSpsInfo {
    dimensions: AvcVideoDimensions,
    color_matrix: AvcColorMatrix,
}

impl AvcConfiguration {
    /// Read the dimensions from the first SPS in this configuration.
    ///
    /// Returns None when the avcC record did not contain an SPS. Malformed or
    /// unsupported SPS syntax is rejected instead of guessing a frame size.
    pub fn video_dimensions(&self) -> Result<Option<AvcVideoDimensions>, AvcConfigError> {
        self.sequence_parameter_sets
            .first()
            .map(|sps| parse_h264_sps_info(sps).map(|info| info.dimensions))
            .transpose()
    }

    /// Read the first SPS VUI matrix coefficients when present.
    ///
    /// Unspecified or absent VUI metadata is reported explicitly so renderers
    /// can apply a documented fallback instead of pretending it was signaled.
    pub fn video_color_matrix(&self) -> Result<Option<AvcColorMatrix>, AvcConfigError> {
        self.sequence_parameter_sets
            .first()
            .map(|sps| parse_h264_sps_info(sps).map(|info| info.color_matrix))
            .transpose()
    }
}

fn parse_h264_sps_dimensions(sps: &[u8]) -> Result<AvcVideoDimensions, AvcConfigError> {
    parse_h264_sps_info(sps).map(|info| info.dimensions)
}

fn parse_h264_sps_info(sps: &[u8]) -> Result<AvcSpsInfo, AvcConfigError> {
    if sps.len() < 4 || sps[0] & 0x80 != 0 || sps[0] & 0x1f != 7 {
        return Err(AvcConfigError::InvalidSps);
    }

    let mut rbsp = Vec::with_capacity(sps.len().saturating_sub(1));
    let mut zero_count = 0usize;
    let mut index = 1usize;
    while index < sps.len() {
        let byte = sps[index];
        if zero_count >= 2 && byte == 3 {
            if index + 1 >= sps.len() || sps[index + 1] > 3 {
                return Err(AvcConfigError::InvalidSps);
            }
            zero_count = 2;
            index += 1;
            continue;
        }
        rbsp.push(byte);
        zero_count = if byte == 0 {
            zero_count.saturating_add(1)
        } else {
            0
        };
        index += 1;
    }

    let mut bits = H264BitReader::new(&rbsp);
    let profile_idc = bits.read_bits(8)?;
    let constraint_flags = bits.read_bits(8)?;
    if constraint_flags & 0x03 != 0 {
        return Err(AvcConfigError::InvalidSps);
    }
    let _level_idc = bits.read_bits(8)?;
    let _seq_parameter_set_id = bits.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane = false;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135 | 144
    ) {
        chroma_format_idc = bits.read_ue()?;
        if chroma_format_idc > 3 {
            return Err(AvcConfigError::InvalidSps);
        }
        if chroma_format_idc == 3 {
            separate_colour_plane = bits.read_bit()?;
        }
        let bit_depth_luma_minus8 = bits.read_ue()?;
        let bit_depth_chroma_minus8 = bits.read_ue()?;
        if bit_depth_luma_minus8 > 6 || bit_depth_chroma_minus8 > 6 {
            return Err(AvcConfigError::InvalidSps);
        }
        let _qpprime_y_zero_transform_bypass_flag = bits.read_bit()?;
        if bits.read_bit()? {
            let list_count = if chroma_format_idc == 3 { 12 } else { 8 };
            for list_index in 0..list_count {
                if bits.read_bit()? {
                    skip_scaling_list(&mut bits, if list_index < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let log2_max_frame_num_minus4 = bits.read_ue()?;
    if log2_max_frame_num_minus4 > 12 {
        return Err(AvcConfigError::InvalidSps);
    }
    let pic_order_cnt_type = bits.read_ue()?;
    match pic_order_cnt_type {
        0 => {
            if bits.read_ue()? > 12 {
                return Err(AvcConfigError::InvalidSps);
            }
        }
        1 => {
            let _delta_pic_order_always_zero_flag = bits.read_bit()?;
            let _offset_for_non_ref_pic = bits.read_se()?;
            let _offset_for_top_to_bottom_field = bits.read_se()?;
            let cycle_count = bits.read_ue()?;
            if cycle_count > 255 {
                return Err(AvcConfigError::InvalidSps);
            }
            for _ in 0..cycle_count {
                let _offset_for_ref_frame = bits.read_se()?;
            }
        }
        2 => {}
        _ => return Err(AvcConfigError::InvalidSps),
    }

    let _max_num_ref_frames = bits.read_ue()?;
    let _gaps_in_frame_num_value_allowed_flag = bits.read_bit()?;
    let pic_width_in_mbs_minus1 = bits.read_ue()?;
    let pic_height_in_map_units_minus1 = bits.read_ue()?;
    let frame_mbs_only_flag = bits.read_bit()?;
    if !frame_mbs_only_flag {
        let _mb_adaptive_frame_field_flag = bits.read_bit()?;
    }
    let _direct_8x8_inference_flag = bits.read_bit()?;

    let (crop_left, crop_right, crop_top, crop_bottom) = if bits.read_bit()? {
        (
            bits.read_ue()?,
            bits.read_ue()?,
            bits.read_ue()?,
            bits.read_ue()?,
        )
    } else {
        (0, 0, 0, 0)
    };

    let frame_factor = if frame_mbs_only_flag { 1u64 } else { 2u64 };
    let coded_width = u64::from(pic_width_in_mbs_minus1)
        .checked_add(1)
        .and_then(|value| value.checked_mul(16))
        .ok_or(AvcConfigError::InvalidSps)?;
    let coded_height = u64::from(pic_height_in_map_units_minus1)
        .checked_add(1)
        .and_then(|value| value.checked_mul(16))
        .and_then(|value| value.checked_mul(frame_factor))
        .ok_or(AvcConfigError::InvalidSps)?;

    let chroma_array_type = if separate_colour_plane {
        0
    } else {
        chroma_format_idc
    };
    let (sub_width_c, sub_height_c) = match chroma_array_type {
        0 => (1u64, 1u64),
        1 => (2, 2),
        2 => (2, 1),
        3 => (1, 1),
        _ => return Err(AvcConfigError::InvalidSps),
    };
    let crop_unit_x = if chroma_array_type == 0 {
        1
    } else {
        sub_width_c
    };
    let crop_unit_y = if chroma_array_type == 0 {
        frame_factor
    } else {
        sub_height_c * frame_factor
    };
    let crop_x = u64::from(crop_left)
        .checked_add(u64::from(crop_right))
        .and_then(|value| value.checked_mul(crop_unit_x))
        .ok_or(AvcConfigError::InvalidSps)?;
    let crop_y = u64::from(crop_top)
        .checked_add(u64::from(crop_bottom))
        .and_then(|value| value.checked_mul(crop_unit_y))
        .ok_or(AvcConfigError::InvalidSps)?;
    let width = coded_width
        .checked_sub(crop_x)
        .ok_or(AvcConfigError::InvalidSps)?;
    let height = coded_height
        .checked_sub(crop_y)
        .ok_or(AvcConfigError::InvalidSps)?;
    if width == 0
        || height == 0
        || width > u64::from(MAX_FRAME_DIMENSION)
        || height > u64::from(MAX_FRAME_DIMENSION)
    {
        return Err(AvcConfigError::InvalidSps);
    }

    let dimensions = AvcVideoDimensions {
        width: u32::try_from(width).map_err(|_| AvcConfigError::InvalidSps)?,
        height: u32::try_from(height).map_err(|_| AvcConfigError::InvalidSps)?,
    };
    let color_matrix = if bits.read_bit()? {
        parse_h264_vui_color_matrix(&mut bits)?
    } else {
        AvcColorMatrix::Unspecified
    };

    Ok(AvcSpsInfo {
        dimensions,
        color_matrix,
    })
}

fn avc_color_matrix_from_vui(matrix_coefficients: u32, full_range: bool) -> AvcColorMatrix {
    match (matrix_coefficients, full_range) {
        (1, false) => AvcColorMatrix::Bt709,
        (5 | 6, false) => AvcColorMatrix::Bt601,
        (1, true) => AvcColorMatrix::Bt709Full,
        (5 | 6, true) => AvcColorMatrix::Bt601Full,
        (_, false) => AvcColorMatrix::Unspecified,
        (_, true) => AvcColorMatrix::UnspecifiedFull,
    }
}

fn parse_h264_vui_color_matrix(
    bits: &mut H264BitReader<'_>,
) -> Result<AvcColorMatrix, AvcConfigError> {
    if bits.read_bit()? {
        let aspect_ratio_idc = bits.read_bits(8)?;
        if aspect_ratio_idc == 255 {
            bits.read_bits(16)?;
            bits.read_bits(16)?;
        }
    }
    if bits.read_bit()? {
        bits.read_bit()?;
    }
    let mut matrix = AvcColorMatrix::Unspecified;
    if bits.read_bit()? {
        bits.read_bits(3)?; // video_format
        let full_range = bits.read_bit()?;
        if bits.read_bit()? {
            let _colour_primaries = bits.read_bits(8)?;
            let _transfer_characteristics = bits.read_bits(8)?;
            matrix = avc_color_matrix_from_vui(bits.read_bits(8)?, full_range);
        } else if full_range {
            matrix = AvcColorMatrix::UnspecifiedFull;
        }
    }
    if bits.read_bit()? {
        bits.read_ue()?;
        bits.read_ue()?;
    }
    if bits.read_bit()? {
        bits.read_bits(32)?;
        bits.read_bits(32)?;
        bits.read_bit()?;
    }
    let nal_hrd = bits.read_bit()?;
    if nal_hrd {
        skip_h264_hrd_parameters(bits)?;
    }
    let vcl_hrd = bits.read_bit()?;
    if vcl_hrd {
        skip_h264_hrd_parameters(bits)?;
    }
    if nal_hrd || vcl_hrd {
        bits.read_bit()?;
    }
    bits.read_bit()?; // pic_struct_present_flag
    if bits.read_bit()? {
        bits.read_bit()?; // motion_vectors_over_pic_boundaries_flag
        bits.read_ue()?;
        bits.read_ue()?;
        bits.read_ue()?;
        bits.read_ue()?;
        bits.read_ue()?;
        bits.read_ue()?;
    }
    Ok(matrix)
}

fn skip_h264_hrd_parameters(bits: &mut H264BitReader<'_>) -> Result<(), AvcConfigError> {
    let cpb_count_minus1 = bits.read_ue()?;
    if cpb_count_minus1 > 31 {
        return Err(AvcConfigError::InvalidSps);
    }
    bits.read_bits(4)?; // bit_rate_scale
    bits.read_bits(4)?; // cpb_size_scale
    for _ in 0..=cpb_count_minus1 {
        bits.read_ue()?;
        bits.read_ue()?;
        bits.read_bit()?;
    }
    bits.read_bits(5)?;
    bits.read_bits(5)?;
    bits.read_bits(5)?;
    bits.read_bits(5)?;
    Ok(())
}

fn skip_scaling_list(bits: &mut H264BitReader<'_>, size: usize) -> Result<(), AvcConfigError> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta_scale = bits.read_se()?;
            next_scale =
                (i64::from(last_scale) + i64::from(delta_scale) + 256).rem_euclid(256) as i32;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Ok(())
}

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

    fn read_bit(&mut self) -> Result<bool, AvcConfigError> {
        let byte_index = self.bit_offset / 8;
        let bit_index = 7 - (self.bit_offset % 8);
        let byte = *self
            .bytes
            .get(byte_index)
            .ok_or(AvcConfigError::InvalidSps)?;
        self.bit_offset = self
            .bit_offset
            .checked_add(1)
            .ok_or(AvcConfigError::InvalidSps)?;
        Ok((byte >> bit_index) & 1 != 0)
    }

    fn read_bits(&mut self, count: usize) -> Result<u32, AvcConfigError> {
        if count > 32 {
            return Err(AvcConfigError::InvalidSps);
        }
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | u32::from(self.read_bit()?);
        }
        Ok(value)
    }

    fn read_ue(&mut self) -> Result<u32, AvcConfigError> {
        let mut leading_zero_bits = 0usize;
        while !self.read_bit()? {
            leading_zero_bits += 1;
            if leading_zero_bits > 31 {
                return Err(AvcConfigError::InvalidSps);
            }
        }
        let suffix = self.read_bits(leading_zero_bits)?;
        ((1u64 << leading_zero_bits) - 1)
            .checked_add(u64::from(suffix))
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(AvcConfigError::InvalidSps)
    }

    fn read_se(&mut self) -> Result<i32, AvcConfigError> {
        let code_num = self.read_ue()?;
        let magnitude =
            i32::try_from(code_num.div_ceil(2)).map_err(|_| AvcConfigError::InvalidSps)?;
        Ok(if code_num & 1 == 0 {
            -magnitude
        } else {
            magnitude
        })
    }
}

/// Decrypt one encrypted type-110 video payload and convert its AVCC NAL
/// units to Annex-B for the H.264 decoder. The cipher must belong to this
/// stream and must be called exactly once for every video payload in order.
pub fn decrypt_access_unit_to_annex_b(
    configuration: &AvcConfiguration,
    cipher: &mut super::mirror_crypto::MirrorStreamCipher,
    encrypted_payload: &[u8],
) -> Result<Vec<u8>, EncryptedAccessUnitError> {
    // The decrypted AVCC buffer is transient key-adjacent media data.
    // Zeroize it on every return path after producing the decoder-owned
    // Annex-B access unit.
    let mut plaintext = zeroize::Zeroizing::new(encrypted_payload.to_vec());
    cipher
        .decrypt_packet(&mut plaintext)
        .map_err(EncryptedAccessUnitError::Crypto)?;
    configuration
        .access_unit_to_annex_b(&plaintext)
        .map_err(EncryptedAccessUnitError::Avc)
}

/// Converts sender NTP timestamps into a stream-relative Media Foundation time base.
///
/// AirPlay mirror headers carry unsigned NTP 32.32 timestamps. Media Foundation
/// sample times are signed 100-nanosecond units, so using the raw header value
/// directly would produce incorrect timing (and overflow). The first timestamp
/// establishes zero; wrapping subtraction handles the NTP seconds-era rollover.
/// Cumulative diagnostics for sender timestamps observed in TCP packet order.
///
/// Packet-order regressions are diagnostic only: H.264 presentation timestamps
/// can be reordered relative to decode/transport order, so these counters never
/// reject a packet or change the timestamp passed to Media Foundation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MirrorTimestampDiagnostics {
    pub samples: u64,
    pub duplicate_timestamps: u64,
    pub backwards_or_ambiguous_steps: u64,
    pub forward_gaps_over_one_second: u64,
    pub invalid_origin_deltas: u64,
}

/// Converts sender NTP timestamps into a stream-relative Media Foundation time base.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MirrorPresentationClock {
    origin: Option<u64>,
    previous: Option<u64>,
    diagnostics: MirrorTimestampDiagnostics,
}

impl MirrorPresentationClock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn diagnostics(&self) -> MirrorTimestampDiagnostics {
        self.diagnostics
    }

    /// Convert an NTP 32.32 timestamp to 100-nanosecond units from stream start.
    /// Returns None for a timestamp more than half an NTP era from the origin.
    /// Packet-order anomalies are counted but deliberately do not affect acceptance.
    pub fn to_media_time_100ns(&mut self, timestamp: u64) -> Option<i64> {
        self.diagnostics.samples = self.diagnostics.samples.saturating_add(1);
        if let Some(previous) = self.previous {
            let step = timestamp.wrapping_sub(previous);
            if step == 0 {
                self.diagnostics.duplicate_timestamps =
                    self.diagnostics.duplicate_timestamps.saturating_add(1);
            } else if step > i64::MAX as u64 {
                self.diagnostics.backwards_or_ambiguous_steps = self
                    .diagnostics
                    .backwards_or_ambiguous_steps
                    .saturating_add(1);
            } else if step > (1u64 << 32) {
                self.diagnostics.forward_gaps_over_one_second = self
                    .diagnostics
                    .forward_gaps_over_one_second
                    .saturating_add(1);
            }
        }
        self.previous = Some(timestamp);

        let origin = *self.origin.get_or_insert(timestamp);
        let delta = timestamp.wrapping_sub(origin);
        if delta > i64::MAX as u64 {
            self.diagnostics.invalid_origin_deltas =
                self.diagnostics.invalid_origin_deltas.saturating_add(1);
            return None;
        }
        let units = (u128::from(delta) * 10_000_000u128) >> 32;
        i64::try_from(units).ok()
    }
}

/// Result of processing one packet from the TCP mirror stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorPacketOutcome {
    CodecConfigurationUpdated {
        profile: u8,
        level: u8,
        nal_length_size: usize,
        sps_count: usize,
        pps_count: usize,
    },
    InvalidCodecConfiguration(AvcConfigError),
    /// Video bytes are deliberately held back until the negotiated encryption
    /// mode and FairPlay-derived AES key are available.
    VideoWaitingForDecryption {
        payload_bytes: usize,
        has_configuration: bool,
    },
    Heartbeat,
    ControlMetadata,
}

/// Bounds decoder construction attempts for one accepted AVC configuration.
///
/// The initial attempt and one retry are allowed. Repeated identical avcC
/// packets cannot trigger unbounded Media Foundation activation attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoderInitializationPolicy {
    attempts: u8,
    max_attempts: u8,
}

impl Default for DecoderInitializationPolicy {
    fn default() -> Self {
        Self {
            attempts: 0,
            max_attempts: 3,
        }
    }
}

impl DecoderInitializationPolicy {
    /// Reserve an initialization attempt, returning false when the budget is spent.
    pub fn begin_attempt(&mut self) -> bool {
        if self.attempts >= self.max_attempts {
            return false;
        }
        self.attempts += 1;
        true
    }

    /// Reset the budget when a different codec configuration is accepted.
    pub fn reset(&mut self) {
        self.attempts = 0;
    }

    /// Reserve a decoder initialization for the current packet's configuration.
    ///
    /// A duplicate never replaces a healthy pipeline and only consumes the
    /// remaining retry budget when initialization previously failed. A new
    /// configuration starts a fresh budget. Non-configuration packets do
    /// not trigger decoder construction.
    pub fn should_initialize(
        &mut self,
        is_codec_configuration: bool,
        duplicate_configuration: bool,
        decoder_ready: bool,
    ) -> bool {
        if !is_codec_configuration {
            return false;
        }
        if duplicate_configuration {
            return !decoder_ready && self.begin_attempt();
        }
        self.reset();
        self.begin_attempt()
    }

    /// Clear the retry budget after the decoder has initialized successfully.
    ///
    /// A later reconnect can still fail while rebuilding that decoder; it must
    /// be allowed a fresh bounded recovery attempt for the same avcC record.
    pub fn record_success(&mut self) {
        self.attempts = 0;
    }

    /// Number of attempts made for the current codec configuration.
    pub fn attempts(&self) -> u8 {
        self.attempts
    }
}

/// Tracks codec configuration for one AirPlay mirror TCP session.
///
/// This stage validates and remembers avcC packets, but never assumes video
/// payloads are plaintext. The stream can optionally encrypt video packets.
#[derive(Debug, Default)]
pub struct MirrorStreamProcessor {
    configuration: Option<AvcConfiguration>,
}

impl MirrorStreamProcessor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn configuration(&self) -> Option<&AvcConfiguration> {
        self.configuration.as_ref()
    }

    /// Decrypt one video payload using this stream's accepted AVC
    /// configuration. The cipher is advanced only after configuration exists.
    /// Call once per video packet, in receive order, with the stream's cipher.
    pub fn decrypt_video_packet(
        &self,
        cipher: &mut super::mirror_crypto::MirrorStreamCipher,
        encrypted_payload: &[u8],
    ) -> Result<Vec<u8>, EncryptedAccessUnitError> {
        let configuration = self
            .configuration
            .as_ref()
            .ok_or(EncryptedAccessUnitError::MissingConfiguration)?;
        decrypt_access_unit_to_annex_b(configuration, cipher, encrypted_payload)
    }

    pub fn process_packet(
        &mut self,
        packet_type: super::media::ScreenMirrorPacketType,
        payload: &[u8],
    ) -> MirrorPacketOutcome {
        match packet_type {
            super::media::ScreenMirrorPacketType::CodecConfiguration => {
                match AvcConfiguration::parse(payload) {
                    Ok(configuration) => {
                        let outcome = MirrorPacketOutcome::CodecConfigurationUpdated {
                            profile: configuration.profile,
                            level: configuration.level,
                            nal_length_size: configuration.nal_length_size,
                            sps_count: configuration.sequence_parameter_sets.len(),
                            pps_count: configuration.picture_parameter_sets.len(),
                        };
                        self.configuration = Some(configuration);
                        outcome
                    }
                    Err(error) => {
                        // A malformed replacement invalidates the previous
                        // configuration too: continuing with stale SPS/PPS
                        // could decode packets using the wrong stream geometry.
                        self.configuration = None;
                        MirrorPacketOutcome::InvalidCodecConfiguration(error)
                    }
                }
            }
            super::media::ScreenMirrorPacketType::Video => {
                MirrorPacketOutcome::VideoWaitingForDecryption {
                    payload_bytes: payload.len(),
                    has_configuration: self.configuration.is_some(),
                }
            }
            super::media::ScreenMirrorPacketType::Heartbeat => MirrorPacketOutcome::Heartbeat,
            super::media::ScreenMirrorPacketType::ControlMetadata => {
                MirrorPacketOutcome::ControlMetadata
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    pub timestamp: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub struct AccessUnitAssembler {
    queue: VecDeque<AccessUnit>,
    max_bytes: usize,
    buffered_bytes: usize,
}

impl AccessUnitAssembler {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            max_bytes: max_bytes.max(1),
            buffered_bytes: 0,
        }
    }

    pub fn push(&mut self, unit: AccessUnit) -> bool {
        // Empty access units consume queue metadata but no byte budget. Reject
        // them so repeated empty pushes cannot grow this supposedly bounded
        // queue without limit.
        if unit.payload.is_empty() || unit.payload.len() > self.max_bytes {
            return false;
        }

        while self.buffered_bytes > self.max_bytes.saturating_sub(unit.payload.len()) {
            let Some(old) = self.queue.pop_front() else {
                break;
            };
            self.buffered_bytes = self.buffered_bytes.saturating_sub(old.payload.len());
        }

        // The subtraction-based capacity check above guarantees this addition
        // cannot overflow and never exceeds max_bytes.
        self.buffered_bytes += unit.payload.len();
        self.queue.push_back(unit);
        true
    }

    pub fn pop(&mut self) -> Option<AccessUnit> {
        let unit = self.queue.pop_front()?;
        self.buffered_bytes = self.buffered_bytes.saturating_sub(unit.payload.len());
        Some(unit)
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }
}

pub fn detect_annex_b_codec(data: &[u8]) -> VideoCodec {
    let mut i = 0;
    while i + 4 <= data.len() {
        let start_len = if data[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if i + 3 <= data.len() && data[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };

        let nal = i + start_len;
        if nal >= data.len() {
            break;
        }

        let h264_type = data[nal] & 0x1f;
        let hevc_type = (data[nal] >> 1) & 0x3f;

        if matches!(h264_type, 5 | 7 | 8 | 9 | 1) {
            return VideoCodec::H264;
        }

        if matches!(hevc_type, 19 | 20 | 21 | 32 | 33 | 34) {
            return VideoCodec::Hevc;
        }

        i = nal + 1;
    }

    VideoCodec::Unknown
}

/// A NAL unit found in an Annex-B byte stream. The slice excludes its start code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalUnit<'a> {
    pub bytes: &'a [u8],
    pub start_offset: usize,
    pub start_code_len: usize,
}

/// Find the next Annex-B start code (three or four bytes).
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while index + 3 <= data.len() {
        if data[index..].starts_with(&[0, 0, 1]) {
            return Some((index, 3));
        }
        if index + 4 <= data.len() && data[index..].starts_with(&[0, 0, 0, 1]) {
            return Some((index, 4));
        }
        index += 1;
    }
    None
}

/// Return true when non-zero bytes precede the first Annex-B start code.
pub fn annex_b_has_invalid_leading_bytes(data: &[u8]) -> bool {
    let Some((start, _)) = find_start_code(data, 0) else {
        return false;
    };
    data[..start].iter().any(|byte| *byte != 0)
}

/// Return true when an Annex-B stream contains an empty NAL unit.
pub fn annex_b_has_empty_nal(data: &[u8]) -> bool {
    let Some((mut start, mut code_len)) = find_start_code(data, 0) else {
        return false;
    };

    loop {
        let payload_start = start + code_len;
        let next = find_start_code(data, payload_start);
        let mut payload_end = next.map_or(data.len(), |(offset, _)| offset);
        while payload_end > payload_start && data[payload_end - 1] == 0 {
            payload_end -= 1;
        }
        if payload_start == payload_end {
            return true;
        }

        match next {
            Some((next_start, next_code_len)) => {
                start = next_start;
                code_len = next_code_len;
            }
            None => return false,
        }
    }
}

/// Split an Annex-B stream into NAL units without copying the payload.
pub fn split_annex_b(data: &[u8]) -> Vec<NalUnit<'_>> {
    let mut units = Vec::new();
    let Some((mut start, mut code_len)) = find_start_code(data, 0) else {
        return units;
    };

    loop {
        let payload_start = start + code_len;
        let next = find_start_code(data, payload_start);
        let raw_payload_end = next.map_or(data.len(), |(offset, _)| offset);
        // Annex-B permits trailing_zero_8bits between NAL units and at the
        // end of the byte stream. They are framing bytes, not part of the NAL.
        let mut payload_end = raw_payload_end;
        while payload_end > payload_start && data[payload_end - 1] == 0 {
            payload_end -= 1;
        }

        if payload_start < payload_end {
            units.push(NalUnit {
                bytes: &data[payload_start..payload_end],
                start_offset: start,
                start_code_len: code_len,
            });
        }

        match next {
            Some((next_start, next_code_len)) => {
                start = next_start;
                code_len = next_code_len;
            }
            None => break,
        }
    }

    units
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalUnitKind {
    H264Slice,
    H264Idr,
    H264Sps,
    H264Pps,
    H264Aud,
    HevcSlice,
    HevcIdr,
    HevcVps,
    HevcSps,
    HevcPps,
    HevcAud,
    Other,
    Invalid,
}

/// Classify a NAL unit after the codec has been negotiated or identified.
pub fn classify_nal(codec: VideoCodec, nal: &[u8]) -> NalUnitKind {
    if nal.is_empty() {
        return NalUnitKind::Invalid;
    }

    match codec {
        VideoCodec::H264 => {
            // forbidden_zero_bit is required to be zero by the H.264 spec.
            if nal[0] & 0x80 != 0 {
                return NalUnitKind::Invalid;
            }
            match nal[0] & 0x1f {
                1..=4 => NalUnitKind::H264Slice,
                5 => NalUnitKind::H264Idr,
                7 => NalUnitKind::H264Sps,
                8 => NalUnitKind::H264Pps,
                9 => NalUnitKind::H264Aud,
                _ => NalUnitKind::Other,
            }
        }
        VideoCodec::Hevc => {
            // HEVC has a two-byte NAL header: forbidden_zero_bit must be
            // clear and temporal_id_plus1 (the low three bits) cannot be zero.
            if nal.len() < 2 || nal[0] & 0x80 != 0 || nal[1] & 0x07 == 0 {
                return NalUnitKind::Invalid;
            }
            // This receiver currently supports only single-layer HEVC streams.
            // Reject non-zero nuh_layer_id rather than passing an unsupported
            // multilayer NAL to a decoder configured for the base layer.
            let layer_id = ((nal[0] & 0x01) << 5) | (nal[1] >> 3);
            if layer_id != 0 {
                return NalUnitKind::Invalid;
            }
            match (nal[0] >> 1) & 0x3f {
                0..=31 => {
                    if matches!((nal[0] >> 1) & 0x3f, 19 | 20) {
                        NalUnitKind::HevcIdr
                    } else {
                        NalUnitKind::HevcSlice
                    }
                }
                32 => NalUnitKind::HevcVps,
                33 => NalUnitKind::HevcSps,
                34 => NalUnitKind::HevcPps,
                35 => NalUnitKind::HevcAud,
                _ => NalUnitKind::Other,
            }
        }
        VideoCodec::Unknown => NalUnitKind::Invalid,
    }
}

/// Recovery gate for a decoder that has lost its reference pictures.
///
/// While waiting for a fresh IDR, callers must continue decrypting packets to
/// preserve the stream cipher position, but must not submit delta pictures.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IdrRecoveryGate {
    waiting: bool,
    awaiting_first_frame: bool,
}

impl IdrRecoveryGate {
    pub fn begin_wait(&mut self) {
        self.waiting = true;
        self.awaiting_first_frame = false;
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting
    }

    /// True after an IDR was submitted but before the decoder publishes output.
    pub fn is_awaiting_first_frame(&self) -> bool {
        self.awaiting_first_frame
    }

    pub fn should_submit(&self, contains_idr: bool) -> bool {
        !self.waiting || contains_idr
    }

    /// Record that the decoder accepted an IDR access unit. This permits
    /// subsequent reference pictures to be submitted, but does not claim that
    /// a frame is already visible.
    pub fn record_idr_submitted(&mut self) {
        self.waiting = false;
        self.awaiting_first_frame = true;
    }

    /// Complete recovery only after a decoded frame is actually published.
    pub fn record_frame_published(&mut self) {
        self.awaiting_first_frame = false;
    }
}

/// Return whether an Annex-B H.264 access unit contains an IDR NAL unit.
///
/// This is used after decoder recovery: non-IDR pictures depend on reference
/// frames that the replacement decoder does not have yet.
pub fn access_unit_contains_h264_idr(data: &[u8]) -> bool {
    split_annex_b(data)
        .iter()
        .any(|unit| classify_nal(VideoCodec::H264, unit.bytes) == NalUnitKind::H264Idr)
}

/// Collect codec parameter sets from one Annex-B configuration buffer.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CodecParameterSets {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl CodecParameterSets {
    pub fn update_from_annex_b(&mut self, codec: VideoCodec, data: &[u8]) -> usize {
        let mut updated = 0;
        for unit in split_annex_b(data) {
            let kind = classify_nal(codec, unit.bytes);
            // Require the complete codec-specific NAL header and at least
            // minimal payload before replacing a previously usable set.
            let minimum_len = match (codec, kind) {
                (VideoCodec::H264, NalUnitKind::H264Sps) => 4,
                (VideoCodec::H264, NalUnitKind::H264Pps) => 2,
                (
                    VideoCodec::Hevc,
                    NalUnitKind::HevcVps | NalUnitKind::HevcSps | NalUnitKind::HevcPps,
                ) => 3,
                _ => continue,
            };
            if unit.bytes.len() < minimum_len {
                continue;
            }
            let slot = match kind {
                NalUnitKind::H264Sps | NalUnitKind::HevcSps => &mut self.sps,
                NalUnitKind::H264Pps | NalUnitKind::HevcPps => &mut self.pps,
                NalUnitKind::HevcVps => &mut self.vps,
                _ => continue,
            };
            *slot = Some(unit.bytes.to_vec());
            updated += 1;
        }
        updated
    }

    pub fn is_ready(&self, codec: VideoCodec) -> bool {
        self.sps.is_some()
            && self.pps.is_some()
            && (codec != VideoCodec::Hevc || self.vps.is_some())
    }
}

/// Maximum accepted decoded-frame dimension. Prevents hostile media metadata
/// from causing unbounded allocations in the presentation pipeline.
pub const MAX_FRAME_DIMENSION: u32 = 8192;

/// Maximum decoded frame retained by the preview mailbox (128 MiB).
/// This caps retained memory independently of the dimension limit.
pub const MAX_BGRA_FRAME_BYTES: usize = 128 * 1024 * 1024;

/// A decoded NV12 frame borrowed from a decoder output buffer.
#[derive(Debug, Clone, Copy)]
pub struct Nv12Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub y_stride: usize,
    pub uv_stride: usize,
    pub data: &'a [u8],
}

/// Owned NV12 frame copied from the decoder and retained until the UI uploads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedNv12Frame {
    pub width: u32,
    pub height: u32,
    /// Byte distance between consecutive luma rows.
    pub y_stride: usize,
    /// Byte distance between consecutive interleaved chroma rows.
    pub uv_stride: usize,
    /// Presentation timestamp in the stream-relative Media Foundation 100ns time base.
    /// `None` means the decoder did not provide an output timestamp.
    pub presentation_time_100ns: Option<i64>,
    /// Matrix signaled by the stream SPS VUI, or Unspecified when absent.
    pub color_matrix: AvcColorMatrix,
    pub data: Vec<u8>,
}

/// A decoded frame retained in its native pixel format until presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedVideoFrame {
    Bgra(BgraFrame),
    Nv12(OwnedNv12Frame),
}

/// Packed 32-bit BGRA frame suitable for upload to a desktop graphics surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Vec<u8>,
}

/// A single-slot, latest-frame mailbox shared by the decoder worker and UI.
///
/// Publishing replaces any stale frame instead of building an unbounded
/// queue. The UI can therefore always consume the newest available image
/// without allowing rendering lag to grow over time.
/// Pixel formats accepted by the native presentation boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPixelFormat {
    Bgra8,
    Nv12,
}

/// Metadata passed to a renderer independently of the backing GPU resource.
/// Timestamps use a monotonic nanosecond clock domain supplied by the producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameMetadata {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: VideoPixelFormat,
    pub timestamp_ns: u64,
}

/// Snapshot of bounded latest-frame handoff activity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LatestFrameMailboxStats {
    pub published: u64,
    pub replaced_before_consumption: u64,
    pub consumed: u64,
    /// Sum of producer-to-consumer mailbox residence time for consumed frames.
    pub consumed_age_total_nanos: u64,
    /// Maximum producer-to-consumer mailbox residence time observed.
    pub consumed_age_max_nanos: u64,
    pub cleared: u64,
    /// Number of explicit mailbox clear operations, including empty mailboxes.
    pub clear_events: u64,
    pub pending: bool,
}

// Reserve a distinct high-bit range for each mailbox lifetime. The low
// 32 bits are available for per-mailbox clears, so a snapshot from a stopped
// receiver can never match a newly-created receiver's generation.
static NEXT_MAILBOX_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub struct LatestFrameMailbox {
    sequence: AtomicU64,
    published: AtomicU64,
    replaced_before_consumption: AtomicU64,
    consumed: AtomicU64,
    consumed_age_total_nanos: AtomicU64,
    consumed_age_max_nanos: AtomicU64,
    cleared: AtomicU64,
    clear_events: AtomicU64,
    /// Incremented on every clear so snapshots already held by UI work can be rejected.
    generation: AtomicU64,
    frame: Mutex<Option<(u64, u64, Arc<DecodedVideoFrame>, Instant)>>,
}

#[derive(Debug, Clone)]
pub struct FrameSnapshot {
    pub sequence: u64,
    /// Stream generation captured when this frame was published.
    pub generation: u64,
    pub frame: Arc<DecodedVideoFrame>,
    /// Monotonic instant at which this frame entered the latest-frame mailbox.
    pub enqueued_at: Instant,
}

impl Default for LatestFrameMailbox {
    fn default() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            published: AtomicU64::new(0),
            replaced_before_consumption: AtomicU64::new(0),
            consumed: AtomicU64::new(0),
            consumed_age_total_nanos: AtomicU64::new(0),
            consumed_age_max_nanos: AtomicU64::new(0),
            cleared: AtomicU64::new(0),
            clear_events: AtomicU64::new(0),
            generation: AtomicU64::new(
                NEXT_MAILBOX_GENERATION.fetch_add(1u64 << 32, Ordering::Relaxed),
            ),
            frame: Mutex::new(None),
        }
    }
}

impl LatestFrameMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a decoded frame, replacing the previous unconsumed frame.
    ///
    /// Validate dimensions, stride and backing storage before retaining bytes
    /// from a decoder or other untrusted media source.
    pub fn publish(&self, frame: BgraFrame) -> Result<u64, FrameMailboxError> {
        if frame.width == 0 || frame.height == 0 {
            return Err(FrameMailboxError::ZeroDimension);
        }
        if frame.width > MAX_FRAME_DIMENSION || frame.height > MAX_FRAME_DIMENSION {
            return Err(FrameMailboxError::DimensionTooLarge);
        }
        let row_bytes = usize::try_from(frame.width)
            .ok()
            .and_then(|width| width.checked_mul(4))
            .ok_or(FrameMailboxError::InvalidStride)?;
        if frame.stride < row_bytes {
            return Err(FrameMailboxError::InvalidStride);
        }
        // The final row only needs its visible pixel bytes; decoder buffers
        // are not required to include padding after the last row.
        let rows_before_last =
            usize::try_from(frame.height - 1).map_err(|_| FrameMailboxError::InvalidStride)?;
        let required_bytes = frame
            .stride
            .checked_mul(rows_before_last)
            .and_then(|bytes| bytes.checked_add(row_bytes))
            .ok_or(FrameMailboxError::InvalidStride)?;
        if required_bytes > MAX_BGRA_FRAME_BYTES {
            return Err(FrameMailboxError::FrameTooLarge);
        }
        if frame.data.len() < required_bytes {
            return Err(FrameMailboxError::BufferTooSmall);
        }
        self.publish_frame(DecodedVideoFrame::Bgra(frame))
    }

    /// Publish an owned NV12 frame without converting it to BGRA on the decoder worker.
    pub fn publish_nv12(&self, frame: OwnedNv12Frame) -> Result<u64, FrameMailboxError> {
        self.publish_nv12_inner(frame, None)
    }

    /// Publish only while the owning media session is still active.
    ///
    /// The running flag is checked while holding the mailbox lock, making
    /// shutdown's false-store followed by clear atomic with respect to publish.
    pub(crate) fn publish_nv12_if_running(
        &self,
        frame: OwnedNv12Frame,
        running: &std::sync::atomic::AtomicBool,
    ) -> Result<u64, FrameMailboxError> {
        self.publish_nv12_inner(frame, Some(running))
    }

    fn publish_nv12_inner(
        &self,
        frame: OwnedNv12Frame,
        running: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<u64, FrameMailboxError> {
        if frame.width == 0 || frame.height == 0 {
            return Err(FrameMailboxError::ZeroDimension);
        }
        if frame.width > MAX_FRAME_DIMENSION || frame.height > MAX_FRAME_DIMENSION {
            return Err(FrameMailboxError::DimensionTooLarge);
        }
        if frame.width % 2 != 0 || frame.height % 2 != 0 {
            return Err(FrameMailboxError::InvalidDimensions);
        }
        let width = usize::try_from(frame.width).map_err(|_| FrameMailboxError::InvalidStride)?;
        let height = usize::try_from(frame.height).map_err(|_| FrameMailboxError::InvalidStride)?;
        if frame.y_stride < width || frame.uv_stride < width {
            return Err(FrameMailboxError::InvalidStride);
        }
        let y_bytes = frame
            .y_stride
            .checked_mul(height)
            .ok_or(FrameMailboxError::InvalidStride)?;
        let uv_required = frame
            .uv_stride
            .checked_mul(height / 2 - 1)
            .and_then(|bytes| bytes.checked_add(width))
            .ok_or(FrameMailboxError::InvalidStride)?;
        let required = y_bytes
            .checked_add(uv_required)
            .ok_or(FrameMailboxError::InvalidStride)?;
        if required > MAX_BGRA_FRAME_BYTES {
            return Err(FrameMailboxError::FrameTooLarge);
        }
        if frame.data.len() < required {
            return Err(FrameMailboxError::BufferTooSmall);
        }
        self.publish_frame_if_running(DecodedVideoFrame::Nv12(frame), running)
    }

    fn publish_frame(&self, frame: DecodedVideoFrame) -> Result<u64, FrameMailboxError> {
        self.publish_frame_if_running(frame, None)
    }

    fn publish_frame_if_running(
        &self,
        frame: DecodedVideoFrame,
        running: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<u64, FrameMailboxError> {
        let mut slot = self.frame.lock().map_err(|_| FrameMailboxError::Poisoned)?;
        if let Some(running) = running {
            if !running.load(Ordering::Acquire) {
                return Err(FrameMailboxError::SessionStopped);
            }
        }
        let sequence = self.sequence.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let generation = self.generation.load(Ordering::Acquire);
        if slot.is_some() {
            self.replaced_before_consumption
                .fetch_add(1, Ordering::Relaxed);
        }
        *slot = Some((sequence, generation, Arc::new(frame), Instant::now()));
        self.published.fetch_add(1, Ordering::Relaxed);
        Ok(sequence)
    }

    /// Take the newest frame. A frame is returned to at most one consumer.
    pub fn take_latest(&self) -> Result<Option<FrameSnapshot>, FrameMailboxError> {
        let mut slot = self.frame.lock().map_err(|_| FrameMailboxError::Poisoned)?;
        let snapshot = slot
            .take()
            .map(|(sequence, generation, frame, enqueued_at)| FrameSnapshot {
                sequence,
                generation,
                frame,
                enqueued_at,
            });
        if let Some(snapshot) = snapshot.as_ref() {
            let age_nanos = snapshot
                .enqueued_at
                .elapsed()
                .as_nanos()
                .min(u64::MAX as u128) as u64;
            self.consumed.fetch_add(1, Ordering::Relaxed);
            let _ = self.consumed_age_total_nanos.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |total| Some(total.saturating_add(age_nanos)),
            );
            self.consumed_age_max_nanos
                .fetch_max(age_nanos, Ordering::Relaxed);
        }
        Ok(snapshot)
    }

    /// Discard any pending frame, for example when a mirror session stops.
    pub fn clear(&self) -> Result<(), FrameMailboxError> {
        let mut slot = self.frame.lock().map_err(|_| FrameMailboxError::Poisoned)?;
        if slot.take().is_some() {
            self.cleared.fetch_add(1, Ordering::Relaxed);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.clear_events.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Return whether a previously consumed snapshot still belongs to the active stream.
    pub fn is_generation_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }

    /// Read counters without consuming the pending frame.
    pub fn stats(&self) -> Result<LatestFrameMailboxStats, FrameMailboxError> {
        let pending = self
            .frame
            .lock()
            .map_err(|_| FrameMailboxError::Poisoned)?
            .is_some();
        Ok(LatestFrameMailboxStats {
            published: self.published.load(Ordering::Relaxed),
            replaced_before_consumption: self.replaced_before_consumption.load(Ordering::Relaxed),
            consumed: self.consumed.load(Ordering::Relaxed),
            consumed_age_total_nanos: self.consumed_age_total_nanos.load(Ordering::Relaxed),
            consumed_age_max_nanos: self.consumed_age_max_nanos.load(Ordering::Relaxed),
            cleared: self.cleared.load(Ordering::Relaxed),
            clear_events: self.clear_events.load(Ordering::Acquire),
            pending,
        })
    }

    pub fn has_pending_frame(&self) -> Result<bool, FrameMailboxError> {
        let slot = self.frame.lock().map_err(|_| FrameMailboxError::Poisoned)?;
        Ok(slot.is_some())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMailboxError {
    Poisoned,
    ZeroDimension,
    DimensionTooLarge,
    InvalidStride,
    InvalidDimensions,
    BufferTooSmall,
    FrameTooLarge,
    SessionStopped,
}

impl std::fmt::Display for FrameMailboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Poisoned => f.write_str("decoded-frame mailbox lock is poisoned"),
            Self::ZeroDimension => f.write_str("decoded frame has a zero dimension"),
            Self::DimensionTooLarge => f.write_str("decoded frame exceeds the maximum dimension"),
            Self::InvalidStride => f.write_str("decoded frame has an invalid row stride"),
            Self::InvalidDimensions => f.write_str("NV12 frame dimensions must be even"),
            Self::BufferTooSmall => {
                f.write_str("decoded frame buffer is smaller than its dimensions")
            }
            Self::FrameTooLarge => {
                f.write_str("decoded frame exceeds the maximum retained frame size")
            }
            Self::SessionStopped => f.write_str("media session stopped before frame publication"),
        }
    }
}

impl std::error::Error for FrameMailboxError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameConversionError {
    ZeroDimension,
    OddNv12Dimension,
    DimensionTooLarge,
    InvalidStride,
    BufferTooSmall,
    FrameTooLarge,
    SizeOverflow,
    Cancelled,
}

impl std::fmt::Display for FrameConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::ZeroDimension => "frame dimensions must be non-zero",
            Self::OddNv12Dimension => "NV12 frame dimensions must be even",
            Self::DimensionTooLarge => "frame dimensions exceed the configured limit",
            Self::InvalidStride => "NV12 plane stride is smaller than its row width",
            Self::BufferTooSmall => "NV12 buffer does not contain all declared rows",
            Self::FrameTooLarge => "converted BGRA frame exceeds the 128 MiB limit",
            Self::SizeOverflow => "frame allocation size overflowed",
            Self::Cancelled => "frame conversion was cancelled",
        };
        f.write_str(message)
    }
}

impl std::error::Error for FrameConversionError {}

/// Normalize a bottom-up contiguous NV12 buffer into top-down row order.
///
/// Media Foundation represents a negative default stride as a bottom-up
/// image. The Y plane and interleaved UV plane must each have their own row
/// order reversed before the normal NV12 converter can consume the buffer.
pub(super) fn normalize_nv12_bottom_up(
    data: &mut [u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Result<(), FrameConversionError> {
    if width == 0 || height == 0 {
        return Err(FrameConversionError::ZeroDimension);
    }
    if width > MAX_FRAME_DIMENSION || height > MAX_FRAME_DIMENSION {
        return Err(FrameConversionError::DimensionTooLarge);
    }
    if width % 2 != 0 || height % 2 != 0 {
        return Err(FrameConversionError::OddNv12Dimension);
    }
    let width = usize::try_from(width).map_err(|_| FrameConversionError::SizeOverflow)?;
    let height = usize::try_from(height).map_err(|_| FrameConversionError::SizeOverflow)?;
    if stride < width {
        return Err(FrameConversionError::InvalidStride);
    }

    let y_bytes = stride
        .checked_mul(height)
        .ok_or(FrameConversionError::SizeOverflow)?;
    let uv_rows = height / 2;
    let uv_bytes = stride
        .checked_mul(uv_rows)
        .ok_or(FrameConversionError::SizeOverflow)?;
    let required = y_bytes
        .checked_add(uv_bytes)
        .ok_or(FrameConversionError::SizeOverflow)?;
    if data.len() < required {
        return Err(FrameConversionError::BufferTooSmall);
    }

    fn reverse_plane_rows(data: &mut [u8], offset: usize, rows: usize, stride: usize) {
        for row in 0..rows / 2 {
            let top_start = offset + row * stride;
            let bottom_start = offset + (rows - 1 - row) * stride;
            let (before_bottom, bottom_and_after) = data.split_at_mut(bottom_start);
            before_bottom[top_start..top_start + stride]
                .swap_with_slice(&mut bottom_and_after[..stride]);
        }
    }

    reverse_plane_rows(data, 0, height, stride);
    reverse_plane_rows(data, y_bytes, uv_rows, stride);
    Ok(())
}

impl<'a> Nv12Frame<'a> {
    /// Convert limited-range BT.601 NV12 into an owned BGRA frame.
    ///
    /// The input layout is Y plane followed by interleaved UV plane. Strides
    /// may include row padding; the output is tightly packed BGRA.
    pub fn to_bgra(self) -> Result<BgraFrame, FrameConversionError> {
        self.to_bgra_cancellable(|| false)
    }

    /// Convert NV12 while checking a caller-provided cancellation condition
    /// once per output row. This bounds shutdown latency without coupling the
    /// video module to a particular synchronization primitive.
    pub fn to_bgra_cancellable(
        self,
        is_cancelled: impl FnMut() -> bool,
    ) -> Result<BgraFrame, FrameConversionError> {
        self.to_bgra_cancellable_with_color_matrix(AvcColorMatrix::Bt601, is_cancelled)
    }

    /// Convert NV12 using the matrix and range signaled by the SPS VUI.
    pub fn to_bgra_with_color_matrix(
        self,
        color_matrix: AvcColorMatrix,
    ) -> Result<BgraFrame, FrameConversionError> {
        self.to_bgra_cancellable_with_color_matrix(color_matrix, || false)
    }

    /// Range-aware NV12 conversion with cooperative cancellation.
    pub fn to_bgra_cancellable_with_color_matrix(
        self,
        color_matrix: AvcColorMatrix,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<BgraFrame, FrameConversionError> {
        let width = usize::try_from(self.width).map_err(|_| FrameConversionError::SizeOverflow)?;
        let height =
            usize::try_from(self.height).map_err(|_| FrameConversionError::SizeOverflow)?;

        if width == 0 || height == 0 {
            return Err(FrameConversionError::ZeroDimension);
        }
        if self.width > MAX_FRAME_DIMENSION || self.height > MAX_FRAME_DIMENSION {
            return Err(FrameConversionError::DimensionTooLarge);
        }
        if width % 2 != 0 || height % 2 != 0 {
            return Err(FrameConversionError::OddNv12Dimension);
        }
        if self.y_stride < width || self.uv_stride < width {
            return Err(FrameConversionError::InvalidStride);
        }

        // The UV plane begins after the full pitched Y plane, but the
        // final UV row only needs its visible interleaved samples. Media
        // Foundation buffers may omit padding after that final row.
        let y_bytes = self
            .y_stride
            .checked_mul(height)
            .ok_or(FrameConversionError::SizeOverflow)?;
        let uv_rows_before_last = height / 2 - 1;
        let uv_required = self
            .uv_stride
            .checked_mul(uv_rows_before_last)
            .and_then(|bytes| bytes.checked_add(width))
            .ok_or(FrameConversionError::SizeOverflow)?;
        let required = y_bytes
            .checked_add(uv_required)
            .ok_or(FrameConversionError::SizeOverflow)?;

        let output_stride = width
            .checked_mul(4)
            .ok_or(FrameConversionError::SizeOverflow)?;
        let output_len = output_stride
            .checked_mul(height)
            .ok_or(FrameConversionError::SizeOverflow)?;
        if output_len > MAX_BGRA_FRAME_BYTES {
            return Err(FrameConversionError::FrameTooLarge);
        }
        if self.data.len() < required {
            return Err(FrameConversionError::BufferTooSmall);
        }
        let mut output = vec![0u8; output_len];
        let uv_base = y_bytes;
        let (use_bt709, full_range) = match color_matrix {
            AvcColorMatrix::Bt601 => (false, false),
            AvcColorMatrix::Bt709 => (true, false),
            AvcColorMatrix::Bt601Full => (false, true),
            AvcColorMatrix::Bt709Full => (true, true),
            AvcColorMatrix::Unspecified => (self.width >= 1280 || self.height >= 720, false),
            AvcColorMatrix::UnspecifiedFull => (self.width >= 1280 || self.height >= 720, true),
        };
        let (coefficients, y_offset, y_scale) = match (use_bt709, full_range) {
            (false, false) => (
                (1.596027_f32, -0.391762_f32, -0.812968_f32, 2.017232_f32),
                16.0,
                1.164383,
            ),
            (true, false) => (
                (1.792741_f32, -0.213249_f32, -0.532909_f32, 2.112402_f32),
                16.0,
                1.164383,
            ),
            (false, true) => (
                (1.402000_f32, -0.344136_f32, -0.714136_f32, 1.772000_f32),
                0.0,
                1.0,
            ),
            (true, true) => (
                (1.574800_f32, -0.187324_f32, -0.468124_f32, 1.855600_f32),
                0.0,
                1.0,
            ),
        };

        for row in 0..height {
            if is_cancelled() {
                return Err(FrameConversionError::Cancelled);
            }
            let y_row = row * self.y_stride;
            let uv_row = uv_base + (row / 2) * self.uv_stride;
            for col in 0..width {
                let y = i32::from(self.data[y_row + col]);
                let uv_index = uv_row + (col / 2) * 2;
                let u = i32::from(self.data[uv_index]) - 128;
                let v = i32::from(self.data[uv_index + 1]) - 128;

                let (r, g, b) = if !use_bt709 && !full_range {
                    // Preserve the legacy integer BT.601 limited-range path.
                    let c = (y - 16).max(0);
                    (
                        ((298 * c + 409 * v + 128) >> 8).clamp(0, 255) as u8,
                        ((298 * c - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8,
                        ((298 * c + 516 * u + 128) >> 8).clamp(0, 255) as u8,
                    )
                } else {
                    let luma = ((y as f32 - y_offset) * y_scale).max(0.0);
                    let cb = u as f32;
                    let cr = v as f32;
                    (
                        (luma + coefficients.0 * cr).clamp(0.0, 255.0) as u8,
                        (luma + coefficients.1 * cb + coefficients.2 * cr).clamp(0.0, 255.0) as u8,
                        (luma + coefficients.3 * cb).clamp(0.0, 255.0) as u8,
                    )
                };

                let out = row * output_stride + col * 4;
                output[out] = b;
                output[out + 1] = g;
                output[out + 2] = r;
                output[out + 3] = 255;
            }
        }

        Ok(BgraFrame {
            width: self.width,
            height: self.height,
            stride: output_stride,
            data: output,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_presentation_clock_converts_ntp_fraction_to_100ns_units() {
        let mut clock = MirrorPresentationClock::new();
        let origin = (100u64 << 32) | 0x4000_0000;
        assert_eq!(clock.to_media_time_100ns(origin), Some(0));
        assert_eq!(
            clock.to_media_time_100ns(origin + 0x8000_0000),
            Some(5_000_000)
        );
        assert_eq!(
            clock.to_media_time_100ns(origin + (2u64 << 32)),
            Some(20_000_000)
        );
    }

    #[test]
    fn mirror_presentation_clock_handles_ntp_era_wrap_and_rejects_ambiguous_delta() {
        let mut clock = MirrorPresentationClock::new();
        let origin = u64::MAX - 0x7fff_ffff;
        assert_eq!(clock.to_media_time_100ns(origin), Some(0));
        assert_eq!(
            clock.to_media_time_100ns(origin.wrapping_add(0x4000_0000)),
            Some(2_500_000)
        );
        let mut ambiguous = MirrorPresentationClock::new();
        assert_eq!(ambiguous.to_media_time_100ns(0), Some(0));
        assert_eq!(ambiguous.to_media_time_100ns(1u64 << 63), None);
    }

    #[test]
    fn mirror_presentation_clock_reports_packet_order_anomalies_without_rejecting_valid_pts() {
        let mut clock = MirrorPresentationClock::new();
        let origin = 100u64 << 32;
        assert_eq!(clock.to_media_time_100ns(origin), Some(0));
        assert_eq!(
            clock.to_media_time_100ns(origin + (1u64 << 31)),
            Some(5_000_000)
        );
        assert_eq!(
            clock.to_media_time_100ns(origin + (1u64 << 31)),
            Some(5_000_000)
        );
        // A presentation-time regression is recorded, not rejected.
        assert_eq!(
            clock.to_media_time_100ns(origin + (1u64 << 30)),
            Some(2_500_000)
        );
        // A forward jump greater than one second is observable.
        assert_eq!(
            clock.to_media_time_100ns(origin + (3u64 << 32)),
            Some(30_000_000)
        );
        // A timestamp before the stream origin is ambiguous relative to this
        // stream epoch and is the only case rejected by the conversion.
        assert_eq!(clock.to_media_time_100ns(origin - 1), None);

        let diagnostics = clock.diagnostics();
        assert_eq!(diagnostics.samples, 6);
        assert_eq!(diagnostics.duplicate_timestamps, 1);
        assert_eq!(diagnostics.backwards_or_ambiguous_steps, 2);
        assert_eq!(diagnostics.forward_gaps_over_one_second, 1);
        assert_eq!(diagnostics.invalid_origin_deltas, 1);
    }

    #[test]
    fn nal_classifier_rejects_forbidden_header_bits_and_invalid_hevc_temporal_id() {
        assert_eq!(
            classify_nal(VideoCodec::H264, &[0xe5]),
            NalUnitKind::Invalid
        );
        assert_eq!(
            classify_nal(VideoCodec::H264, &[0x65]),
            NalUnitKind::H264Idr
        );

        assert_eq!(
            classify_nal(VideoCodec::Hevc, &[0x80, 0x01]),
            NalUnitKind::Invalid
        );
        assert_eq!(
            classify_nal(VideoCodec::Hevc, &[0x26, 0x00]),
            NalUnitKind::Invalid
        );
        assert_eq!(
            classify_nal(VideoCodec::Hevc, &[0x26, 0x01]),
            NalUnitKind::HevcIdr
        );
        // nuh_layer_id is split across bit 0 of byte 0 and bits 3..7 of byte 1.
        assert_eq!(
            classify_nal(VideoCodec::Hevc, &[0x27, 0x01]),
            NalUnitKind::Invalid
        );
        assert_eq!(
            classify_nal(VideoCodec::Hevc, &[0x26, 0x09]),
            NalUnitKind::Invalid
        );
        assert_eq!(
            classify_nal(VideoCodec::Hevc, &[0x42]),
            NalUnitKind::Invalid
        );
    }

    #[test]
    fn idr_recovery_gate_stays_closed_until_an_idr_is_accepted() {
        let mut gate = IdrRecoveryGate::default();
        assert!(!gate.is_waiting());
        assert!(gate.should_submit(false));

        gate.begin_wait();
        assert!(gate.is_waiting());
        assert!(!gate.should_submit(false));
        assert!(gate.should_submit(true));

        // Merely seeing an IDR is not enough; production records acceptance
        // only after the decoder accepts the IDR access unit.
        assert!(gate.is_waiting());
        gate.record_idr_submitted();
        assert!(!gate.is_waiting());
        assert!(gate.is_awaiting_first_frame());
        assert!(gate.should_submit(false));

        // Decoder input acceptance is not equivalent to visible output.
        gate.record_frame_published();
        assert!(!gate.is_awaiting_first_frame());

        // A later decoder reset must discard any previous first-frame wait.
        gate.record_idr_submitted();
        assert!(gate.is_awaiting_first_frame());
        gate.begin_wait();
        assert!(gate.is_waiting());
        assert!(!gate.is_awaiting_first_frame());
        assert!(!gate.should_submit(false));
    }

    #[test]
    fn h264_idr_gate_detects_idr_across_annex_b_prefixes_and_mixed_access_units() {
        let idr_with_four_byte_prefix = [0, 0, 0, 1, 0x65, 0x88];
        assert!(access_unit_contains_h264_idr(&idr_with_four_byte_prefix));

        let idr_with_three_byte_prefix = [0, 0, 1, 0x65, 0x88];
        assert!(access_unit_contains_h264_idr(&idr_with_three_byte_prefix));

        let delta_only = [0, 0, 0, 1, 0x41, 0x9a, 0x22];
        assert!(!access_unit_contains_h264_idr(&delta_only));

        let mixed_access_unit = [0, 0, 1, 0x41, 0x9a, 0x22, 0, 0, 0, 1, 0x65, 0x88];
        assert!(access_unit_contains_h264_idr(&mixed_access_unit));

        // A typical recovery access unit may carry SPS/PPS before its IDR.
        let parameter_sets_and_idr = [
            0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0, 0, 1, 0x68, 0xee, 0x3c, 0, 0, 0, 1, 0x65, 0x88,
        ];
        assert!(access_unit_contains_h264_idr(&parameter_sets_and_idr));

        // A truncated start code / empty NAL must not open the recovery gate.
        let empty_nal = [0, 0, 0, 1];
        assert!(!access_unit_contains_h264_idr(&empty_nal));

        let malformed_header = [0, 0, 0, 1, 0xe5, 0x88];
        assert!(!access_unit_contains_h264_idr(&malformed_header));
    }

    #[test]
    fn annex_b_split_excludes_trailing_zero_bytes_from_each_nal() {
        let data = [0, 0, 0, 1, 0x67, 0x64, 0, 0, 0, 1, 0x68, 0xee, 0, 0];
        let units = split_annex_b(&data);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].bytes, &[0x67, 0x64]);
        assert_eq!(units[1].bytes, &[0x68, 0xee]);
    }

    #[test]
    fn decoder_initialization_decision_preserves_healthy_pipeline_and_bounds_retries() {
        let mut policy = DecoderInitializationPolicy::default();

        // First configuration reserves its initial attempt.
        assert!(policy.should_initialize(true, false, false));
        assert_eq!(policy.attempts(), 1);

        // A duplicate cannot churn a healthy decoder.
        assert!(!policy.should_initialize(true, true, true));
        assert_eq!(policy.attempts(), 1);

        // After failure, exactly one duplicate retry is allowed.
        assert!(policy.should_initialize(true, true, false));
        assert_eq!(policy.attempts(), 2);
        assert!(policy.should_initialize(true, true, false));
        assert_eq!(policy.attempts(), 3);
        assert!(!policy.should_initialize(true, true, false));
        assert_eq!(policy.attempts(), 3);

        // A genuinely new configuration gets a fresh budget.
        assert!(policy.should_initialize(true, false, false));
        assert_eq!(policy.attempts(), 1);

        // Video and heartbeat packets never initialize a decoder.
        assert!(!policy.should_initialize(false, false, false));
        assert_eq!(policy.attempts(), 1);
    }

    #[test]
    fn successful_decoder_initialization_rearms_reconnect_recovery_budget() {
        let mut policy = DecoderInitializationPolicy::default();

        assert!(policy.should_initialize(true, false, false));
        assert_eq!(policy.attempts(), 1);

        // The initial construction succeeds, so a later reconnect failure
        // must not inherit the old construction-attempt count.
        policy.record_success();
        assert_eq!(policy.attempts(), 0);

        // After reconnect drops the pipeline, a duplicate avcC can initialize
        // a replacement decoder using a fresh bounded budget.
        assert!(policy.should_initialize(true, true, false));
        assert_eq!(policy.attempts(), 1);

        // Success on the replacement also rearms the next recovery cycle.
        policy.record_success();
        assert_eq!(policy.attempts(), 0);
        assert!(!policy.should_initialize(true, true, true));
        assert_eq!(policy.attempts(), 0);
    }

    #[test]
    fn decoder_initialization_policy_allows_only_three_attempts_per_configuration() {
        let mut policy = DecoderInitializationPolicy::default();
        assert!(policy.begin_attempt());
        assert_eq!(policy.attempts(), 1);
        assert!(policy.begin_attempt());
        assert_eq!(policy.attempts(), 2);
        assert!(policy.begin_attempt());
        assert_eq!(policy.attempts(), 3);
        assert!(!policy.begin_attempt());
        assert_eq!(policy.attempts(), 3);

        policy.reset();
        assert_eq!(policy.attempts(), 0);
        assert!(policy.begin_attempt());
    }

    #[test]
    fn nv12_conversion_accepts_uv_plane_without_padding_after_last_row() {
        // 4x4 image with a six-byte row pitch. The UV plane starts after
        // all four pitched Y rows, but its final row has only four valid bytes.
        let mut data = vec![128u8; 6 * 4 + 6 + 4];
        data[..24].fill(100);
        data[24..].fill(128);
        let frame = Nv12Frame {
            width: 4,
            height: 4,
            y_stride: 6,
            uv_stride: 6,
            data: &data,
        };
        let converted = frame.to_bgra().expect("compact final UV row is valid");
        assert_eq!(converted.data.len(), 4 * 4 * 4);
    }

    #[test]
    fn nv12_full_range_conversion_preserves_black_and_white_luma() {
        let black = Nv12Frame {
            width: 2,
            height: 2,
            y_stride: 2,
            uv_stride: 2,
            data: &[0, 0, 0, 0, 128, 128],
        }
        .to_bgra_with_color_matrix(AvcColorMatrix::Bt601Full)
        .unwrap();
        assert_eq!(&black.data[..4], &[0, 0, 0, 255]);

        let white = Nv12Frame {
            width: 2,
            height: 2,
            y_stride: 2,
            uv_stride: 2,
            data: &[255, 255, 255, 255, 128, 128],
        }
        .to_bgra_with_color_matrix(AvcColorMatrix::Bt709Full)
        .unwrap();
        assert_eq!(&white.data[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn nv12_conversion_rejects_oversized_bgra_before_allocating() {
        let frame = Nv12Frame {
            width: MAX_FRAME_DIMENSION,
            height: MAX_FRAME_DIMENSION,
            y_stride: MAX_FRAME_DIMENSION as usize,
            uv_stride: MAX_FRAME_DIMENSION as usize,
            data: &[],
        };
        assert_eq!(frame.to_bgra(), Err(FrameConversionError::FrameTooLarge));
    }

    #[test]
    fn parses_baseline_sps_dimensions() {
        fn push_bits(bits: &mut Vec<bool>, value: u32, count: usize) {
            for shift in (0..count).rev() {
                bits.push((value >> shift) & 1 != 0);
            }
        }
        fn push_ue(bits: &mut Vec<bool>, value: u32) {
            let code = value + 1;
            let width = (u32::BITS - code.leading_zeros()) as usize;
            for _ in 0..width - 1 {
                bits.push(false);
            }
            push_bits(bits, code, width);
        }

        // Baseline profile, 40x30 macroblocks, progressive and uncropped.
        let mut bits = Vec::new();
        push_bits(&mut bits, 66, 8); // profile_idc
        push_bits(&mut bits, 0, 8); // constraint flags
        push_bits(&mut bits, 30, 8); // level_idc
        push_ue(&mut bits, 0); // seq_parameter_set_id
        push_ue(&mut bits, 0); // log2_max_frame_num_minus4
        push_ue(&mut bits, 0); // pic_order_cnt_type
        push_ue(&mut bits, 0); // log2_max_pic_order_cnt_lsb_minus4
        push_ue(&mut bits, 1); // max_num_ref_frames
        bits.push(false); // gaps_in_frame_num_value_allowed_flag
        push_ue(&mut bits, 39); // pic_width_in_mbs_minus1
        push_ue(&mut bits, 29); // pic_height_in_map_units_minus1
        bits.push(true); // frame_mbs_only_flag
        bits.push(true); // direct_8x8_inference_flag
        bits.push(false); // frame_cropping_flag
        bits.push(false); // vui_parameters_present_flag
        bits.push(true); // rbsp_stop_one_bit
        while bits.len() % 8 != 0 {
            bits.push(false);
        }

        let mut sps = vec![0x67];
        for chunk in bits.chunks_exact(8) {
            let byte = chunk
                .iter()
                .fold(0u8, |value, bit| (value << 1) | u8::from(*bit));
            sps.push(byte);
        }

        let dimensions = parse_h264_sps_dimensions(&sps).expect("valid baseline SPS");
        assert_eq!(dimensions.width, 640);
        assert_eq!(dimensions.height, 480);
    }

    #[test]
    fn parses_sps_vui_full_range_flag_with_bt709_matrix() {
        fn push_bits(bits: &mut Vec<bool>, value: u32, count: usize) {
            for shift in (0..count).rev() {
                bits.push((value >> shift) & 1 != 0);
            }
        }
        fn push_ue(bits: &mut Vec<bool>, value: u32) {
            let code = value + 1;
            let width = (u32::BITS - code.leading_zeros()) as usize;
            for _ in 0..width - 1 {
                bits.push(false);
            }
            push_bits(bits, code, width);
        }

        let mut bits = Vec::new();
        push_bits(&mut bits, 66, 8);
        push_bits(&mut bits, 0, 8);
        push_bits(&mut bits, 30, 8);
        push_ue(&mut bits, 0);
        push_ue(&mut bits, 0);
        push_ue(&mut bits, 0);
        push_ue(&mut bits, 0);
        push_ue(&mut bits, 1);
        bits.push(false);
        push_ue(&mut bits, 39);
        push_ue(&mut bits, 29);
        bits.push(true);
        bits.push(true);
        bits.push(false); // frame_cropping_flag
        bits.push(true); // vui_parameters_present_flag
        bits.push(false); // aspect_ratio_info_present_flag
        bits.push(false); // overscan_info_present_flag
        bits.push(true); // video_signal_type_present_flag
        push_bits(&mut bits, 5, 3); // video_format
        bits.push(true); // video_full_range_flag
        bits.push(true); // colour_description_present_flag
        push_bits(&mut bits, 1, 8); // colour_primaries
        push_bits(&mut bits, 1, 8); // transfer_characteristics
        push_bits(&mut bits, 1, 8); // matrix_coefficients: BT.709
        bits.push(false); // chroma_loc_info_present_flag
        bits.push(false); // timing_info_present_flag
        bits.push(false); // nal_hrd_parameters_present_flag
        bits.push(false); // vcl_hrd_parameters_present_flag
        bits.push(false); // pic_struct_present_flag
        bits.push(false); // bitstream_restriction_flag
        bits.push(true); // rbsp_stop_one_bit
        while bits.len() % 8 != 0 {
            bits.push(false);
        }

        let mut sps = vec![0x67];
        for chunk in bits.chunks_exact(8) {
            sps.push(
                chunk
                    .iter()
                    .fold(0u8, |value, bit| (value << 1) | u8::from(*bit)),
            );
        }

        let info = parse_h264_sps_info(&sps).expect("valid SPS with VUI");
        assert_eq!(info.color_matrix, AvcColorMatrix::Bt709Full);
    }

    #[test]
    fn maps_sps_vui_matrix_and_full_range_flag() {
        assert_eq!(avc_color_matrix_from_vui(1, false), AvcColorMatrix::Bt709);
        assert_eq!(
            avc_color_matrix_from_vui(1, true),
            AvcColorMatrix::Bt709Full
        );
        assert_eq!(avc_color_matrix_from_vui(6, false), AvcColorMatrix::Bt601);
        assert_eq!(
            avc_color_matrix_from_vui(6, true),
            AvcColorMatrix::Bt601Full
        );
        assert_eq!(
            avc_color_matrix_from_vui(2, false),
            AvcColorMatrix::Unspecified
        );
        assert_eq!(
            avc_color_matrix_from_vui(2, true),
            AvcColorMatrix::UnspecifiedFull
        );
    }

    #[test]
    fn rejects_invalid_sps_dimensions() {
        assert_eq!(
            parse_h264_sps_dimensions(&[0x68, 0, 0, 0]),
            Err(AvcConfigError::InvalidSps)
        );
        assert_eq!(
            parse_h264_sps_dimensions(&[0x67, 0, 0, 0]),
            Err(AvcConfigError::InvalidSps)
        );
    }

    #[test]
    fn parses_airplay_avcc_configuration_and_converts_access_unit() {
        // Captured-format avcC example: one SPS and one PPS.
        let config = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let parsed = AvcConfiguration::parse(&config).expect("valid avcC record");
        assert_eq!(parsed.profile, 0x64);
        assert_eq!(parsed.compatibility, 0xc0);
        assert_eq!(parsed.level, 0x28);
        assert_eq!(parsed.nal_length_size, 4);
        assert_eq!(
            parsed.sequence_parameter_sets,
            vec![vec![0x67, 0x64, 0xc0, 0x28]]
        );
        assert_eq!(parsed.picture_parameter_sets, vec![vec![0x68, 0xee]]);
        assert_eq!(
            parsed.parameter_sets_annex_b(),
            vec![0, 0, 0, 1, 0x67, 0x64, 0xc0, 0x28, 0, 0, 0, 1, 0x68, 0xee]
        );

        let avcc = [
            0x00, 0x00, 0x00, 0x02, 0x65, 0xaa, 0x00, 0x00, 0x00, 0x01, 0x41,
        ];
        assert_eq!(
            parsed
                .access_unit_to_annex_b(&avcc)
                .expect("valid AVCC unit"),
            vec![0, 0, 0, 1, 0x65, 0xaa, 0, 0, 0, 1, 0x41]
        );
    }

    #[test]
    fn rejects_malformed_avcc_configuration_and_access_units() {
        assert_eq!(
            AvcConfiguration::parse(&[1, 2, 3]),
            Err(AvcConfigError::TooShort)
        );
        assert_eq!(
            AvcConfiguration::parse(&[2, 0, 0, 0, 0xff, 0xe1, 0, 0]),
            Err(AvcConfigError::UnsupportedVersion(2))
        );

        let invalid_reserved = [1, 0x64, 0, 0x1f, 0, 0xe1, 0, 0];
        assert_eq!(
            AvcConfiguration::parse(&invalid_reserved),
            Err(AvcConfigError::InvalidReservedBits)
        );

        let missing_sps = [1, 0x64, 0, 0x1f, 0xff, 0xe0, 0];
        assert_eq!(
            AvcConfiguration::parse(&missing_sps),
            Err(AvcConfigError::MissingSps)
        );

        let missing_pps = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 1, 0x67, 0];
        assert_eq!(
            AvcConfiguration::parse(&missing_pps),
            Err(AvcConfigError::MissingPps)
        );

        let wrong_sps_type = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 1, 0x68, 1, 0, 1, 0x68];
        assert_eq!(
            AvcConfiguration::parse(&wrong_sps_type),
            Err(AvcConfigError::InvalidSpsNalType(8))
        );

        let wrong_pps_type = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 1, 0x67, 1, 0, 1, 0x67];
        assert_eq!(
            AvcConfiguration::parse(&wrong_pps_type),
            Err(AvcConfigError::InvalidPpsNalType(7))
        );

        let forbidden_sps_header = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 1, 0xe7, 1, 0, 1, 0x68];
        assert_eq!(
            AvcConfiguration::parse(&forbidden_sps_header),
            Err(AvcConfigError::ForbiddenSpsNalHeader)
        );

        let forbidden_pps_header = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 1, 0x67, 1, 0, 1, 0xe8];
        assert_eq!(
            AvcConfiguration::parse(&forbidden_pps_header),
            Err(AvcConfigError::ForbiddenPpsNalHeader)
        );

        let too_many_pps = {
            let mut bytes = vec![1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 1, 0x67, 33];
            for _ in 0..33 {
                bytes.extend_from_slice(&[0, 1, 0x68]);
            }
            bytes
        };
        assert_eq!(
            AvcConfiguration::parse(&too_many_pps),
            Err(AvcConfigError::TooManyParameterSets)
        );

        let too_many_sps_extensions = [
            1, 100, 0, 0x1f, 0xff, 0xe1, 0, 1, 0x67, 1, 0, 1, 0x68, 0xfc, 0xf8, 0xf8, 33,
        ];
        assert_eq!(
            AvcConfiguration::parse(&too_many_sps_extensions),
            Err(AvcConfigError::TooManyParameterSets)
        );

        let config = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x01, 0x67, 0x01, 0x00, 0x01, 0x68,
        ];
        let parsed = AvcConfiguration::parse(&config).expect("valid compact avcC");
        assert_eq!(
            parsed.access_unit_to_annex_b(&[0, 0, 0, 3, 0x65]),
            Err(AvcConfigError::TruncatedNal)
        );
        assert_eq!(
            parsed.access_unit_to_annex_b(&[0, 0]),
            Err(AvcConfigError::InvalidNalLength)
        );
        assert_eq!(
            parsed.access_unit_to_annex_b(&[0, 0, 0, 0]),
            Err(AvcConfigError::InvalidNalLength)
        );
    }

    #[test]
    fn parses_apple_airplay_high_profile_avcc_with_zeroed_extension_reserved_bits() {
        // Captured from an iPhone 17 AirPlay stream. The standard avcC
        // header, SPS and PPS are valid; Apple clears the reserved bits in
        // the optional high-profile extension (02 00 00 00).
        let config = [
            0x01, 0x64, 0x00, 0x2a, 0xff, 0xe1, 0x00, 0x11, 0x27, 0x64, 0x00, 0x2a, 0xac, 0x13,
            0x14, 0x50, 0x38, 0x03, 0xc7, 0x9f, 0x9b, 0x80, 0x86, 0x80, 0x81, 0x01, 0x00, 0x04,
            0x28, 0xee, 0x3c, 0xb0, 0x02, 0x00, 0x00, 0x00,
        ];
        let parsed = AvcConfiguration::parse(&config)
            .expect("captured Apple AirPlay avcC should be accepted");
        assert_eq!(parsed.profile, 0x64);
        assert_eq!(parsed.level, 0x2a);
        assert_eq!(parsed.nal_length_size, 4);
        assert_eq!(parsed.sequence_parameter_sets.len(), 1);
        assert_eq!(parsed.picture_parameter_sets.len(), 1);
    }

    #[test]
    fn rejects_mixed_reserved_bits_in_high_profile_avcc_extension() {
        let mut config = vec![
            0x01, 0x64, 0x00, 0x2a, 0xff, 0xe1, 0x00, 0x01, 0x67, 0x01, 0x00, 0x01, 0x68, 0xfc,
            0xf8, 0x00, 0x00,
        ];
        assert_eq!(
            AvcConfiguration::parse(&config),
            Err(AvcConfigError::InvalidReservedBits)
        );
        config[14] = 0xf0;
        assert_eq!(
            AvcConfiguration::parse(&config),
            Err(AvcConfigError::InvalidReservedBits)
        );
    }

    #[test]
    fn avcc_access_unit_parser_supports_one_two_and_four_byte_lengths() {
        let mut configuration = AvcConfiguration {
            profile: 0x64,
            compatibility: 0,
            level: 0x1f,
            nal_length_size: 1,
            sequence_parameter_sets: vec![vec![0x67]],
            picture_parameter_sets: vec![vec![0x68]],
        };

        for (length_size, packet) in [
            (1, vec![2, 0x65, 0xaa]),
            (2, vec![0, 2, 0x65, 0xaa]),
            (4, vec![0, 0, 0, 2, 0x65, 0xaa]),
        ] {
            configuration.nal_length_size = length_size;
            assert_eq!(
                configuration.access_unit_to_annex_b(&packet),
                Ok(vec![0, 0, 0, 1, 0x65, 0xaa]),
                "length prefix width {length_size}"
            );
        }
    }

    #[test]
    fn avcc_access_unit_parser_rejects_invalid_public_prefix_width_and_empty_input() {
        let mut configuration = AvcConfiguration {
            profile: 0x64,
            compatibility: 0,
            level: 0x1f,
            nal_length_size: 3,
            sequence_parameter_sets: vec![vec![0x67]],
            picture_parameter_sets: vec![vec![0x68]],
        };
        assert_eq!(
            configuration.access_unit_to_annex_b(&[0, 0, 2, 0x65, 0xaa]),
            Err(AvcConfigError::UnsupportedNalLengthSize)
        );
        configuration.nal_length_size = 0;
        assert_eq!(
            configuration.access_unit_to_annex_b(&[]),
            Err(AvcConfigError::UnsupportedNalLengthSize)
        );
        configuration.nal_length_size = 4;
        assert_eq!(
            configuration.access_unit_to_annex_b(&[]),
            Err(AvcConfigError::InvalidNalLength)
        );
    }

    #[test]
    fn avcc_access_unit_parser_rejects_forbidden_and_zero_nal_headers() {
        let configuration = AvcConfiguration {
            profile: 0x64,
            compatibility: 0,
            level: 0x1f,
            nal_length_size: 4,
            sequence_parameter_sets: vec![vec![0x67]],
            picture_parameter_sets: vec![vec![0x68]],
        };

        assert_eq!(
            configuration.access_unit_to_annex_b(&[0, 0, 0, 1, 0xe5]),
            Err(AvcConfigError::InvalidNalHeader)
        );
        assert_eq!(
            configuration.access_unit_to_annex_b(&[0, 0, 0, 1, 0x00]),
            Err(AvcConfigError::InvalidNalHeader)
        );
        assert_eq!(
            configuration.access_unit_to_annex_b(&[0, 0, 0, 1, 0x65]),
            Ok(vec![0, 0, 0, 1, 0x65])
        );
    }

    #[test]
    fn decrypts_encrypted_avcc_payload_and_converts_to_annex_b() {
        use super::super::mirror_crypto::{MirrorStreamCipher, MirrorStreamKeyMaterial};
        use super::{AvcConfiguration, decrypt_access_unit_to_annex_b};

        let avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let configuration = AvcConfiguration::parse(&avcc).unwrap();
        let keys = MirrorStreamKeyMaterial::from_provider_output(
            zeroize::Zeroizing::new([0x31; 16]),
            zeroize::Zeroizing::new([0x42; 16]),
        );

        let mut encrypted = vec![0x00, 0x00, 0x00, 0x02, 0x65, 0x88];
        MirrorStreamCipher::new(&keys)
            .decrypt_packet(&mut encrypted)
            .expect("test payload encryption uses the symmetric CTR operation");

        let mut decryptor = MirrorStreamCipher::new(&keys);
        let annex_b = decrypt_access_unit_to_annex_b(&configuration, &mut decryptor, &encrypted)
            .expect("decrypt and convert access unit");
        assert_eq!(annex_b, [0, 0, 0, 1, 0x65, 0x88]);
    }

    #[test]
    fn malformed_decrypted_access_unit_keeps_ctr_synchronized_for_next_packet() {
        use super::super::mirror_crypto::{MirrorStreamCipher, MirrorStreamKeyMaterial};

        let avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let mut processor = MirrorStreamProcessor::new();
        assert!(matches!(
            processor.process_packet(
                super::super::media::ScreenMirrorPacketType::CodecConfiguration,
                &avcc
            ),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));

        let keys = MirrorStreamKeyMaterial::from_provider_output(
            zeroize::Zeroizing::new([0x31; 16]),
            zeroize::Zeroizing::new([0x42; 16]),
        );
        let malformed_plaintext = [0, 0, 0, 0];
        let valid_plaintext = [0, 0, 0, 2, 0x65, 0x88];

        // Encrypt both packets in sequence, matching one continuous TCP stream.
        let mut sender = MirrorStreamCipher::new(&keys);
        let mut malformed_encrypted = malformed_plaintext;
        sender
            .decrypt_packet(&mut malformed_encrypted)
            .expect("encrypt malformed packet");
        let mut valid_encrypted = valid_plaintext;
        sender
            .decrypt_packet(&mut valid_encrypted)
            .expect("encrypt following valid packet");

        let mut receiver = MirrorStreamCipher::new(&keys);
        assert!(matches!(
            processor.decrypt_video_packet(&mut receiver, &malformed_encrypted),
            Err(EncryptedAccessUnitError::Avc(
                AvcConfigError::InvalidNalLength
            ))
        ));
        assert_eq!(
            processor
                .decrypt_video_packet(&mut receiver, &valid_encrypted)
                .expect("following packet remains synchronized"),
            [0, 0, 0, 1, 0x65, 0x88]
        );
    }

    #[test]
    fn heartbeat_and_control_metadata_preserve_active_codec_configuration() {
        use super::super::media::ScreenMirrorPacketType;

        let avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let mut processor = MirrorStreamProcessor::new();

        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        let accepted_configuration = processor
            .configuration()
            .expect("valid codec configuration is active")
            .clone();

        assert_eq!(
            processor.process_packet(ScreenMirrorPacketType::Heartbeat, &[]),
            MirrorPacketOutcome::Heartbeat
        );
        assert_eq!(
            processor.process_packet(ScreenMirrorPacketType::ControlMetadata, &[0xDE, 0xAD]),
            MirrorPacketOutcome::ControlMetadata
        );
        assert_eq!(
            processor.configuration(),
            Some(&accepted_configuration),
            "non-video control packets must not reset the active decoder configuration"
        );
    }

    #[test]
    fn parsed_screen_mirror_video_reaches_processor_as_opaque_encrypted_payload() {
        use super::super::media::{
            SCREEN_MIRROR_HEADER_SIZE, ScreenMirrorPacketType, parse_screen_mirror_packet,
        };

        let encrypted_payload = [0xD3, 0xF0, 0x1E, 0xA5, 0x77, 0x19];
        let mut wire_packet = vec![0u8; SCREEN_MIRROR_HEADER_SIZE + encrypted_payload.len()];
        wire_packet[0..4].copy_from_slice(&(encrypted_payload.len() as u32).to_le_bytes());
        wire_packet[4..6].copy_from_slice(&0u16.to_le_bytes());
        wire_packet[8..16].copy_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        wire_packet[SCREEN_MIRROR_HEADER_SIZE..].copy_from_slice(&encrypted_payload);

        let parsed = parse_screen_mirror_packet(&wire_packet)
            .expect("valid AirPlay screen-mirroring envelope");
        assert_eq!(parsed.packet_type, ScreenMirrorPacketType::Video);
        assert_eq!(parsed.timestamp, 0x0102_0304_0506_0708);

        let mut processor = MirrorStreamProcessor::new();
        assert_eq!(
            processor.process_packet(parsed.packet_type, parsed.payload),
            MirrorPacketOutcome::VideoWaitingForDecryption {
                payload_bytes: encrypted_payload.len(),
                has_configuration: false,
            }
        );
        assert_eq!(
            parsed.payload, encrypted_payload,
            "the envelope/processor boundary must preserve encrypted bytes verbatim"
        );
    }

    #[test]
    fn mirror_stream_processors_keep_codec_state_isolated_between_sessions() {
        use super::super::media::ScreenMirrorPacketType;

        let valid_avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let mut first_session = MirrorStreamProcessor::new();
        let mut second_session = MirrorStreamProcessor::new();

        assert!(matches!(
            first_session.process_packet(ScreenMirrorPacketType::CodecConfiguration, &valid_avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        assert!(first_session.configuration().is_some());
        assert!(second_session.configuration().is_none());

        assert!(matches!(
            second_session.process_packet(ScreenMirrorPacketType::CodecConfiguration, &[1, 2, 3]),
            MirrorPacketOutcome::InvalidCodecConfiguration(_)
        ));

        // A malformed reconfiguration in one RTSP media session must not
        // erase the active codec configuration owned by another session.
        assert!(first_session.configuration().is_some());
        assert!(second_session.configuration().is_none());
    }

    #[test]
    fn stream_processor_decrypts_video_only_after_codec_configuration() {
        use super::super::media::ScreenMirrorPacketType;
        use super::super::mirror_crypto::{MirrorStreamCipher, MirrorStreamKeyMaterial};

        let keys = MirrorStreamKeyMaterial::from_provider_output(
            zeroize::Zeroizing::new([0x31; 16]),
            zeroize::Zeroizing::new([0x42; 16]),
        );
        let mut decryptor = MirrorStreamCipher::new(&keys);
        let mut processor = MirrorStreamProcessor::new();

        assert_eq!(
            processor.decrypt_video_packet(&mut decryptor, &[0, 0, 0, 2, 0x65, 0x88]),
            Err(EncryptedAccessUnitError::MissingConfiguration)
        );

        let avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));

        let plaintext = [0, 0, 0, 2, 0x65, 0x88];
        let mut encrypted = plaintext;
        MirrorStreamCipher::new(&keys)
            .decrypt_packet(&mut encrypted)
            .expect("test encryption");
        let annex_b = processor
            .decrypt_video_packet(&mut decryptor, &encrypted)
            .expect("configured stream decrypts");
        assert_eq!(annex_b, [0, 0, 0, 1, 0x65, 0x88]);
    }

    #[test]
    fn valid_configuration_after_invalid_replacement_restarts_decoder_recovery() {
        use super::super::media::ScreenMirrorPacketType;

        let valid_avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let mut processor = MirrorStreamProcessor::new();
        let mut initialization = DecoderInitializationPolicy::default();
        let mut recovery = IdrRecoveryGate::default();

        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &valid_avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        assert!(initialization.begin_attempt());
        recovery.begin_wait();

        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &[1, 2, 3]),
            MirrorPacketOutcome::InvalidCodecConfiguration(_)
        ));
        initialization.reset();
        recovery.begin_wait();
        assert!(processor.configuration().is_none());
        assert!(recovery.is_waiting());

        // A later valid avcC is a new configuration, not a duplicate of the
        // invalidated one: it receives a fresh bounded decoder-init attempt.
        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &valid_avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        initialization.reset();
        assert!(initialization.begin_attempt());
        assert_eq!(initialization.attempts(), 1);
        assert!(processor.configuration().is_some());
        assert!(recovery.is_waiting());
        assert!(!recovery.should_submit(false));
        assert!(recovery.should_submit(true));
        recovery.record_idr_submitted();
        assert!(!recovery.is_waiting());
    }

    #[test]
    fn decoder_retry_budget_resets_only_for_a_new_valid_configuration() {
        use super::super::media::ScreenMirrorPacketType;

        let first_avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let mut second_avcc = first_avcc;
        second_avcc[3] = 0x29;

        let mut processor = MirrorStreamProcessor::new();
        let mut initialization = DecoderInitializationPolicy::default();
        let mut recovery = IdrRecoveryGate::default();

        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &first_avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        assert!(initialization.begin_attempt());
        recovery.begin_wait();

        // Repeated identical avcC packets are bounded retries for the same
        // failed decoder configuration, not fresh initialization budgets.
        let previous = processor.configuration().cloned();
        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &first_avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        assert_eq!(previous.as_ref(), processor.configuration());
        assert!(initialization.begin_attempt());
        assert_eq!(initialization.attempts(), 2);

        // Further duplicates cannot reopen the exhausted retry budget.
        let previous = processor.configuration().cloned();
        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &first_avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        assert_eq!(previous.as_ref(), processor.configuration());
        assert!(initialization.begin_attempt());
        assert_eq!(initialization.attempts(), 3);
        assert!(!initialization.begin_attempt());
        assert_eq!(initialization.attempts(), 3);
        assert!(recovery.is_waiting());
        assert!(!recovery.should_submit(false));

        // A genuinely changed, valid configuration gets a fresh bounded
        // initialization budget, while the IDR gate remains closed.
        let previous = processor.configuration().cloned();
        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &second_avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        assert_ne!(previous.as_ref(), processor.configuration());
        initialization.reset();
        assert!(initialization.begin_attempt());
        assert_eq!(initialization.attempts(), 1);
        assert!(recovery.is_waiting());
        assert!(!recovery.should_submit(false));
        assert!(recovery.should_submit(true));
        recovery.record_idr_submitted();
        assert!(!recovery.is_waiting());
    }

    #[test]
    fn invalid_replacement_configuration_discards_previous_configuration() {
        use super::super::media::ScreenMirrorPacketType;

        let mut processor = MirrorStreamProcessor::new();
        let valid_avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &valid_avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));
        assert!(processor.configuration().is_some());

        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &[1, 2, 3]),
            MirrorPacketOutcome::InvalidCodecConfiguration(_)
        ));
        assert!(processor.configuration().is_none());
        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::Video, &[0, 0, 0, 2, 0x65, 0x88]),
            MirrorPacketOutcome::VideoWaitingForDecryption {
                has_configuration: false,
                ..
            }
        ));
    }

    #[test]
    fn detects_h264_annex_b() {
        assert_eq!(
            detect_annex_b_codec(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e]),
            VideoCodec::H264
        );
    }

    #[test]
    fn detects_hevc_annex_b() {
        assert_eq!(
            detect_annex_b_codec(&[0, 0, 0, 1, 0x42, 0x01, 0x01]),
            VideoCodec::Hevc
        );
    }

    #[test]
    fn rejects_unknown_payload() {
        assert_eq!(detect_annex_b_codec(&[1, 2, 3, 4]), VideoCodec::Unknown);
    }

    #[test]
    fn assembler_is_bounded() {
        let mut assembler = AccessUnitAssembler::new(5);
        assert!(assembler.push(AccessUnit {
            timestamp: 1,
            payload: vec![1, 2, 3],
        }));
        assert!(assembler.push(AccessUnit {
            timestamp: 2,
            payload: vec![4, 5, 6],
        }));

        assert_eq!(assembler.len(), 1);
        assert_eq!(assembler.buffered_bytes(), 3);
        assert_eq!(assembler.pop().unwrap().timestamp, 2);
        assert!(assembler.is_empty());
    }

    #[test]
    fn oversized_unit_is_rejected() {
        let mut assembler = AccessUnitAssembler::new(4);
        assert!(!assembler.push(AccessUnit {
            timestamp: 1,
            payload: vec![1, 2, 3, 4, 5],
        }));
        assert!(assembler.is_empty());
    }

    #[test]
    fn empty_units_are_rejected_without_consuming_queue_capacity() {
        let mut assembler = AccessUnitAssembler::new(4);
        for timestamp in 0..128 {
            assert!(!assembler.push(AccessUnit {
                timestamp,
                payload: Vec::new(),
            }));
        }
        assert!(assembler.is_empty());
        assert_eq!(assembler.len(), 0);
        assert_eq!(assembler.buffered_bytes(), 0);
    }

    #[test]
    fn assembler_accounts_bytes_when_popping_and_preserves_order() {
        let mut assembler = AccessUnitAssembler::new(8);
        for (timestamp, payload) in [(1, vec![1, 2]), (2, vec![3, 4, 5])] {
            assert!(assembler.push(AccessUnit { timestamp, payload }));
        }

        assert_eq!(assembler.buffered_bytes(), 5);
        assert_eq!(assembler.pop().unwrap().timestamp, 1);
        assert_eq!(assembler.buffered_bytes(), 3);
        assert_eq!(assembler.pop().unwrap().timestamp, 2);
        assert_eq!(assembler.buffered_bytes(), 0);
        assert!(assembler.pop().is_none());
    }

    #[test]
    fn annex_b_empty_nal_is_detected_between_start_codes() {
        let stream = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0, 0, 0, 1, 0x68, 0xce];
        assert!(annex_b_has_empty_nal(&stream));
    }

    #[test]
    fn annex_b_nonempty_nals_are_not_reported_as_empty() {
        let stream = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce];
        assert!(!annex_b_has_empty_nal(&stream));
    }

    #[test]
    fn annex_b_rejects_nonzero_leading_junk() {
        assert!(annex_b_has_invalid_leading_bytes(&[0x55, 0, 0, 1, 0x67]));
        assert!(!annex_b_has_invalid_leading_bytes(&[0, 0, 0, 0, 1, 0x67]));
    }

    #[test]
    fn splits_annex_b_with_three_and_four_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 0x11, 0, 0, 1, 0x68, 0x22];
        let units = split_annex_b(&data);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].bytes, &[0x67, 0x11]);
        assert_eq!(units[0].start_code_len, 4);
        assert_eq!(units[1].bytes, &[0x68, 0x22]);
        assert_eq!(units[1].start_code_len, 3);
    }

    #[test]
    fn ignores_data_without_annex_b_start_code() {
        assert!(split_annex_b(&[0x67, 0x11, 0x68]).is_empty());
    }

    #[test]
    fn detects_idr_access_units_without_matching_idr_payload_bytes() {
        let idr = [0, 0, 0, 1, 0x65, 0x88, 0x84];
        let delta = [0, 0, 0, 1, 0x41, 0x65, 0x88];
        let mixed = [0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 1, 0x65, 0x88, 0x84];
        assert!(access_unit_contains_h264_idr(&idr));
        assert!(!access_unit_contains_h264_idr(&delta));
        assert!(access_unit_contains_h264_idr(&mixed));
        assert!(!access_unit_contains_h264_idr(&[0x65, 0x88, 0x84]));
    }

    #[test]
    fn classifies_h264_parameter_sets_and_idr() {
        assert_eq!(
            classify_nal(VideoCodec::H264, &[0x67]),
            NalUnitKind::H264Sps
        );
        assert_eq!(
            classify_nal(VideoCodec::H264, &[0x68]),
            NalUnitKind::H264Pps
        );
        assert_eq!(
            classify_nal(VideoCodec::H264, &[0x65]),
            NalUnitKind::H264Idr
        );
    }

    #[test]
    fn collects_h264_parameter_sets() {
        let data = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 1, 0x68, 0xce, 0x06,
        ];
        let mut sets = CodecParameterSets::default();
        assert_eq!(sets.update_from_annex_b(VideoCodec::H264, &data), 2);
        assert!(sets.is_ready(VideoCodec::H264));
    }

    #[test]
    fn truncated_parameter_sets_do_not_replace_valid_cached_sets() {
        let valid = [0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 1, 0x68, 0xce];
        let truncated = [0, 0, 1, 0x67, 0, 0, 1, 0x68];
        let mut sets = CodecParameterSets::default();
        assert_eq!(sets.update_from_annex_b(VideoCodec::H264, &valid), 2);
        let original_sps = sets.sps.clone();
        let original_pps = sets.pps.clone();

        assert_eq!(sets.update_from_annex_b(VideoCodec::H264, &truncated), 0);
        assert_eq!(sets.sps, original_sps);
        assert_eq!(sets.pps, original_pps);
        assert!(sets.is_ready(VideoCodec::H264));
    }

    #[test]
    fn hevc_requires_vps_sps_and_pps() {
        let data = [
            0, 0, 1, 0x40, 0x01, 0xaa, 0, 0, 1, 0x42, 0x01, 0xbb, 0, 0, 1, 0x44, 0x01, 0xcc,
        ];
        let mut sets = CodecParameterSets::default();
        assert_eq!(sets.update_from_annex_b(VideoCodec::Hevc, &data), 3);
        assert!(sets.is_ready(VideoCodec::Hevc));
    }

    #[test]
    fn latest_frame_mailbox_replaces_stale_frames() {
        let mailbox = LatestFrameMailbox::new();
        let first = BgraFrame {
            width: 1,
            height: 1,
            stride: 4,
            data: vec![1, 2, 3, 4],
        };
        let second = BgraFrame {
            width: 1,
            height: 1,
            stride: 4,
            data: vec![5, 6, 7, 8],
        };

        assert_eq!(mailbox.publish(first).unwrap(), 1);
        assert_eq!(mailbox.publish(second).unwrap(), 2);
        std::thread::sleep(std::time::Duration::from_millis(1));
        let snapshot = mailbox.take_latest().unwrap().unwrap();
        assert_eq!(snapshot.sequence, 2);
        match snapshot.frame.as_ref() {
            DecodedVideoFrame::Bgra(frame) => assert_eq!(frame.data, vec![5, 6, 7, 8]),
            DecodedVideoFrame::Nv12(_) => panic!("expected BGRA frame"),
        }
        assert!(!mailbox.has_pending_frame().unwrap());
        assert!(mailbox.take_latest().unwrap().is_none());

        // Diagnostics must distinguish published, replaced, and consumed frames.
        // The mailbox keeps only the latest frame, so one replacement and one
        // successful take are expected after two publications.
        let stats = mailbox.stats().unwrap();
        assert_eq!(stats.published, 2);
        assert_eq!(stats.replaced_before_consumption, 1);
        assert_eq!(stats.consumed, 1);
        assert!(stats.consumed_age_total_nanos >= stats.consumed_age_max_nanos);
        assert!(stats.consumed_age_max_nanos > 0);
        assert_eq!(stats.cleared, 0);
        assert_eq!(stats.clear_events, 0);
        assert!(!stats.pending);
    }

    #[test]
    fn latest_frame_mailbox_clear_drops_old_frame_without_rewinding_sequence() {
        let mailbox = LatestFrameMailbox::new();
        let frame = || BgraFrame {
            width: 1,
            height: 1,
            stride: 4,
            data: vec![1, 2, 3, 4],
        };

        assert_eq!(mailbox.publish(frame()).unwrap(), 1);
        mailbox.clear().unwrap();
        assert!(mailbox.take_latest().unwrap().is_none());
        assert_eq!(mailbox.publish(frame()).unwrap(), 2);

        let snapshot = mailbox.take_latest().unwrap().unwrap();
        assert_eq!(snapshot.sequence, 2);
        let stats = mailbox.stats().unwrap();
        assert_eq!(stats.clear_events, 1);
        assert_eq!(stats.cleared, 1);
        assert_eq!(stats.published, 2);
    }

    #[test]
    fn latest_frame_mailbox_invalidates_consumed_snapshots_on_clear() {
        let mailbox = LatestFrameMailbox::new();
        let frame = || BgraFrame {
            width: 1,
            height: 1,
            stride: 4,
            data: vec![1, 2, 3, 4],
        };

        mailbox.publish(frame()).unwrap();
        let stale = mailbox.take_latest().unwrap().unwrap();
        assert!(mailbox.is_generation_current(stale.generation));

        mailbox.clear().unwrap();
        assert!(!mailbox.is_generation_current(stale.generation));

        mailbox.publish(frame()).unwrap();
        let fresh = mailbox.take_latest().unwrap().unwrap();
        assert!(fresh.generation > stale.generation);
        assert!(mailbox.is_generation_current(fresh.generation));
        assert!(!mailbox.is_generation_current(stale.generation));
    }

    #[test]
    fn latest_frame_mailbox_retains_nv12_without_bgra_conversion() {
        let mailbox = LatestFrameMailbox::new();
        let mut data = vec![128u8; 6 * 4 + 6 + 4];
        data[..24].fill(100);
        assert_eq!(
            mailbox.publish_nv12(OwnedNv12Frame {
                width: 4,
                height: 4,
                y_stride: 6,
                uv_stride: 6,
                presentation_time_100ns: None,
                color_matrix: AvcColorMatrix::Unspecified,
                data,
            }),
            Ok(1)
        );
        let snapshot = mailbox.take_latest().unwrap().unwrap();
        match snapshot.frame.as_ref() {
            DecodedVideoFrame::Nv12(frame) => {
                assert_eq!(
                    (frame.width, frame.height, frame.y_stride, frame.uv_stride),
                    (4, 4, 6, 6)
                );
                assert_eq!(frame.data.len(), 34);
            }
            DecodedVideoFrame::Bgra(_) => panic!("expected native NV12 frame"),
        }
    }

    #[test]
    fn latest_frame_mailbox_accepts_distinct_nv12_plane_strides() {
        let mailbox = LatestFrameMailbox::new();
        // 4x4 Y plane: 6-byte pitch (24 bytes). UV plane: 8-byte
        // pitch with only the visible final row required (8 + 4 bytes).
        let frame = OwnedNv12Frame {
            width: 4,
            height: 4,
            y_stride: 6,
            uv_stride: 8,
            presentation_time_100ns: Some(12_345_678),
            color_matrix: AvcColorMatrix::Unspecified,
            data: vec![0; 36],
        };
        assert_eq!(mailbox.publish_nv12(frame), Ok(1));
        let snapshot = mailbox.take_latest().unwrap().unwrap();
        match snapshot.frame.as_ref() {
            DecodedVideoFrame::Nv12(frame) => {
                assert_eq!((frame.y_stride, frame.uv_stride), (6, 8));
                assert_eq!(frame.presentation_time_100ns, Some(12_345_678));
            }
            DecodedVideoFrame::Bgra(_) => panic!("expected native NV12 frame"),
        }
    }

    #[test]
    fn latest_frame_mailbox_rejects_invalid_nv12_dimensions_and_plane_strides() {
        let mailbox = LatestFrameMailbox::new();
        let frame = |width, height, y_stride, uv_stride| OwnedNv12Frame {
            width,
            height,
            y_stride,
            uv_stride,
            presentation_time_100ns: None,
            color_matrix: AvcColorMatrix::Unspecified,
            data: Vec::new(),
        };

        assert_eq!(
            mailbox.publish_nv12(frame(0, 2, 0, 0)),
            Err(FrameMailboxError::ZeroDimension)
        );
        assert_eq!(
            mailbox.publish_nv12(frame(4, 3, 4, 4)),
            Err(FrameMailboxError::InvalidDimensions)
        );
        assert_eq!(
            mailbox.publish_nv12(frame(3, 4, 3, 3)),
            Err(FrameMailboxError::InvalidDimensions)
        );
        assert_eq!(
            mailbox.publish_nv12(frame(4, 4, 3, 4)),
            Err(FrameMailboxError::InvalidStride)
        );
        assert_eq!(
            mailbox.publish_nv12(frame(4, 4, 4, 3)),
            Err(FrameMailboxError::InvalidStride)
        );
        assert!(!mailbox.has_pending_frame().unwrap());
    }

    #[test]
    fn latest_frame_mailbox_rejects_truncated_nv12_buffer() {
        let mailbox = LatestFrameMailbox::new();
        assert_eq!(
            mailbox.publish_nv12(OwnedNv12Frame {
                width: 4,
                height: 4,
                y_stride: 6,
                uv_stride: 6,
                presentation_time_100ns: None,
                color_matrix: AvcColorMatrix::Unspecified,
                data: vec![0; 33],
            }),
            Err(FrameMailboxError::BufferTooSmall)
        );
        assert!(!mailbox.has_pending_frame().unwrap());
    }

    #[test]
    fn latest_frame_mailbox_accepts_bgra_without_trailing_last_row_padding() {
        let mailbox = LatestFrameMailbox::new();
        let frame = BgraFrame {
            width: 2,
            height: 2,
            stride: 12,
            // First row occupies 12 bytes; the last row needs only 8.
            data: vec![0; 20],
        };
        assert_eq!(mailbox.publish(frame), Ok(1));
        assert!(mailbox.has_pending_frame().unwrap());
    }

    #[test]
    fn latest_frame_mailbox_rejects_frames_over_retained_byte_limit() {
        let mailbox = LatestFrameMailbox::new();
        let frame = BgraFrame {
            width: MAX_FRAME_DIMENSION,
            height: MAX_FRAME_DIMENSION,
            stride: MAX_FRAME_DIMENSION as usize * 4,
            data: Vec::new(),
        };
        assert_eq!(
            mailbox.publish(frame),
            Err(FrameMailboxError::FrameTooLarge)
        );
        assert!(!mailbox.has_pending_frame().unwrap());
    }

    #[test]
    fn latest_frame_mailbox_rejects_invalid_frames() {
        let mailbox = LatestFrameMailbox::new();
        let frame = |width, height, stride, data: Vec<u8>| BgraFrame {
            width,
            height,
            stride,
            data,
        };

        assert_eq!(
            mailbox.publish(frame(0, 1, 4, vec![0; 4])),
            Err(FrameMailboxError::ZeroDimension)
        );
        assert_eq!(
            mailbox.publish(frame(MAX_FRAME_DIMENSION + 1, 1, 4, vec![0; 4])),
            Err(FrameMailboxError::DimensionTooLarge)
        );
        assert_eq!(
            mailbox.publish(frame(2, 1, 4, vec![0; 8])),
            Err(FrameMailboxError::InvalidStride)
        );
        assert_eq!(
            mailbox.publish(frame(2, 2, 8, vec![0; 8])),
            Err(FrameMailboxError::BufferTooSmall)
        );
        assert!(!mailbox.has_pending_frame().unwrap());
    }

    #[test]
    fn latest_frame_mailbox_generation_is_unique_across_receiver_restarts() {
        let previous_receiver = LatestFrameMailbox::new();
        previous_receiver
            .publish(BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![0; 4],
            })
            .unwrap();
        let stale = previous_receiver.take_latest().unwrap().unwrap();

        let restarted_receiver = LatestFrameMailbox::new();
        assert_ne!(
            stale.generation,
            restarted_receiver.generation.load(Ordering::Acquire)
        );
        assert!(!restarted_receiver.is_generation_current(stale.generation));
    }

    #[test]
    fn latest_frame_mailbox_clear_discards_pending_frame() {
        let mailbox = LatestFrameMailbox::new();
        mailbox
            .publish(BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![0; 4],
            })
            .unwrap();
        assert!(mailbox.has_pending_frame().unwrap());
        mailbox.clear().unwrap();
        assert!(!mailbox.has_pending_frame().unwrap());
    }

    #[test]
    fn new_receiver_mailbox_rejects_snapshot_from_previous_receiver_lifetime() {
        let previous_receiver = LatestFrameMailbox::new();
        previous_receiver
            .publish(BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![1; 4],
            })
            .unwrap();
        let previous_snapshot = previous_receiver.take_latest().unwrap().unwrap();

        // A restarted receiver begins its per-mailbox sequence at one again.
        let restarted_receiver = LatestFrameMailbox::new();
        let restarted_sequence = restarted_receiver
            .publish(BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![2; 4],
            })
            .unwrap();
        let restarted_snapshot = restarted_receiver.take_latest().unwrap().unwrap();

        assert_eq!(previous_snapshot.sequence, restarted_sequence);
        assert_ne!(previous_snapshot.generation, restarted_snapshot.generation);
        assert!(!restarted_receiver.is_generation_current(previous_snapshot.generation));
        assert!(restarted_receiver.is_generation_current(restarted_snapshot.generation));
    }

    #[test]
    fn clear_invalidates_consumed_snapshot_and_next_frame_uses_new_generation() {
        let mailbox = LatestFrameMailbox::new();
        let first_sequence = mailbox
            .publish(BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![1; 4],
            })
            .unwrap();
        let stale_snapshot = mailbox.take_latest().unwrap().unwrap();
        assert_eq!(stale_snapshot.sequence, first_sequence);
        assert!(mailbox.is_generation_current(stale_snapshot.generation));

        mailbox.clear().unwrap();

        assert!(!mailbox.is_generation_current(stale_snapshot.generation));
        let next_sequence = mailbox
            .publish(BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![2; 4],
            })
            .unwrap();
        let current_snapshot = mailbox.take_latest().unwrap().unwrap();

        assert!(next_sequence > first_sequence);
        assert_eq!(current_snapshot.sequence, next_sequence);
        assert_ne!(current_snapshot.generation, stale_snapshot.generation);
        assert!(mailbox.is_generation_current(current_snapshot.generation));
        assert!(!mailbox.is_generation_current(stale_snapshot.generation));
    }

    #[test]
    fn normalizes_bottom_up_nv12_y_and_uv_planes_independently() {
        let mut data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, // Four Y rows.
            10, 11, 12, 13, // Two interleaved UV rows.
        ];
        normalize_nv12_bottom_up(&mut data, 2, 4, 2).expect("valid bottom-up NV12");
        assert_eq!(data, vec![7, 8, 5, 6, 3, 4, 1, 2, 12, 13, 10, 11]);
    }

    #[test]
    fn rejects_truncated_bottom_up_nv12_buffer() {
        assert_eq!(
            normalize_nv12_bottom_up(&mut [0; 5], 2, 2, 2),
            Err(FrameConversionError::BufferTooSmall)
        );
    }

    #[test]
    fn normalizes_bottom_up_nv12_with_padded_rows_and_preserves_padding() {
        let mut data = vec![
            1, 2, 90, 91, 3, 4, 92, 93, 5, 6, 94, 95, 7, 8, 96, 97, 10, 11, 98, 99, 12, 13, 100,
            101,
        ];

        normalize_nv12_bottom_up(&mut data, 2, 4, 4).expect("padded bottom-up NV12 is valid");

        assert_eq!(
            data,
            vec![
                7, 8, 96, 97, 5, 6, 94, 95, 3, 4, 92, 93, 1, 2, 90, 91, 12, 13, 100, 101, 10, 11,
                98, 99,
            ]
        );
    }

    #[test]
    fn bottom_up_nv12_rejects_invalid_stride_and_odd_dimensions() {
        assert_eq!(
            normalize_nv12_bottom_up(&mut [0; 12], 2, 4, 1),
            Err(FrameConversionError::InvalidStride)
        );
        assert_eq!(
            normalize_nv12_bottom_up(&mut [0; 12], 2, 3, 2),
            Err(FrameConversionError::OddNv12Dimension)
        );
    }

    #[test]
    fn converts_neutral_nv12_black_and_white_to_bgra() {
        let data = [
            16, 16, 16, 16, // Y plane
            128, 128, // UV plane
        ];
        let frame = Nv12Frame {
            width: 2,
            height: 2,
            y_stride: 2,
            uv_stride: 2,
            data: &data,
        }
        .to_bgra()
        .unwrap();

        assert_eq!(frame.stride, 8);
        assert_eq!(frame.data.len(), 16);
        assert_eq!(&frame.data[0..4], &[0, 0, 0, 255]);
        assert_eq!(&frame.data[4..8], &[0, 0, 0, 255]);
    }

    #[test]
    fn nv12_conversion_stops_when_cancelled_between_rows() {
        let data = [16u8, 16, 16, 16, 128, 128];
        let mut checks = 0usize;
        let result = Nv12Frame {
            width: 2,
            height: 2,
            y_stride: 2,
            uv_stride: 2,
            data: &data,
        }
        .to_bgra_cancellable(|| {
            checks += 1;
            checks > 1
        });
        assert_eq!(result.unwrap_err(), FrameConversionError::Cancelled);
        assert_eq!(checks, 2);
    }

    #[test]
    fn handles_padded_nv12_strides() {
        let data = [16, 16, 99, 99, 16, 16, 99, 99, 128, 128, 99, 99];
        let frame = Nv12Frame {
            width: 2,
            height: 2,
            y_stride: 4,
            uv_stride: 4,
            data: &data,
        }
        .to_bgra()
        .unwrap();
        assert_eq!(frame.data.len(), 16);
        assert_eq!(&frame.data[0..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn rejects_invalid_nv12_layouts() {
        let data = [0u8; 16];
        let odd = Nv12Frame {
            width: 3,
            height: 2,
            y_stride: 3,
            uv_stride: 4,
            data: &data,
        };
        assert_eq!(
            odd.to_bgra().unwrap_err(),
            FrameConversionError::OddNv12Dimension
        );

        let short = Nv12Frame {
            width: 2,
            height: 2,
            y_stride: 2,
            uv_stride: 2,
            data: &[0; 5],
        };
        assert_eq!(
            short.to_bgra().unwrap_err(),
            FrameConversionError::BufferTooSmall
        );
    }

    #[test]
    fn mirror_stream_processor_decrypts_consecutive_avcc_packets_with_one_stream_cipher() {
        use super::super::{
            media::ScreenMirrorPacketType,
            mirror_crypto::{MirrorStreamCipher, MirrorStreamKeyMaterial},
        };
        use super::{MirrorPacketOutcome, MirrorStreamProcessor};
        use zeroize::Zeroizing;

        let avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let material = MirrorStreamKeyMaterial::from_provider_output(
            Zeroizing::new([0x11; 16]),
            Zeroizing::new([0x22; 16]),
        );

        let mut processor = MirrorStreamProcessor::new();
        assert!(matches!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated { .. }
        ));

        // CTR encryption and decryption are the same XOR operation. Use one
        // cipher to produce test ciphertext, then a fresh stream cipher to
        // verify the receiver path against known plaintext.
        let first_plaintext = [0x00, 0x00, 0x00, 0x02, 0x65, 0x88];
        let second_plaintext = [0x00, 0x00, 0x00, 0x03, 0x41, 0x9a, 0x20];
        let mut encryptor = MirrorStreamCipher::new(&material);
        let mut first_ciphertext = first_plaintext;
        let mut second_ciphertext = second_plaintext;
        encryptor.decrypt_packet(&mut first_ciphertext).unwrap();
        encryptor.decrypt_packet(&mut second_ciphertext).unwrap();

        let mut receiver_cipher = MirrorStreamCipher::new(&material);
        let first_annex_b = processor
            .decrypt_video_packet(&mut receiver_cipher, &first_ciphertext)
            .expect("first encrypted access unit decrypts");
        let second_annex_b = processor
            .decrypt_video_packet(&mut receiver_cipher, &second_ciphertext)
            .expect("second encrypted access unit continues the same CTR stream");

        assert_eq!(first_annex_b, [0, 0, 0, 1, 0x65, 0x88]);
        assert_eq!(second_annex_b, [0, 0, 0, 1, 0x41, 0x9a, 0x20]);

        // A fresh cipher over the concatenated ciphertext must produce the
        // same plaintext stream, proving packet boundaries do not reset CTR.
        let mut joined_ciphertext = first_ciphertext.to_vec();
        joined_ciphertext.extend_from_slice(&second_ciphertext);
        let mut joined_cipher = MirrorStreamCipher::new(&material);
        joined_cipher
            .decrypt_packet(&mut joined_ciphertext)
            .unwrap();
        let mut expected_joined = first_plaintext.to_vec();
        expected_joined.extend_from_slice(&second_plaintext);
        assert_eq!(joined_ciphertext, expected_joined);
    }

    #[test]
    fn mirror_stream_processor_tracks_avc_configuration_and_waits_for_decryption() {
        use super::super::media::ScreenMirrorPacketType;
        use super::{MirrorPacketOutcome, MirrorStreamProcessor};

        let avcc = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let mut processor = MirrorStreamProcessor::new();
        assert!(processor.configuration().is_none());

        assert_eq!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &avcc),
            MirrorPacketOutcome::CodecConfigurationUpdated {
                profile: 0x64,
                level: 0x28,
                nal_length_size: 4,
                sps_count: 1,
                pps_count: 1,
            }
        );
        assert!(processor.configuration().is_some());

        assert_eq!(
            processor.process_packet(
                ScreenMirrorPacketType::Video,
                &[0x00, 0x00, 0x00, 0x02, 0x65, 0x88]
            ),
            MirrorPacketOutcome::VideoWaitingForDecryption {
                payload_bytes: 6,
                has_configuration: true,
            }
        );
        assert_eq!(
            processor.process_packet(ScreenMirrorPacketType::Heartbeat, &[]),
            MirrorPacketOutcome::Heartbeat
        );
    }

    #[test]
    fn invalid_avc_configuration_discards_previous_configuration() {
        use super::super::media::ScreenMirrorPacketType;
        use super::{MirrorPacketOutcome, MirrorStreamProcessor};

        let valid = [
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0xc0, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xee,
        ];
        let mut processor = MirrorStreamProcessor::new();
        processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &valid);
        assert_eq!(
            processor.process_packet(ScreenMirrorPacketType::CodecConfiguration, &[0x01]),
            MirrorPacketOutcome::InvalidCodecConfiguration(super::AvcConfigError::TooShort)
        );
        assert!(processor.configuration().is_none());
    }

    #[test]
    fn rejects_excessive_frame_dimensions() {
        let data = [0u8; 16];
        let frame = Nv12Frame {
            width: MAX_FRAME_DIMENSION + 2,
            height: 2,
            y_stride: (MAX_FRAME_DIMENSION + 2) as usize,
            uv_stride: (MAX_FRAME_DIMENSION + 2) as usize,
            data: &data,
        };
        assert_eq!(
            frame.to_bgra().unwrap_err(),
            FrameConversionError::DimensionTooLarge
        );
    }

    #[test]
    fn idr_recovery_gate_stays_closed_until_idr_and_distinguishes_first_frame() {
        let mut gate = IdrRecoveryGate::default();

        // A new decoder must not receive delta pictures before it has an IDR.
        gate.begin_wait();
        assert!(gate.is_waiting());
        assert!(!gate.is_awaiting_first_frame());
        assert!(!gate.should_submit(false));
        assert!(gate.should_submit(true));

        // Merely seeing an IDR is insufficient: only a successful decoder
        // submission opens the gate for following reference pictures.
        assert!(gate.is_waiting());
        gate.record_idr_submitted();
        assert!(!gate.is_waiting());
        assert!(gate.is_awaiting_first_frame());
        assert!(gate.should_submit(false));

        // The first published frame completes recovery. A later failure
        // closes the gate again and requires another IDR.
        gate.record_frame_published();
        assert!(!gate.is_awaiting_first_frame());
        gate.begin_wait();
        assert!(gate.is_waiting());
        assert!(!gate.should_submit(false));
    }
}

#[cfg(test)]
mod latest_frame_diagnostics_tests {
    use super::*;

    fn frame(value: u8) -> BgraFrame {
        BgraFrame {
            width: 1,
            height: 1,
            stride: 4,
            data: vec![value, value, value, 255],
        }
    }

    #[test]
    fn latest_frame_mailbox_reports_replacements_and_consumption() {
        let mailbox = LatestFrameMailbox::new();
        assert_eq!(mailbox.publish(frame(1)).unwrap(), 1);
        assert_eq!(mailbox.publish(frame(2)).unwrap(), 2);

        let stats = mailbox.stats().unwrap();
        assert_eq!(stats.published, 2);
        assert_eq!(stats.replaced_before_consumption, 1);
        assert_eq!(stats.consumed, 0);
        assert!(stats.pending);

        let snapshot = mailbox.take_latest().unwrap().unwrap();
        assert_eq!(snapshot.sequence, 2);
        match snapshot.frame.as_ref() {
            DecodedVideoFrame::Bgra(frame) => assert_eq!(frame.data[0], 2),
            DecodedVideoFrame::Nv12(_) => panic!("expected BGRA frame"),
        }

        let stats = mailbox.stats().unwrap();
        assert_eq!(stats.consumed, 1);
        assert!(!stats.pending);
    }

    #[test]
    fn nv12_publication_is_rejected_after_media_session_stops() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let mailbox = LatestFrameMailbox::new();
        let running = AtomicBool::new(true);
        running.store(false, Ordering::Release);

        let result = mailbox.publish_nv12_if_running(
            OwnedNv12Frame {
                width: 2,
                height: 2,
                y_stride: 2,
                uv_stride: 2,
                presentation_time_100ns: None,
                color_matrix: AvcColorMatrix::Unspecified,
                data: vec![16, 16, 16, 16, 128, 128],
            },
            &running,
        );

        assert_eq!(result, Err(FrameMailboxError::SessionStopped));
        assert!(!mailbox.has_pending_frame().unwrap());
    }

    #[test]
    fn concurrent_shutdown_cannot_leave_a_late_nv12_frame_pending() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicBool, Ordering},
        };
        use std::thread;

        let mailbox = Arc::new(LatestFrameMailbox::new());
        let running = Arc::new(AtomicBool::new(true));
        let barrier = Arc::new(Barrier::new(2));

        let worker_mailbox = Arc::clone(&mailbox);
        let worker_running = Arc::clone(&running);
        let worker_barrier = Arc::clone(&barrier);
        let publisher = thread::spawn(move || {
            worker_barrier.wait();
            worker_mailbox.publish_nv12_if_running(
                OwnedNv12Frame {
                    width: 2,
                    height: 2,
                    y_stride: 2,
                    uv_stride: 2,
                    presentation_time_100ns: None,
                    color_matrix: AvcColorMatrix::Unspecified,
                    data: vec![16, 16, 16, 16, 128, 128],
                },
                &worker_running,
            )
        });

        barrier.wait();
        running.store(false, Ordering::Release);
        mailbox.clear().expect("invalidate frames during shutdown");

        let result = publisher.join().expect("publisher thread joins");
        assert!(matches!(
            result,
            Ok(_) | Err(FrameMailboxError::SessionStopped)
        ));

        // The final clear is the shutdown join boundary: even if publication
        // won the lock just before the stop flag changed, no frame may remain.
        mailbox.clear().expect("final shutdown clear");
        assert!(
            !mailbox
                .has_pending_frame()
                .expect("mailbox remains healthy")
        );
    }

    #[test]
    fn latest_frame_mailbox_counts_explicit_clear() {
        let mailbox = LatestFrameMailbox::new();
        mailbox.publish(frame(7)).unwrap();
        mailbox.clear().unwrap();

        let stats = mailbox.stats().unwrap();
        assert_eq!(stats.published, 1);
        assert_eq!(stats.cleared, 1);
        assert_eq!(stats.clear_events, 1);
        assert!(!stats.pending);

        // A teardown must still be observable when the last frame was already
        // consumed and the mailbox is empty.
        mailbox.clear().unwrap();
        let stats = mailbox.stats().unwrap();
        assert_eq!(stats.cleared, 1);
        assert_eq!(stats.clear_events, 2);
        assert!(!stats.pending);
    }
}

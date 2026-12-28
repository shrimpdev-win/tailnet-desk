//! Unified H.264 and HEVC Annex-B bitstream normalizer with Filler NAL stripping.

use crate::{
    mf_h264::bitstream::{
        assemble_annex_b, copy_bytes, hevc_nal_type, is_hevc_filler_nal, split_nal_units,
        Headers as H264Headers,
    },
    CaptureError,
};
use serde::{Deserialize, Serialize};

const START: [u8; 4] = [0, 0, 0, 1];

// ITU-T H.265 Table 7-1 NAL unit types.
const HEVC_NAL_IDR_W_RADL: u8 = 19;
const HEVC_NAL_IDR_N_LP: u8 = 20;
const HEVC_NAL_VPS: u8 = 32;
const HEVC_NAL_SPS: u8 = 33;
const HEVC_NAL_PPS: u8 = 34;
const HEVC_NAL_AUD: u8 = 35;

fn failure(msg: &str) -> CaptureError {
    CaptureError::EncodeFailed(msg.into())
}

/// What an encoder puts out. The service host maps it to `protocol::VideoCodec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutputCodec {
    H264,
    Hevc,
}

impl OutputCodec {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
        }
    }

    pub const fn is_hevc(self) -> bool {
        matches!(self, Self::Hevc)
    }
}

/// HEVC Annex-B parameter-set tracker and access-unit normalizer.
///
/// Supports both Annex-B and ISO/IEC 14496-15 `hvcC` sequence headers,
/// prepends `VPS + SPS + PPS` on IDR frames (NAL types 19/20), and strips
/// HEVC Filler Data (`FD_NUT`, NAL type 38) on every frame.
#[derive(Default)]
pub struct HevcHeaders {
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    length_width: Option<usize>,
}

impl HevcHeaders {
    fn remember(&mut self, unit: &[u8]) -> Result<(), CaptureError> {
        let header = match hevc_nal_type(unit) {
            Some(HEVC_NAL_VPS) => &mut self.vps,
            Some(HEVC_NAL_SPS) => &mut self.sps,
            Some(HEVC_NAL_PPS) => &mut self.pps,
            _ => return Ok(()),
        };
        if header.as_slice() != unit {
            *header = copy_bytes(unit)?;
        }
        Ok(())
    }

    pub fn sequence(&mut self, bytes: &[u8]) -> Result<(), CaptureError> {
        if bytes.starts_with(&START) || bytes.starts_with(&START[1..]) {
            self.length_width = None;
            for unit in split_nal_units(bytes, None)? {
                if unit.len() < 2 {
                    return Err(failure("truncated HEVC sequence NAL"));
                }
                self.remember(unit)?;
            }
            return Ok(());
        }
        // ISO/IEC 14496-15 HEVCDecoderConfigurationRecord (hvcC): 23-byte fixed prefix.
        if bytes.len() >= 23 && bytes[0] == 1 {
            let length_width = usize::from(bytes[21] & 3) + 1;
            if length_width == 3 {
                return Err(failure("reserved hvcC length size"));
            }
            let num_arrays = usize::from(bytes[22]);
            let mut data = &bytes[23..];
            for _ in 0..num_arrays {
                let (hdr, rest) = data
                    .split_at_checked(3)
                    .ok_or_else(|| failure("truncated hvcC array header"))?;
                let num_nalus = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
                data = rest;
                for _ in 0..num_nalus {
                    let (len_bytes, tail) = data
                        .split_at_checked(2)
                        .ok_or_else(|| failure("truncated hvcC NAL length"))?;
                    let n = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
                    if n < 2 || n > tail.len() {
                        return Err(failure("invalid hvcC NAL length"));
                    }
                    self.remember(&tail[..n])?;
                    data = &tail[n..];
                }
            }
            self.length_width = Some(length_width);
            return Ok(());
        }
        Err(failure("unrecognized HEVC sequence header format"))
    }

    pub fn packet(
        &mut self,
        bytes: &[u8],
        require_idr: bool,
    ) -> Result<(Vec<u8>, bool), CaptureError> {
        let mut units = split_nal_units(bytes, self.length_width)?;
        let mut idr = false;
        let mut vcl = false;
        for unit in &units {
            let Some(kind) = hevc_nal_type(unit) else {
                return Err(failure("truncated HEVC NAL header"));
            };
            self.remember(unit)?;
            vcl |= kind <= 31;
            idr |= matches!(kind, HEVC_NAL_IDR_W_RADL | HEVC_NAL_IDR_N_LP);
        }
        if !vcl || (require_idr && !idr) {
            return Err(failure("missing HEVC picture or requested IDR"));
        }
        if idr && (self.vps.is_empty() || self.sps.is_empty() || self.pps.is_empty()) {
            return Err(failure("HEVC IDR without VPS/SPS/PPS"));
        }
        let headers = [
            self.vps.as_slice(),
            self.sps.as_slice(),
            self.pps.as_slice(),
        ];
        units.retain(|unit| {
            let kind = hevc_nal_type(unit).expect("validated above");
            let replaced_header = idr
                && matches!(
                    kind,
                    HEVC_NAL_VPS | HEVC_NAL_SPS | HEVC_NAL_PPS | HEVC_NAL_AUD
                );
            !(is_hevc_filler_nal(unit) || replaced_header)
        });
        let out = assemble_annex_b(
            if idr { &headers } else { &[] },
            &units,
            tailnet_desk_protocol::MAX_FRAME_PAYLOAD_BYTES - 34,
        )?;
        Ok((out, idr))
    }
}

/// Codec-agnostic wrapper around H.264 and HEVC Annex-B header normalizers.
pub(crate) enum CodecHeaders {
    H264(H264Headers),
    Hevc(HevcHeaders),
}

impl CodecHeaders {
    pub fn new(codec: OutputCodec) -> Self {
        match codec {
            OutputCodec::H264 => Self::H264(H264Headers::default()),
            OutputCodec::Hevc => Self::Hevc(HevcHeaders::default()),
        }
    }

    pub fn sequence(&mut self, bytes: &[u8]) -> Result<(), CaptureError> {
        match self {
            Self::H264(h) => h.sequence(bytes),
            Self::Hevc(h) => h.sequence(bytes),
        }
    }

    pub fn packet(
        &mut self,
        bytes: &[u8],
        require_idr: bool,
    ) -> Result<(Vec<u8>, bool), CaptureError> {
        match self {
            Self::H264(h) => h.packet(bytes, require_idr),
            Self::Hevc(h) => h.packet(bytes, require_idr),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(nal_type: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![nal_type << 1, 0x01];
        v.extend_from_slice(body);
        v
    }

    fn annex_b(nals: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in nals {
            out.extend_from_slice(&START);
            out.extend_from_slice(n);
        }
        out
    }

    #[test]
    fn hevc_idr_normalizes_vps_sps_pps_for_both_19_and_20_and_strips_filler() {
        let vps = nal(32, &[0x10]);
        let sps = nal(33, &[0x20]);
        let pps = nal(34, &[0x30]);
        let aud = nal(35, &[0x50]);
        let filler = nal(38, &[0xff; 2048]);

        // IDR without parameter sets must fail.
        let mut headers = HevcHeaders::default();
        assert!(headers.packet(&annex_b(&[nal(19, &[0x01])]), true).is_err());

        // Load sequence headers from Annex-B (AMD MF_MT_MPEG_SEQUENCE_HEADER format).
        headers
            .sequence(&annex_b(&[vps.clone(), sps.clone(), pps.clone()]))
            .unwrap();

        for idr_type in [19u8, 20u8] {
            let idr_nal = nal(idr_type, &[0xaa, 0xbb]);
            let input = annex_b(&[
                aud.clone(),
                vps.clone(),
                sps.clone(),
                pps.clone(),
                idr_nal.clone(),
                filler.clone(),
            ]);
            let (out, is_idr) = headers.packet(&input, true).unwrap();
            assert!(is_idr);
            assert_eq!(
                out,
                annex_b(&[vps.clone(), sps.clone(), pps.clone(), idr_nal])
            );
        }

        // P-frame (TRAIL_R = 1) strips Filler 38 and reports is_idr = false.
        let trail = nal(1, &[0x99]);
        let (p_out, is_idr) = headers
            .packet(&annex_b(&[trail.clone(), filler]), false)
            .unwrap();
        assert!(!is_idr);
        assert_eq!(p_out, annex_b(&[trail]));
        assert!(headers.packet(&p_out, true).is_err());
    }

    #[test]
    fn hevc_hvcc_sequence_header_converts_length_prefixed_access_units_to_annex_b() {
        let vps = nal(32, &[0x01, 0x02]);
        let sps = nal(33, &[0x03, 0x04]);
        let pps = nal(34, &[0x05, 0x06]);

        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1; // configurationVersion
        hvcc[21] = 0xfc | 3; // lengthSizeMinusOne = 3 -> 4-byte lengths
        hvcc[22] = 3; // 3 arrays
        for (nal_type, unit) in [(32u8, &vps), (33, &sps), (34, &pps)] {
            hvcc.push(0x80 | nal_type);
            hvcc.extend_from_slice(&1u16.to_be_bytes());
            hvcc.extend_from_slice(&(unit.len() as u16).to_be_bytes());
            hvcc.extend_from_slice(unit);
        }

        let mut headers = HevcHeaders::default();
        headers.sequence(&hvcc).unwrap();

        let idr = nal(20, &[0xde, 0xad]);
        let filler = nal(38, &[0xff; 64]);
        let mut avcc_like = Vec::new();
        for unit in [&idr, &filler] {
            avcc_like.extend_from_slice(&(unit.len() as u32).to_be_bytes());
            avcc_like.extend_from_slice(unit);
        }
        let (out, is_idr) = headers.packet(&avcc_like, true).unwrap();
        assert!(is_idr);
        assert_eq!(out, annex_b(&[vps, sps, pps, idr]));
    }

    #[test]
    fn hevc_sequence_and_packet_reject_malformed_hvcc_non_vcl_and_incomplete_headers() {
        assert_eq!(OutputCodec::H264.as_str(), "h264");
        assert!(!OutputCodec::H264.is_hevc());
        assert_eq!(OutputCodec::Hevc.as_str(), "hevc");
        assert!(OutputCodec::Hevc.is_hevc());

        let mut headers = HevcHeaders::default();
        // Unrecognized format and truncated 1-byte Annex-B sequence NAL.
        assert!(headers.sequence(&[]).is_err());
        assert!(headers.sequence(&[2; 23]).is_err());
        assert!(headers.sequence(&[0, 0, 0, 1, 0x40]).is_err());

        // Malformed hvcC variants: reserved length width 3, truncated array, truncated length,
        // NAL length < 2, and NAL length past remaining buffer.
        let mut reserved = vec![0u8; 23];
        reserved[0] = 1;
        reserved[21] = 2; // lengthSizeMinusOne = 2 -> reserved length_width = 3
        assert!(headers.sequence(&reserved).is_err());

        let mut bad_hvcc = vec![0u8; 23];
        bad_hvcc[0] = 1;
        bad_hvcc[21] = 3;
        bad_hvcc[22] = 1; // 1 array declared, 0 bytes following
        assert!(headers.sequence(&bad_hvcc).is_err());

        let mut trunc_len = bad_hvcc.clone();
        trunc_len.extend_from_slice(&[0x20, 0x00, 0x01, 0x00]); // 1 NALU, only 1 len byte
        assert!(headers.sequence(&trunc_len).is_err());

        let mut short_nal = bad_hvcc.clone();
        short_nal.extend_from_slice(&[0x20, 0x00, 0x01, 0x00, 0x01, 0x40]); // len = 1 < 2
        assert!(headers.sequence(&short_nal).is_err());

        let mut oob_nal = bad_hvcc;
        oob_nal.extend_from_slice(&[0x20, 0x00, 0x01, 0x00, 0x05, 0x40, 0x01]); // len 5 > 2
        assert!(headers.sequence(&oob_nal).is_err());

        // 3-byte start code sequence resets length_width back to Annex-B.
        let vps = nal(32, &[0x11]);
        let sps = nal(33, &[0x22]);
        let pps = nal(34, &[0x33]);
        let mut partial = Vec::new();
        for unit in [&vps, &sps] {
            partial.extend_from_slice(&[0, 0, 1]);
            partial.extend_from_slice(unit);
        }
        headers.sequence(&partial).unwrap();
        // Missing PPS still rejects IDR.
        assert!(headers.packet(&annex_b(&[nal(19, &[0xaa])]), true).is_err());

        // Non-VCL-only access unit (AUD + Filler) fails even when require_idr is false.
        let aud = nal(35, &[0x50]);
        let filler = nal(38, &[0xff; 8]);
        assert!(headers
            .packet(&annex_b(&[aud.clone(), filler.clone()]), false)
            .is_err());

        // Non-IDR keeps AUD while stripping Filler, and CodecHeaders delegates HEVC cleanly.
        let trail = nal(1, &[0x77]);
        let (p_out, is_idr) = headers
            .packet(&annex_b(&[aud.clone(), trail.clone(), filler]), false)
            .unwrap();
        assert!(!is_idr);
        assert_eq!(p_out, annex_b(&[aud, trail]));

        let mut wrapper = CodecHeaders::new(OutputCodec::Hevc);
        wrapper
            .sequence(&annex_b(&[vps.clone(), sps.clone(), pps.clone()]))
            .unwrap();
        let idr = nal(20, &[0x55]);
        let (wrapped, is_idr) = wrapper
            .packet(&annex_b(std::slice::from_ref(&idr)), true)
            .unwrap();
        assert!(is_idr);
        assert_eq!(wrapped, annex_b(&[vps, sps, pps, idr]));
    }
}

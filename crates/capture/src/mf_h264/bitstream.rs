use super::{failure, Result};
use crate::{memory::try_reserve, RawFrame};

fn coded_size(w: usize, h: usize) -> Result<(usize, usize)> {
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Err(failure("invalid BGRA extent or stride"));
    }
    let width = w.next_multiple_of(2);
    let height = h.next_multiple_of(2);
    let pixels = width * height;
    if pixels > 8192 * 4320 {
        return Err(failure("NV12 image too large"));
    }
    Ok((width, height))
}

fn extent(frame: &RawFrame) -> Result<(usize, usize)> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let coded = coded_size(w, h)?;
    let stride = frame.stride as usize;
    if stride < w * 4
        || stride
            .checked_mul(h)
            .is_none_or(|len| len > frame.bgra.len())
    {
        return Err(failure("invalid BGRA extent or stride"));
    }
    Ok(coded)
}

// A replacement encoder needs only NV12. Never materialize a second full BGRA desktop.
pub(super) fn black_nv12(width: u32, height: u32, out: &mut Vec<u8>) -> Result<(u32, u32)> {
    let (width, height) = coded_size(width as usize, height as usize)?;
    let pixels = width * height;
    out.clear();
    try_reserve(out, pixels + pixels / 2)?;
    out.resize(pixels, 16);
    out.resize(pixels + pixels / 2, 128);
    Ok((width as u32, height as u32))
}

#[derive(Clone, Copy)]
struct Region {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl Region {
    fn clipped(r: &crate::RectHint, frame: &RawFrame) -> Option<Self> {
        let right = r.x.saturating_add(r.width).min(frame.width);
        let bottom = r.y.saturating_add(r.height).min(frame.height);
        // Reject empty intersections before rounding out to chroma boundaries.
        (r.x < right && r.y < bottom).then(|| Self {
            x0: r.x as usize & !1,
            y0: r.y as usize & !1,
            x1: (right as usize).next_multiple_of(2),
            y1: (bottom as usize).next_multiple_of(2),
        })
    }
}

fn has_avx2() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    return std::is_x86_feature_detected!("avx2");
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    false
}

/// BT.709 limited range. Round once per 2x2 chroma block and extend odd edges.
pub(super) fn nv12(frame: &RawFrame, out: &mut Vec<u8>) -> Result<(u32, u32)> {
    let (width, height) = extent(frame)?;
    let pixels = width * height;
    let len = pixels + pixels / 2;
    if out.capacity() < len {
        // The full conversion overwrites every byte. Do not copy an old resolution.
        *out = Vec::new();
        try_reserve(out, len)?;
    }
    out.resize(len, 0);
    let region = Region {
        x0: 0,
        y0: 0,
        x1: width,
        y1: height,
    };
    convert(frame, out, width, region, true);
    Ok((width as u32, height as u32))
}

pub(super) fn nv12_incremental(
    frame: &RawFrame,
    out: &mut Vec<u8>,
    full: bool,
) -> Result<(u32, u32)> {
    if full || frame.dirty_rects.is_empty() || frame.dirty_rects.len() > 64 {
        return nv12(frame, out);
    }
    let (width, height) = extent(frame)?;
    let pixels = width * height;
    let expected_len = pixels + pixels / 2;
    if out.len() != expected_len {
        return nv12(frame, out);
    }
    let regions = frame
        .dirty_rects
        .iter()
        .filter_map(|r| Region::clipped(r, frame));
    let area: usize = regions.clone().map(|r| (r.x1 - r.x0) * (r.y1 - r.y0)).sum();
    if area > pixels * 65 / 100 {
        return nv12(frame, out);
    }
    for region in regions {
        convert(frame, out, width, region, true);
    }
    Ok((width as u32, height as u32))
}

fn convert(frame: &RawFrame, out: &mut [u8], width: usize, region: Region, allow_simd: bool) {
    let (w, h, stride) = (
        frame.width as usize,
        frame.height as usize,
        frame.stride as usize,
    );
    let vector_end = if allow_simd && has_avx2() {
        region.x0 + (region.x1.min(w) - region.x0) / 8 * 8
    } else {
        region.x0
    };
    let (luma, uv) = out.split_at_mut(width * h.next_multiple_of(2));
    for y in (region.y0..region.y1).step_by(2) {
        let bottom = (y + 1).min(h - 1);
        let rows = [y, bottom].map(|row| &frame.bgra[row * stride..][..w * 4]);
        let ys = &mut luma[y * width..][..width * 2];
        let chroma = &mut uv[y / 2 * width..][..width];
        let start = region.x0;
        let end = if y == bottom { start } else { vector_end };
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if end > start {
            let (top_y, bottom_y) = ys.split_at_mut(width);
            // SAFETY: Runtime AVX2 detection, complete groups of eight real pixels only.
            unsafe {
                avx2::span(
                    rows.map(|row| &row[start * 4..end * 4]),
                    &mut top_y[start..end],
                    &mut bottom_y[start..end],
                    &mut chroma[start..end],
                );
            }
        }
        for x in (end..region.x1).step_by(2) {
            let right = (x + 1).min(w - 1);
            let (mut red, mut green, mut blue) = (0i32, 0i32, 0i32);
            for (dy, row) in rows.iter().enumerate() {
                for (dx, pixel) in [x, right].into_iter().enumerate() {
                    let p = pixel * 4;
                    let b = i32::from(row[p]);
                    let g = i32::from(row[p + 1]);
                    let r = i32::from(row[p + 2]);
                    ys[dy * width + x + dx] =
                        (16 + ((11966 * r + 40254 * g + 4064 * b + 32768) >> 16)) as u8;
                    red += r;
                    green += g;
                    blue += b;
                }
            }
            chroma[x] = (128 + ((-6596 * red - 22188 * green + 28784 * blue + 131072) >> 18)) as u8;
            chroma[x + 1] =
                (128 + ((28784 * red - 26145 * green - 2639 * blue + 131072) >> 18)) as u8;
        }
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod avx2 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn rgb(src: &[u8; 32]) -> [__m256i; 3] {
        // SAFETY: Exactly eight BGRA pixels, no alignment requirement.
        let p = unsafe { _mm256_loadu_si256(src.as_ptr().cast()) };
        let mask = _mm256_set1_epi32(255);
        [
            _mm256_and_si256(_mm256_srli_epi32::<16>(p), mask),
            _mm256_and_si256(_mm256_srli_epi32::<8>(p), mask),
            _mm256_and_si256(p, mask),
        ]
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn store(dst: &mut [u8; 8], values: __m256i) {
        // Narrow only after rounding, when every lane is in the limited range.
        let words = _mm_packus_epi32(
            _mm256_castsi256_si128(values),
            _mm256_extracti128_si256::<1>(values),
        );
        let bytes = _mm_packus_epi16(words, words);
        // SAFETY: The unaligned store writes exactly eight bytes.
        unsafe { _mm_storel_epi64(dst.as_mut_ptr().cast(), bytes) };
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn luma([r, g, b]: [__m256i; 3]) -> __m256i {
        let rg = _mm256_add_epi32(
            _mm256_mullo_epi32(r, _mm256_set1_epi32(11966)),
            _mm256_mullo_epi32(g, _mm256_set1_epi32(40254)),
        );
        let bias_b = _mm256_add_epi32(
            _mm256_set1_epi32((16 << 16) + 32768),
            _mm256_mullo_epi32(b, _mm256_set1_epi32(4064)),
        );
        _mm256_srli_epi32::<16>(_mm256_add_epi32(rg, bias_b))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn blocks(top: __m256i, bottom: __m256i) -> __m256i {
        let sum = _mm256_add_epi32(top, bottom);
        // Duplicate each 2x2 sum into adjacent lanes for alternating U/V weights.
        _mm256_add_epi32(sum, _mm256_shuffle_epi32::<0xb1>(sum))
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn span(rows: [&[u8]; 2], top: &mut [u8], bottom: &mut [u8], uv: &mut [u8]) {
        let [a, b] = rows.map(|row| row.as_chunks::<32>().0);
        let (top, _) = top.as_chunks_mut::<8>();
        let (bottom, _) = bottom.as_chunks_mut::<8>();
        let (uv, _) = uv.as_chunks_mut::<8>();
        let red = _mm256_setr_epi32(-6596, 28784, -6596, 28784, -6596, 28784, -6596, 28784);
        let green = _mm256_setr_epi32(
            -22188, -26145, -22188, -26145, -22188, -26145, -22188, -26145,
        );
        let blue = _mm256_setr_epi32(28784, -2639, 28784, -2639, 28784, -2639, 28784, -2639);
        for i in 0..uv.len() {
            // SAFETY: All helpers have the same AVX2 requirement as this function.
            unsafe {
                let first = rgb(&a[i]);
                let second = rgb(&b[i]);
                store(&mut top[i], luma(first));
                store(&mut bottom[i], luma(second));
                let r = _mm256_mullo_epi32(blocks(first[0], second[0]), red);
                let g = _mm256_mullo_epi32(blocks(first[1], second[1]), green);
                let b = _mm256_mullo_epi32(blocks(first[2], second[2]), blue);
                let bias = _mm256_set1_epi32((128 << 18) + 131072);
                let sum = _mm256_add_epi32(_mm256_add_epi32(r, g), _mm256_add_epi32(b, bias));
                store(&mut uv[i], _mm256_srli_epi32::<18>(sum));
            }
        }
    }
}

const START: [u8; 4] = [0, 0, 0, 1];

/// H.264 Filler Data NAL unit type (ITU-T H.264 Table 7-1).
pub const H264_NAL_FILLER: u8 = 12;
/// HEVC Filler Data NAL unit type (`FD_NUT`, ITU-T H.265 Table 7-1).
pub const HEVC_NAL_FILLER: u8 = 38;

#[inline]
pub fn h264_nal_type(unit: &[u8]) -> Option<u8> {
    unit.first().map(|&b| b & 0x1f)
}

#[inline]
pub fn hevc_nal_type(unit: &[u8]) -> Option<u8> {
    (unit.len() >= 2).then(|| (unit[0] >> 1) & 0x3f)
}

/// Returns `true` when `unit` (without start code) is an H.264 Filler Data NAL (type 12).
#[inline]
pub fn is_h264_filler_nal(unit: &[u8]) -> bool {
    h264_nal_type(unit) == Some(H264_NAL_FILLER)
}

/// Returns `true` when `unit` (without start code) is an HEVC Filler Data NAL (type 38 / `FD_NUT`).
#[inline]
pub fn is_hevc_filler_nal(unit: &[u8]) -> bool {
    hevc_nal_type(unit) == Some(HEVC_NAL_FILLER)
}

/// Strips H.264 Filler Data NAL units (type 12) from an Annex-B bitstream,
/// normalizing all remaining NAL start codes to 4-byte `00 00 00 01`.
pub fn strip_h264_filler_annex_b(bytes: &[u8]) -> Result<Vec<u8>> {
    strip_filler_annex_b(bytes, is_h264_filler_nal)
}

/// Strips HEVC Filler Data NAL units (type 38 / `FD_NUT`) from an Annex-B bitstream,
/// normalizing all remaining NAL start codes to 4-byte `00 00 00 01`.
pub fn strip_hevc_filler_annex_b(bytes: &[u8]) -> Result<Vec<u8>> {
    strip_filler_annex_b(bytes, is_hevc_filler_nal)
}

fn strip_filler_annex_b(bytes: &[u8], is_filler: impl Fn(&[u8]) -> bool) -> Result<Vec<u8>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut parsed = units(bytes, None)?;
    parsed.retain(|unit| !is_filler(unit));
    assemble_annex_b(&[], &parsed, usize::MAX)
}

// Short length prefixes grow to four bytes and an IDR may need cached headers.
// Bound the normalized size before allocating rather than growing a full packet twice.
pub(crate) fn assemble_annex_b(headers: &[&[u8]], body: &[&[u8]], limit: usize) -> Result<Vec<u8>> {
    let units = headers.iter().chain(body);
    let len = units
        .clone()
        .try_fold(0usize, |n, unit| n.checked_add(START.len() + unit.len()))
        .filter(|&len| len <= limit)
        .ok_or_else(|| failure("oversized video access unit"))?;
    let mut out = Vec::new();
    try_reserve(&mut out, len)?;
    for unit in units {
        out.extend_from_slice(&START);
        out.extend_from_slice(unit);
    }
    Ok(out)
}

pub(crate) fn split_nal_units(bytes: &[u8], length_width: Option<usize>) -> Result<Vec<&[u8]>> {
    units(bytes, length_width)
}

fn push_unit<'a>(units: &mut Vec<&'a [u8]>, unit: &'a [u8]) -> Result<()> {
    if units.len() == units.capacity() {
        let additional = units.len().max(4);
        try_reserve(units, additional)?;
    }
    units.push(unit);
    Ok(())
}

pub(crate) fn copy_bytes(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    try_reserve(&mut out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(out)
}

fn units(bytes: &[u8], length_width: Option<usize>) -> Result<Vec<&[u8]>> {
    let mut result = Vec::new();
    let mut start = 0;
    if length_width.is_none() && (bytes.starts_with(&START) || bytes.starts_with(&START[1..])) {
        for (i, window) in bytes.windows(3).enumerate() {
            if window == &START[1..] {
                if start != 0 {
                    let end = if bytes[i - 1] == 0 { i - 1 } else { i };
                    if start >= end {
                        return Err(failure("empty NAL unit"));
                    }
                    push_unit(&mut result, &bytes[start..end])?;
                }
                start = i + 3;
            }
        }
        if start >= bytes.len() {
            return Err(failure("truncated NAL unit"));
        }
        push_unit(&mut result, &bytes[start..])?;
    } else {
        // The length prefix can itself start with 00 00 01. Honor avcC before sniffing.
        let mut rest = bytes;
        while !rest.is_empty() {
            let (size, data) = rest
                .split_at_checked(length_width.unwrap_or(4))
                .ok_or_else(|| failure("truncated AVC length"))?;
            let n = size.iter().fold(0usize, |n, b| (n << 8) | usize::from(*b));
            if n == 0 || n > data.len() {
                return Err(failure("invalid AVC NAL length"));
            }
            push_unit(&mut result, &data[..n])?;
            rest = &data[n..];
        }
    }
    Ok(result)
}

#[derive(Default)]
pub(crate) struct Headers {
    sps: Vec<u8>,
    pps: Vec<u8>,
    length_width: Option<usize>,
}

impl Headers {
    fn remember(&mut self, unit: &[u8]) -> Result<()> {
        let header = match unit[0] & 31 {
            7 => &mut self.sps,
            8 => &mut self.pps,
            _ => return Ok(()),
        };
        if header.as_slice() != unit {
            *header = copy_bytes(unit)?;
        }
        Ok(())
    }

    pub fn sequence(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.first() == Some(&1) {
            // AVCDecoderConfigurationRecord stores SPS and PPS in two counted groups.
            let mut data = bytes.get(5..).ok_or_else(|| failure("short avcC header"))?;
            let length_width = usize::from(bytes[4] & 3) + 1;
            if length_width == 3 {
                return Err(failure("reserved avcC length size"));
            }
            for mask in [31, 255] {
                let (count, tail) = data
                    .split_first()
                    .ok_or_else(|| failure("missing avcC group"))?;
                data = tail;
                for _ in 0..(count & mask) {
                    let (size, rest) = data
                        .split_at_checked(2)
                        .ok_or_else(|| failure("short avcC length"))?;
                    let n = u16::from_be_bytes([size[0], size[1]]) as usize;
                    if n == 0 || n > rest.len() {
                        return Err(failure("invalid avcC length"));
                    }
                    self.remember(&rest[..n])?;
                    data = &rest[n..];
                }
            }
            self.length_width = Some(length_width);
        } else {
            self.length_width = None;
            for unit in units(bytes, None)? {
                self.remember(unit)?;
            }
        }
        Ok(())
    }

    pub fn packet(&mut self, bytes: &[u8], require_idr: bool) -> Result<(Vec<u8>, bool)> {
        let mut units = units(bytes, self.length_width)?;
        let mut idr = false;
        let mut vcl = false;
        for unit in &units {
            self.remember(unit)?;
            let kind = unit[0] & 31;
            vcl |= matches!(kind, 1..=5);
            idr |= kind == 5;
        }
        if !vcl || (require_idr && !idr) {
            return Err(failure("missing H.264 picture or requested IDR"));
        }
        if idr && (self.sps.is_empty() || self.pps.is_empty()) {
            return Err(failure("IDR without SPS/PPS"));
        }
        let headers = [self.sps.as_slice(), self.pps.as_slice()];
        units.retain(|unit| {
            let kind = unit[0] & 31;
            kind != H264_NAL_FILLER && !(idr && matches!(kind, 7..=9))
        });
        let out = assemble_annex_b(
            if idr { &headers } else { &[] },
            &units,
            tailnet_desk_protocol::MAX_FRAME_PAYLOAD_BYTES - 34,
        )?;
        Ok((out, idr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn image(pixel: [u8; 4]) -> RawFrame {
        RawFrame {
            sequence: 0,
            monitor_id: 1,
            width: 1,
            height: 1,
            stride: 8,
            timestamp_ms: 1,
            bgra: [pixel, [42; 4]].concat(),
            dirty_rects: Vec::new(),
            cursor: None,
            cursor_rect: None,
        }
    }
    #[test]
    fn bt709_limited_range_odd_edges_and_stride() {
        let mut data = Vec::new();
        for (pixel, y, u, v) in [
            ([0, 0, 0, 255], 16, 128, 128),
            ([255; 4], 235, 128, 128),
            ([128; 4], 126, 128, 128),
            ([0, 0, 255, 0], 63, 102, 240),
            ([0, 255, 0, 255], 173, 42, 26),
            ([255, 0, 0, 1], 32, 240, 118),
        ] {
            let (w, h) = nv12(&image(pixel), &mut data).unwrap();
            assert_eq!((w, h), (2, 2));
            assert_eq!(data, [y, y, y, y, u, v]);
        }
        let mut frame = image([0; 4]);
        frame.width = 2;
        frame.height = 2;
        frame.bgra = vec![0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 0, 0, 0, 0];
        nv12(&frame, &mut data).unwrap();
        assert_eq!(data, [63, 173, 32, 16, 128, 128]);
        frame.stride = 7;
        assert!(nv12(&frame, &mut data).is_err());
    }
    #[test]
    fn trial_black_matches_padded_nv12_and_rejects_invalid_sizes_before_allocation() {
        let mut black = Vec::new();
        assert!(black_nv12(u32::MAX, 1, &mut black).is_err());
        assert!(black_nv12(8192, 4321, &mut black).is_err());
        let mut frame = patterned(7, 3, 0);
        frame.bgra.fill(0);
        let mut reference = Vec::new();
        let size = nv12(&frame, &mut reference).unwrap();
        assert_eq!(black_nv12(7, 3, &mut black).unwrap(), size);
        assert_eq!(black, reference);
    }

    #[test]
    fn annex_b_limit_includes_restored_headers_and_longer_start_codes() {
        let headers: &[&[u8]] = &[&[0x67], &[0x68]];
        let body = units(&[0, 0, 1, 0x65, 1], None).unwrap();
        assert!(assemble_annex_b(headers, &body, 15).is_err());
        assert_eq!(
            assemble_annex_b(headers, &body, 16).unwrap(),
            [0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 1]
        );
    }

    #[test]
    fn nv12_reuses_storage_and_replicates_only_odd_edges() {
        let mut frame = image([0; 4]);
        frame.width = 3;
        frame.height = 3;
        frame.stride = 16;
        frame.bgra = (0..48).map(|n| n * 5).collect();
        let mut data = Vec::with_capacity(24);
        let ptr = data.as_ptr();
        assert_eq!(nv12(&frame, &mut data).unwrap(), (4, 4));
        let odd = data.clone();
        for row in frame.bgra.as_chunks_mut::<16>().0 {
            row.copy_within(8..12, 12);
        }
        frame.bgra.extend_from_within(32..48);
        frame.width = 4;
        frame.height = 4;
        nv12(&frame, &mut data).unwrap();
        assert_eq!(data, odd);
        assert_eq!(ptr, data.as_ptr());
    }

    fn patterned(w: u32, h: u32, padding: u32) -> RawFrame {
        let mut frame = image([0; 4]);
        frame.width = w;
        frame.height = h;
        frame.stride = w * 4 + padding;
        let mut seed = 0x70_90_12u32;
        frame.bgra = (0..frame.stride * h)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 24) as u8
            })
            .collect();
        frame
    }

    #[test]
    fn avx2_dispatch_matches_scalar_byte_for_byte() {
        eprintln!("AVX2 available: {}", has_avx2());
        for (w, h, padding) in [
            (1, 1, 0),
            (7, 2, 3),
            (8, 2, 0),
            (9, 3, 5),
            (16, 5, 0),
            (17, 6, 1),
            (23, 7, 11),
            (127, 65, 19),
            (1920, 1080, 0),
        ] {
            let frame = patterned(w, h, padding);
            let (width, height) = extent(&frame).unwrap();
            let mut scalar = vec![0; width * height * 3 / 2];
            let region = Region {
                x0: 0,
                y0: 0,
                x1: width,
                y1: height,
            };
            convert(&frame, &mut scalar, width, region, false);
            let mut actual = Vec::new();
            assert_eq!(
                nv12(&frame, &mut actual).unwrap(),
                (width as u32, height as u32)
            );
            assert!(actual == scalar, "mismatch at {w}x{h}, padding {padding}");
        }
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> crate::RectHint {
        crate::RectHint {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn incremental_matches_full_for_clipped_overlapping_and_odd_damage() {
        let mut frame = patterned(35, 17, 9);
        let mut cached = Vec::new();
        nv12(&frame, &mut cached).unwrap();
        for hints in [
            vec![rect(3, 5, 1, 1)],
            vec![rect(3, 1, 17, 5), rect(23, 11, 12, 6)],
            vec![rect(7, 3, 12, 7), rect(11, 5, 14, 6)],
            vec![rect(34, 16, u32::MAX, u32::MAX), rect(0, 16, 35, 1)],
            vec![rect(5, 5, 0, 4), rect(u32::MAX, 0, 1, 1), rect(0, 17, 1, 2)],
        ] {
            for r in &hints {
                for y in r.y..r.y.saturating_add(r.height).min(frame.height) {
                    for x in r.x..r.x.saturating_add(r.width).min(frame.width) {
                        let i = (y * frame.stride + x * 4) as usize;
                        frame.bgra[i..i + 3].fill(255);
                    }
                }
            }
            frame.dirty_rects = hints;
            let mut expected = Vec::new();
            let dims = nv12(&frame, &mut expected).unwrap();
            assert_eq!(nv12_incremental(&frame, &mut cached, false).unwrap(), dims);
            assert_eq!(cached, expected);
        }
    }

    #[test]
    fn incremental_writes_only_expanded_blocks_and_rebuilds_invalid_history() {
        let mut frame = patterned(20, 10, 3);
        let mut full = Vec::new();
        nv12(&frame, &mut full).unwrap();
        let small = rect(3, 3, 9, 1);
        frame.dirty_rects = vec![small, rect(13, 1, 0, 1), rect(21, 1, 1, 1)];
        let mut cached = vec![0; full.len()];
        nv12_incremental(&frame, &mut cached, false).unwrap();
        let mut expected = vec![0; full.len()];
        for row in [2, 3, 11] {
            let span = row * 20 + 2..row * 20 + 12;
            expected[span.clone()].copy_from_slice(&full[span]);
        }
        assert_eq!(cached, expected);
        for (hints, force, len) in [
            (vec![], false, full.len()),
            (vec![small], true, full.len()),
            (vec![small], false, 6),
            (vec![rect(20, 0, 1, 1); 65], false, full.len()),
            (vec![rect(0, 0, 13, 10)], false, full.len()),
            (vec![rect(0, 0, 10, 8); 2], false, full.len()),
        ] {
            frame.dirty_rects = hints;
            cached = vec![0; len];
            nv12_incremental(&frame, &mut cached, force).unwrap();
            assert_eq!(cached, full);
        }
        frame.stride = 79;
        assert!(nv12_incremental(&frame, &mut cached, false).is_err());
        assert_eq!(cached, full);
    }

    #[test]
    fn idr_requires_headers_and_repeats_them() {
        let mut headers = Headers::default();
        let idr = [0, 0, 1, 0x65, 2];
        assert!(headers.packet(&idr, true).is_err());
        headers
            .sequence(&[1, 77, 0, 42, 255, 225, 0, 2, 0x67, 1, 1, 0, 2, 0x68, 2])
            .unwrap();
        let (out, key) = headers.packet(&[0, 0, 0, 2, 0x65, 2], true).unwrap();
        assert!(key);
        assert_eq!(
            out,
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 2]
        );
        assert_eq!(Headers::default().packet(&out, true).unwrap().0, out);
        let mut ambiguous = vec![0, 0, 1, 0x41, 0x65];
        ambiguous.resize(325, 2);
        let (converted, key) = headers.packet(&ambiguous, true).unwrap();
        assert!(key);
        assert_eq!(&converted[16..], &ambiguous[4..]);
        assert_eq!(
            headers.packet(&[0, 0, 0, 2, 0x41, 1], false).unwrap(),
            (vec![0, 0, 0, 1, 0x41, 1], false)
        );
        assert!(headers.packet(&[0, 0, 0, 2, 0x41, 1], true).is_err());
        for invalid in [&[0, 0, 1][..], &[0, 0, 0, 3, 2], &[0, 0, 1, 0, 0, 1]] {
            assert!(headers.packet(invalid, false).is_err());
        }
    }

    #[test]
    fn strip_h264_filler_nal_removes_type_12_and_preserves_video_nals() {
        // AUD(9) + SPS(7) + PPS(8) + IDR(5) + huge Filler(12) + trailing Filler(12)
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x10]); // AUD
        raw.extend_from_slice(&[0, 0, 1, 0x67, 0x4d, 0x40]); // SPS (3-byte start code)
        raw.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xee]); // PPS
        raw.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]); // IDR
        raw.extend_from_slice(&[0, 0, 0, 1, 0x0c]); // Filler type 12
        raw.extend(std::iter::repeat_n(0xffu8, 16_000));
        raw.push(0x80);
        raw.extend_from_slice(&[0, 0, 1, 0x2c, 0xff, 0x80]); // Filler with nal_ref_idc=1 -> still type 12

        let stripped = strip_h264_filler_annex_b(&raw).unwrap();
        assert_eq!(
            stripped,
            [
                0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x67, 0x4d, 0x40, 0, 0, 0, 1, 0x68, 0xee, 0, 0,
                0, 1, 0x65, 0x88, 0x84
            ]
        );
        assert!(stripped.len() < 40);

        // Headers::packet also strips Filler NALs automatically on IDR and P-frames.
        let mut headers = Headers::default();
        let (pkt, idr) = headers.packet(&raw, true).unwrap();
        assert!(idr);
        assert_eq!(
            pkt,
            [0, 0, 0, 1, 0x67, 0x4d, 0x40, 0, 0, 0, 1, 0x68, 0xee, 0, 0, 0, 1, 0x65, 0x88, 0x84]
        );

        let mut p_frame = vec![0, 0, 0, 1, 0x41, 0x9a, 0x00, 0, 0, 1, 0x0c, 0xff, 0x80];
        p_frame.extend_from_slice(&[0, 0, 0, 1, 0x0c, 0xff, 0xff, 0x80]);
        let (p_out, p_idr) = headers.packet(&p_frame, false).unwrap();
        assert!(!p_idr);
        assert_eq!(p_out, [0, 0, 0, 1, 0x41, 0x9a]);
    }

    #[test]
    fn strip_hevc_filler_nal_removes_type_38_fd_nut_and_preserves_hevc_nals() {
        // HEVC header byte0 = (nal_type << 1), byte1 = 0x01 (temporal_id_plus1 = 1)
        let hevc_hdr = |nal_type: u8| [nal_type << 1, 0x01];
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&hevc_hdr(35)); // AUD
        raw.push(0x50);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&hevc_hdr(32)); // VPS
        raw.push(0xaa);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&hevc_hdr(33)); // SPS
        raw.push(0xbb);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&hevc_hdr(34)); // PPS
        raw.push(0xcc);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&hevc_hdr(20)); // IDR_N_LP
        raw.extend_from_slice(&[0x11, 0x22]);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&hevc_hdr(38)); // FD_NUT (Filler 38)
        raw.extend(std::iter::repeat_n(0xffu8, 16_000));
        raw.push(0x80);

        assert!(is_hevc_filler_nal(&[38 << 1, 0x01, 0xff]));
        assert!(!is_hevc_filler_nal(&[38 << 1])); // truncated 1-byte HEVC header
        assert!(!is_hevc_filler_nal(&[20 << 1, 0x01, 0x00]));

        let stripped = strip_hevc_filler_annex_b(&raw).unwrap();
        let expected_nals: Vec<u8> = split_nal_units(&stripped, None)
            .unwrap()
            .into_iter()
            .filter_map(hevc_nal_type)
            .collect();
        assert_eq!(expected_nals, [35, 32, 33, 34, 20]);
        assert!(stripped.len() < 64);
    }
}

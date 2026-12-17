use super::{failure, Result};
use crate::RawFrame;

/// BT.709 limited range. Round once per 2x2 chroma block and extend odd edges.
pub(super) fn nv12(frame: &RawFrame, out: &mut Vec<u8>) -> Result<(u32, u32)> {
    let (w, h, stride) = (
        frame.width as usize,
        frame.height as usize,
        frame.stride as usize,
    );
    if w == 0
        || h == 0
        || w > 16384
        || h > 16384
        || stride < w * 4
        || stride
            .checked_mul(h)
            .is_none_or(|len| len > frame.bgra.len())
    {
        return Err(failure("invalid BGRA extent or stride"));
    }
    let width = w.next_multiple_of(2);
    let height = h.next_multiple_of(2);
    let pixels = width * height;
    if pixels > 8192 * 4320 {
        return Err(failure("NV12 image too large"));
    }
    out.resize(pixels + pixels / 2, 0);
    let (luma, uv) = out.split_at_mut(pixels);
    let mut convert_rows = |y: usize, bottom: usize| {
        let rows = [y, bottom].map(|row| &frame.bgra[row * stride..][..w * 4]);
        let ys = &mut luma[y * width..][..width * 2];
        let chroma = &mut uv[y / 2 * width..][..width];
        let mut block = |x: usize, right: usize| {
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
        };
        for x in (0..w - 1).step_by(2) {
            block(x, x + 1);
        }
        if w != width {
            block(w - 1, w - 1);
        }
    };
    for y in (0..h - 1).step_by(2) {
        convert_rows(y, y + 1);
    }
    if h != height {
        convert_rows(h - 1, h - 1);
    }
    Ok((width as u32, height as u32))
}

const START: [u8; 4] = [0, 0, 0, 1];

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
                    result.push(&bytes[start..end]);
                }
                start = i + 3;
            }
        }
        if start >= bytes.len() {
            return Err(failure("truncated NAL unit"));
        }
        result.push(&bytes[start..]);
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
            result.push(&data[..n]);
            rest = &data[n..];
        }
    }
    Ok(result)
}

#[derive(Default)]
pub(super) struct Headers {
    sps: Vec<u8>,
    pps: Vec<u8>,
    length_width: Option<usize>,
}

impl Headers {
    fn remember(&mut self, unit: &[u8]) {
        match unit[0] & 31 {
            7 => self.sps = unit.to_vec(),
            8 => self.pps = unit.to_vec(),
            _ => {}
        }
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
                    self.remember(&rest[..n]);
                    data = &rest[n..];
                }
            }
            self.length_width = Some(length_width);
        } else {
            self.length_width = None;
            for unit in units(bytes, None)? {
                self.remember(unit);
            }
        }
        Ok(())
    }

    pub fn packet(&mut self, bytes: &[u8], require_idr: bool) -> Result<(Vec<u8>, bool)> {
        let units = units(bytes, self.length_width)?;
        let mut idr = false;
        let mut vcl = false;
        for unit in &units {
            self.remember(unit);
            let kind = unit[0] & 31;
            vcl |= matches!(kind, 1..=5);
            idr |= kind == 5;
        }
        if !vcl || (require_idr && !idr) {
            return Err(failure("missing H.264 picture or requested IDR"));
        }
        let mut out = Vec::with_capacity(bytes.len());
        if idr {
            if self.sps.is_empty() || self.pps.is_empty() {
                return Err(failure("IDR without SPS/PPS"));
            }
            for unit in [&self.sps, &self.pps] {
                out.extend_from_slice(&START);
                out.extend_from_slice(unit);
            }
        }
        for unit in units {
            if matches!(unit[0] & 31, 7..=9) && idr {
                continue;
            }
            out.extend_from_slice(&START);
            out.extend_from_slice(unit);
        }
        if out.len() > tailnet_desk_protocol::MAX_FRAME_PAYLOAD_BYTES - 34 {
            return Err(failure("oversized H.264 access unit"));
        }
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
}

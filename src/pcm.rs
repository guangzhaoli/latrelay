//! 交错 f32 → 声卡原生 PCM 格式的转换（Windows 独占模式输出用）。
//!
//! 和平台无关，单独放在这里，在 Mac 上也能跑单元测试。

#![cfg_attr(not(windows), allow(dead_code))]

/// 设备端的采样格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    F32,
    /// 32 位容器，有效位数 32 或 24（高位对齐）
    I32 { valid: u16 },
    I24Packed,
    I16,
}

impl SampleKind {
    pub fn container_bits(self) -> u16 {
        match self {
            SampleKind::F32 | SampleKind::I32 { .. } => 32,
            SampleKind::I24Packed => 24,
            SampleKind::I16 => 16,
        }
    }
    pub fn valid_bits(self) -> u16 {
        match self {
            SampleKind::I32 { valid } => valid,
            k => k.container_bits(),
        }
    }
    pub fn label(self) -> String {
        match self {
            SampleKind::F32 => "float32".into(),
            SampleKind::I32 { valid } => format!("int{valid}/32"),
            SampleKind::I24Packed => "int24".into(),
            SampleKind::I16 => "int16".into(),
        }
    }
    /// 优先顺序：高精度在前（独占模式下没有混音引擎做转换，驱动支持什么就只能给什么）。
    pub const ALL: [SampleKind; 5] =
        [SampleKind::F32, SampleKind::I32 { valid: 32 }, SampleKind::I32 { valid: 24 }, SampleKind::I24Packed, SampleKind::I16];
}

/// 交错 f32 → 设备格式字节（小端）。单独拆出来便于测试。
pub fn convert_samples(src: &[f32], out: &mut [u8], kind: SampleKind) {
    match kind {
        SampleKind::F32 => {
            for (s, o) in src.iter().zip(out.chunks_exact_mut(4)) {
                // 独占模式下没有混音引擎兜底限幅，越界值直接夹住
                let c = if s.is_nan() { 0.0 } else { s.clamp(-1.0, 1.0) };
                o.copy_from_slice(&c.to_le_bytes());
            }
        }
        SampleKind::I32 { valid } => {
            for (s, o) in src.iter().zip(out.chunks_exact_mut(4)) {
                let c = s.clamp(-1.0, 1.0) as f64;
                let v: i32 = if valid >= 32 {
                    (c * 2147483647.0).round() as i32
                } else {
                    // 有效位高位对齐，低位补零
                    ((c * 8388607.0).round() as i32) << 8
                };
                o.copy_from_slice(&v.to_le_bytes());
            }
        }
        SampleKind::I24Packed => {
            for (s, o) in src.iter().zip(out.chunks_exact_mut(3)) {
                let v = (s.clamp(-1.0, 1.0) as f64 * 8388607.0).round() as i32;
                o.copy_from_slice(&v.to_le_bytes()[..3]);
            }
        }
        SampleKind::I16 => {
            for (s, o) in src.iter().zip(out.chunks_exact_mut(2)) {
                let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                o.copy_from_slice(&v.to_le_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conv(src: &[f32], kind: SampleKind) -> Vec<u8> {
        let mut out = vec![0xAAu8; src.len() * kind.container_bits() as usize / 8];
        convert_samples(src, &mut out, kind);
        out
    }

    #[test]
    fn f32_passes_through_and_clamps() {
        let o = conv(&[0.5, -0.25, 2.0, f32::NAN], SampleKind::F32);
        let v: Vec<f32> = o.chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(v, vec![0.5, -0.25, 1.0, 0.0]);
    }

    #[test]
    fn i32_full_precision() {
        let o = conv(&[1.0, -1.0, 0.0, 0.5, 3.0], SampleKind::I32 { valid: 32 });
        let v: Vec<i32> = o.chunks(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(v, vec![i32::MAX, -i32::MAX, 0, 1073741824, i32::MAX]);
    }

    #[test]
    fn i24_in_32_is_left_justified() {
        let o = conv(&[1.0, -1.0, 0.5, -3.0], SampleKind::I32 { valid: 24 });
        let v: Vec<i32> = o.chunks(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(v, vec![8388607 << 8, -8388607 << 8, 4194304 << 8, -8388607 << 8]);
        // 低 8 位补零：小端下第一个字节是 0
        assert!(o.chunks(4).all(|c| c[0] == 0));
    }

    #[test]
    fn i24_packed_little_endian_3_bytes() {
        let o = conv(&[1.0, -1.0, 0.5], SampleKind::I24Packed);
        assert_eq!(o.len(), 9);
        assert_eq!(&o[0..3], &[0xFF, 0xFF, 0x7F]); // +8388607
        assert_eq!(&o[3..6], &[0x01, 0x00, 0x80]); // -8388607
        assert_eq!(&o[6..9], &[0x00, 0x00, 0x40]); // +4194304
    }

    #[test]
    fn i16_scales_and_clamps() {
        let o = conv(&[1.0, -1.0, 0.5, -0.5, 7.0, -7.0], SampleKind::I16);
        let v: Vec<i16> = o.chunks(2).map(|c| i16::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(v, vec![32767, -32767, 16384, -16384, 32767, -32767]);
    }

    #[test]
    fn sine_round_trips_through_every_format() {
        let src: Vec<f32> = (0..480).map(|i| 0.8 * (i as f32 * 0.0575).sin()).collect();
        for kind in SampleKind::ALL {
            let o = conv(&src, kind);
            let back: Vec<f32> = match kind {
                SampleKind::F32 => o.chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect(),
                SampleKind::I32 { .. } => {
                    o.chunks(4).map(|c| i32::from_le_bytes(c.try_into().unwrap()) as f32 / 2147483647.0).collect()
                }
                SampleKind::I24Packed => o
                    .chunks(3)
                    .map(|c| (i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8) as f32 / 8388607.0)
                    .collect(),
                SampleKind::I16 => o.chunks(2).map(|c| i16::from_le_bytes(c.try_into().unwrap()) as f32 / 32767.0).collect(),
            };
            let tol = if kind == SampleKind::I16 { 1.0 / 32767.0 } else { 1e-6 };
            for (a, b) in src.iter().zip(&back) {
                assert!((a - b).abs() <= tol, "{kind:?}: {a} vs {b}");
            }
        }
    }
}

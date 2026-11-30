// 应用图标（蓝底圆角方块 + 白色声波竖条）的像素生成，纯计算、不依赖任何库。
// 同时被 build.rs 用 include! 引入，给 Windows 可执行文件生成内嵌图标资源，
// 所以这里不能用 `//!` 文档注释，也不能 use 外部 crate。

/// 图标 RGBA：几根高低不一的竖条（音量条）。
/// `template` = macOS 菜单栏模板图（纯黑 + 透明，系统按明暗主题着色）；否则为蓝底白条的彩色图标。
pub fn icon_rgba(size: u32, template: bool) -> Vec<u8> {
    const SS: u32 = 4; // 超采样抗锯齿
    let n = size * SS;
    let heights = [0.38f32, 0.72, 1.0, 0.62, 0.34];
    let pad = if template { 0.06 } else { 0.22 };
    let inner = n as f32 * (1.0 - 2.0 * pad);
    let slot = inner / heights.len() as f32;
    let bar_w = slot * 0.6;
    let mut out = vec![0u8; (size * size * 4) as usize];
    let corner = n as f32 * 0.22;
    for y in 0..size {
        for x in 0..size {
            let (mut cover_bar, mut cover_bg) = (0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = (x * SS + sx) as f32 + 0.5;
                    let py = (y * SS + sy) as f32 + 0.5;
                    // 圆角方形底
                    let (cx, cy) = (px.clamp(corner, n as f32 - corner), py.clamp(corner, n as f32 - corner));
                    if (px - cx).powi(2) + (py - cy).powi(2) <= corner * corner {
                        cover_bg += 1;
                    }
                    let rel = px - n as f32 * pad;
                    if rel < 0.0 || rel >= inner {
                        continue;
                    }
                    let i = (rel / slot) as usize;
                    let off = rel - i as f32 * slot;
                    let x0 = (slot - bar_w) / 2.0;
                    if off < x0 || off > x0 + bar_w {
                        continue;
                    }
                    let h = heights[i.min(heights.len() - 1)] * inner;
                    let top = n as f32 / 2.0 - h / 2.0;
                    // 竖条两端做成半圆
                    let r = bar_w / 2.0;
                    let cyb = py.clamp(top + r, top + h - r);
                    let cxb = n as f32 * pad + i as f32 * slot + x0 + r;
                    if (px - cxb).powi(2) + (py - cyb).powi(2) <= r * r {
                        cover_bar += 1;
                    }
                }
            }
            let a_bar = cover_bar as f32 / (SS * SS) as f32;
            let a_bg = cover_bg as f32 / (SS * SS) as f32;
            let o = ((y * size + x) * 4) as usize;
            if template {
                out[o + 3] = (a_bar * 255.0) as u8;
            } else {
                // 蓝底 (80,150,240) 上叠白条
                let (r, g, b) = (80.0 + (255.0 - 80.0) * a_bar, 150.0 + (255.0 - 150.0) * a_bar, 240.0 + 15.0 * a_bar);
                out[o] = r as u8;
                out[o + 1] = g as u8;
                out[o + 2] = b as u8;
                out[o + 3] = (a_bg * 255.0) as u8;
            }
        }
    }
    out
}

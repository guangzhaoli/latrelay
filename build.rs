// 给 Windows 版 LatRelay.exe 内嵌应用图标（资源管理器、快捷方式、任务栏固定都用它）。
//
// 不依赖 rc.exe / windres：直接按 .res 文件格式写出 RT_ICON + RT_GROUP_ICON，
// 交给 MSVC 链接器（link.exe / lld-link 都接受 .res 输入）。图标像素和窗口图标同一份代码。

#[allow(dead_code)]
mod icon {
    include!("src/icon.rs");
}

const SIZES: [u32; 6] = [16, 24, 32, 48, 64, 256];
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" || env != "msvc" {
        return;
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("latrelay-icon.res");
    std::fs::write(&out, build_res()).expect("写图标资源失败");
    // 只给图形界面版（LatRelay.exe），命令行版不需要
    println!("cargo:rustc-link-arg-bin=latrelay={}", out.display());
}

/// 一张图标图像：BITMAPINFOHEADER（高度写两倍）+ 自下而上的 BGRA 像素 + 全 0 的 AND 掩码。
fn dib(size: u32) -> Vec<u8> {
    let rgba = icon::icon_rgba(size, false);
    let mask_row = size.div_ceil(32) * 4;
    let mut v = Vec::new();
    for x in [40u32, size, size * 2] {
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.extend_from_slice(&1u16.to_le_bytes()); // planes
    v.extend_from_slice(&32u16.to_le_bytes()); // bit count
    v.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    v.extend_from_slice(&(size * size * 4 + mask_row * size).to_le_bytes());
    v.extend_from_slice(&[0u8; 16]); // 分辨率、调色板
    for y in (0..size).rev() {
        for x in 0..size {
            let o = ((y * size + x) * 4) as usize;
            v.extend_from_slice(&[rgba[o + 2], rgba[o + 1], rgba[o], rgba[o + 3]]);
        }
    }
    v.resize(v.len() + (mask_row * size) as usize, 0);
    v
}

/// .res 里的一项：32 字节头（类型、名字都用序号）+ 数据，补齐到 4 字节。
fn entry(res: &mut Vec<u8>, ty: u16, name: u16, flags: u16, data: &[u8]) {
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    for w in [0xFFFF, ty, 0xFFFF, name] {
        res.extend_from_slice(&w.to_le_bytes());
    }
    res.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    res.extend_from_slice(&flags.to_le_bytes());
    res.extend_from_slice(&0x0409u16.to_le_bytes()); // 语言：en-US（图标与语言无关）
    res.extend_from_slice(&0u32.to_le_bytes()); // Version
    res.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    res.extend_from_slice(data);
    while res.len() % 4 != 0 {
        res.push(0);
    }
}

fn build_res() -> Vec<u8> {
    // 文件开头必须是一个空项，表示 32 位资源格式
    let mut res = Vec::new();
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    for w in [0xFFFFu16, 0, 0xFFFF, 0] {
        res.extend_from_slice(&w.to_le_bytes());
    }
    res.extend_from_slice(&[0u8; 16]);

    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes()); // 1 = 图标
    group.extend_from_slice(&(SIZES.len() as u16).to_le_bytes());
    for (i, &s) in SIZES.iter().enumerate() {
        let id = i as u16 + 1;
        let data = dib(s);
        entry(&mut res, RT_ICON, id, 0x1010, &data);
        let b = if s >= 256 { 0 } else { s as u8 };
        group.extend_from_slice(&[b, b, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(data.len() as u32).to_le_bytes());
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut res, RT_GROUP_ICON, 1, 0x1030, &group);
    res
}

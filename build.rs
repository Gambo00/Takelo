//! Puts icon, version and manifest into the program. Writes the resource file directly, so no extra tool is needed.

use std::path::Path;

fn entry(out: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    for v in [0xFFFF, kind, 0xFFFF, name] {
        out.extend(v.to_le_bytes());
    }
    out.extend(0u32.to_le_bytes());
    out.extend(0x1030u16.to_le_bytes());
    out.extend(0x0409u16.to_le_bytes());
    out.extend([0; 8]);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// One block of the version information, with everything inside it.
fn block(name: &str, text: bool, value: &[u8], inside: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0u8; 6];
    b.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    b.resize(b.len().next_multiple_of(4), 0);
    b.extend(value);
    for i in inside {
        b.resize(b.len().next_multiple_of(4), 0);
        b.extend(i);
    }
    let units = if text { value.len() / 2 } else { value.len() };
    let len = b.len() as u16;
    b[..2].copy_from_slice(&len.to_le_bytes());
    b[2..4].copy_from_slice(&(units as u16).to_le_bytes());
    b[4..6].copy_from_slice(&(text as u16).to_le_bytes());
    b
}

fn version_info() -> Vec<u8> {
    let version = env!("CARGO_PKG_VERSION");
    let n: Vec<u32> = version.split('.').map(|v| v.parse().unwrap()).collect();
    let (high, low) = (n[0] << 16 | n[1], n[2] << 16);
    let fixed: Vec<u8> = [0xFEEF04BD, 0x10000, high, low, high, low, 0x3F, 0, 0x40004, 1, 0, 0, 0].into_iter().flat_map(u32::to_le_bytes).collect();
    let line = |k: &str, v: &str| block(k, true, &v.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect::<Vec<_>>(), &[]);
    let texts = [("FileDescription", "Takelo"), ("ProductName", "Takelo"), ("FileVersion", version), ("ProductVersion", version), ("OriginalFilename", "Takelo.exe"), ("LegalCopyright", "MIT License")];
    let table = block("040904B0", true, &[], &texts.map(|(k, v)| line(k, v)));
    let strings = block("StringFileInfo", true, &[], &[table]);
    let language = block("VarFileInfo", true, &[], &[block("Translation", false, &0x04B0_0409u32.to_le_bytes(), &[])]);
    block("VS_VERSION_INFO", false, &fixed, &[strings, language])
}

fn main() {
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=build.rs");
    let mut res = Vec::new();
    res.extend(0u32.to_le_bytes());
    res.extend(32u32.to_le_bytes());
    for v in [0xFFFFu16, 0, 0xFFFF, 0] {
        res.extend(v.to_le_bytes());
    }
    res.extend([0; 16]);
    if let Ok(ico) = std::fs::read("assets/takelo.ico") {
        let count = ico[4] as usize;
        let mut group = ico[..6].to_vec();
        for i in 0..count {
            let e = &ico[6 + i * 16..][..16];
            let part = |at: usize| u32::from_le_bytes(e[at..at + 4].try_into().unwrap()) as usize;
            entry(&mut res, 3, i as u16 + 1, &ico[part(12)..part(12) + part(8)]);
            group.extend(&e[..12]);
            group.extend((i as u16 + 1).to_le_bytes());
        }
        entry(&mut res, 14, 1, &group);
    }
    entry(&mut res, 16, 1, &version_info());
    entry(&mut res, 24, 1, &std::fs::read("assets/takelo.manifest").unwrap());
    let file = Path::new(&std::env::var("OUT_DIR").unwrap()).join("takelo.res");
    std::fs::write(&file, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", file.display());
    println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
}

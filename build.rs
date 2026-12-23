// Build script: generates the app icon (.ico) procedurally and embeds it,
// together with the application manifest, as Windows resources.
use std::io::Write;
use std::path::PathBuf;

include!("src/icon_gen.rs");

/// Encodes BMP-style ICO images (32-bit BGRA + empty AND mask).
fn make_ico(sizes: &[u32]) -> Vec<u8> {
    let mut images: Vec<Vec<u8>> = Vec::new();
    for &sz in sizes {
        let rgba = icon_rgba(sz, false);
        let mut img = Vec::new();
        // BITMAPINFOHEADER (height doubled: XOR + AND masks)
        img.extend_from_slice(&40u32.to_le_bytes());
        img.extend_from_slice(&(sz as i32).to_le_bytes());
        img.extend_from_slice(&((sz * 2) as i32).to_le_bytes());
        img.extend_from_slice(&1u16.to_le_bytes());
        img.extend_from_slice(&32u16.to_le_bytes());
        img.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        let and_row = ((sz + 31) / 32) * 4;
        img.extend_from_slice(&(sz * sz * 4 + and_row * sz).to_le_bytes());
        img.extend_from_slice(&[0u8; 16]);
        for y in (0..sz).rev() {
            for x in 0..sz {
                let o = ((y * sz + x) * 4) as usize;
                img.extend_from_slice(&[rgba[o + 2], rgba[o + 1], rgba[o], rgba[o + 3]]);
            }
        }
        img.extend(std::iter::repeat(0u8).take((and_row * sz) as usize));
        images.push(img);
    }
    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0]);
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (i, &sz) in sizes.iter().enumerate() {
        let dim = if sz >= 256 { 0u8 } else { sz as u8 };
        ico.extend_from_slice(&[dim, dim, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(images[i].len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += images[i].len() as u32;
    }
    for img in images {
        ico.extend_from_slice(&img);
    }
    ico
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon_gen.rs");
    println!("cargo:rerun-if-changed=assets/replaylet.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico_path = out.join("replaylet.ico");
    std::fs::write(&ico_path, make_ico(&[16, 20, 24, 32, 40, 48, 64, 256])).expect("write ico");

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("assets")
        .join("replaylet.manifest");
    let esc = |p: &PathBuf| p.display().to_string().replace('\\', "/");
    let rc_path = out.join("replaylet.rc");
    let mut rc = std::fs::File::create(&rc_path).expect("write rc");
    writeln!(rc, "1 ICON \"{}\"", esc(&ico_path)).unwrap();
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let (major, minor, patch) = (var("CARGO_PKG_VERSION_MAJOR"), var("CARGO_PKG_VERSION_MINOR"), var("CARGO_PKG_VERSION_PATCH"));
    let version = var("CARGO_PKG_VERSION");
    writeln!(
        rc,
        r#"1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "FileDescription", "Replaylet"
            VALUE "ProductName", "Replaylet"
            VALUE "FileVersion", "{version}"
            VALUE "ProductVersion", "{version}"
            VALUE "OriginalFilename", "replaylet.exe"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END"#
    )
    .unwrap();
    // MSVC: embed our manifest (PerMonitorV2 DPI, UTF-8, comctl v6).
    // MinGW already links its own default manifest; a second one conflicts,
    // and winit sets DPI awareness at runtime anyway.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        writeln!(rc, "1 24 \"{}\"", esc(&manifest)).unwrap();
    }
    drop(rc);

    // A missing resource compiler only costs the exe icon/manifest, not the build.
    if let Err(e) = embed_resource::compile(&rc_path, embed_resource::NONE).manifest_optional() {
        println!("cargo:warning=could not embed icon/manifest resources: {e}");
    }
}

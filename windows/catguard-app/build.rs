//! Embeds the icon, manifest and version. The version, build number and update key
//! are read from the macOS Info.plist, so the two platforms cannot disagree.

use image::codecs::ico::{IcoEncoder, IcoFrame};
use image::imageops::{self, FilterType};
use image::{ExtendedColorType, RgbaImage};
use std::error::Error;
use std::fs::{self, File};
use std::path::Path;

const INFO_PLIST: &str = "../../Config/CatGuard-Info.plist";
const BRAND_ICON: &str = "../../Resources/Brand/CatGuard-AppIcon-1024.png";
const ICON_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

fn main() -> Result<(), Box<dyn Error>> {
    for input in [INFO_PLIST, BRAND_ICON, "app.manifest", "build.rs"] {
        println!("cargo:rerun-if-changed={input}");
    }
    let plist = fs::read_to_string(INFO_PLIST)?;
    let version = plist_string(&plist, "CFBundleShortVersionString")?;
    let build = plist_string(&plist, "CFBundleVersion")?;
    println!("cargo:rustc-env=CATGUARD_VERSION={version}");
    println!("cargo:rustc-env=CATGUARD_BUILD={build}");
    for (variable, key) in [
        ("CATGUARD_PUBLISHER_KEY", "SUPublicEDKey"),
        ("CATGUARD_COPYRIGHT", "NSHumanReadableCopyright"),
    ] {
        println!("cargo:rustc-env={variable}={}", plist_string(&plist, key)?);
    }

    let output = std::env::var("OUT_DIR")?;
    let icon = Path::new(&output).join("CatGuard.ico");
    write_icons(&icon, &Path::new(&output).join("CatGuard.png"))?;

    let numbers = version
        .split('.')
        .chain([build])
        .map(str::parse::<u16>)
        .collect::<Result<Vec<_>, _>>()?;
    let [major, minor, patch, build] = numbers[..] else {
        return Err(format!("unsupported version {version}").into());
    };
    let packed = [major, minor, patch, build]
        .into_iter()
        .fold(0_u64, |packed, part| packed << 16 | u64::from(part));

    winresource::WindowsResource::new()
        .set_icon(icon.to_str().ok_or("the output path is not UTF-8")?)
        .set_manifest_file("app.manifest")
        .set_version_info(winresource::VersionInfo::FILEVERSION, packed)
        .set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed)
        .set("FileVersion", version)
        .set("ProductVersion", version)
        .set("ProductName", "CatGuard")
        .set("FileDescription", "CatGuard")
        .set(
            "LegalCopyright",
            plist_string(&plist, "NSHumanReadableCopyright")?,
        )
        .compile()?;
    Ok(())
}

fn plist_string<'a>(plist: &'a str, key: &str) -> Result<&'a str, String> {
    plist
        .split_once(&format!("<key>{key}</key>"))
        .and_then(|(_, rest)| rest.trim_start().strip_prefix("<string>"))
        .and_then(|rest| rest.split_once("</string>"))
        .map(|(value, _)| value)
        .ok_or_else(|| format!("{INFO_PLIST} has no string {key}"))
}

/// macOS icons have a wide transparent margin that makes them look tiny on Windows,
/// so it is cropped away first.
fn write_icons(ico: &Path, png: &Path) -> Result<(), Box<dyn Error>> {
    let artwork = image::open(BRAND_ICON)?.into_rgba8();
    let cropped = crop_margin(&artwork);
    let mut frames = Vec::new();
    for size in ICON_SIZES {
        let scaled = imageops::resize(&cropped, size, size, FilterType::Lanczos3);
        if size == 256 {
            scaled.save(png)?;
        }
        frames.push(IcoFrame::as_png(
            &scaled,
            size,
            size,
            ExtendedColorType::Rgba8,
        )?);
    }
    IcoEncoder::new(File::create(ico)?).encode_images(&frames)?;
    Ok(())
}

/// Removes the same margin from every side, which keeps the artwork centered.
fn crop_margin(image: &RgbaImage) -> RgbaImage {
    const VISIBLE_ALPHA: u8 = 128;
    let (width, height) = image.dimensions();
    let margin = image
        .enumerate_pixels()
        .filter(|(_, _, pixel)| pixel.0[3] >= VISIBLE_ALPHA)
        .map(|(x, y, _)| x.min(y).min(width - 1 - x).min(height - 1 - y))
        .min()
        .unwrap_or(0);
    imageops::crop_imm(
        image,
        margin,
        margin,
        width - 2 * margin,
        height - 2 * margin,
    )
    .to_image()
}

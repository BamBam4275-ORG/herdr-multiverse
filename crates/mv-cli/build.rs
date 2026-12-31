//! Give both programs their name, version and application manifest on Windows.
//!
//! The linker of MSVC takes a compiled resource file as it is, so this writes one
//! and needs neither the resource compiler nor another crate. On every other
//! system, and for the GNU tools, which want another format, it does nothing.
//!
//! The manifest only says `longPathAware`: Windows then takes paths of more than
//! 260 characters from these programs, if the PC allows long paths at all.
//!
//! Microsoft: [resource files](https://learn.microsoft.com/en-us/windows/win32/menurc/resource-file-formats),
//! [VS_VERSIONINFO](https://learn.microsoft.com/en-us/windows/win32/menurc/vs-versioninfo),
//! [longPathAware](https://learn.microsoft.com/en-us/windows/win32/sbscs/application-manifests#longpathaware).

use std::{env, fs, path::Path};

/// Each program of `Cargo.toml`, and what Windows shows as its description.
const PROGRAMS: [(&str, &str); 2] = [
    ("multiverse", "Multiverse"),
    ("multiverse-quiet", "Multiverse timer without a window"),
];

const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;
/// U.S. English, and UTF-16 as the character set of the version texts.
const LANGUAGE: u16 = 0x0409;
const UNICODE: u16 = 1200;

/// `wType` of a part of the version: whether its value is text.
const BINARY: u16 = 0;
const TEXT: u16 = 1;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let var = |name: &str| env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "windows" || var("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    let version = var("CARGO_PKG_VERSION");
    let numbers =
        ["MAJOR", "MINOR", "PATCH"].map(|part| number(&var(&format!("CARGO_PKG_VERSION_{part}"))));
    for (name, description) in PROGRAMS {
        let mut file = resource(0, 0, 0, &[]);
        let info = version_info(name, description, &version, numbers);
        file.extend(resource(RT_VERSION, 1, LANGUAGE, &info));
        let manifest = manifest(name, numbers);
        file.extend(resource(RT_MANIFEST, 1, LANGUAGE, manifest.as_bytes()));
        let path = Path::new(&var("OUT_DIR")).join(format!("{name}.res"));
        fs::write(&path, file).expect("write the resource file");
        println!("cargo:rustc-link-arg-bin={name}={}", path.display());
    }
}

fn number(text: &str) -> u16 {
    text.parse()
        .expect("each part of the version fits in 16 bits")
}

/// One entry of a resource file. A file starts with an empty one of type 0.
fn resource(kind: u16, id: u16, language: u16, data: &[u8]) -> Vec<u8> {
    let mut entry = Vec::new();
    let size = u32::try_from(data.len()).expect("a small resource");
    put32(&mut entry, &[size, 32]);
    // 0xffff says that a number follows and not a name.
    put16(&mut entry, &[0xffff, kind, 0xffff, id]);
    put32(&mut entry, &[0]);
    put16(&mut entry, &[0, language]);
    put32(&mut entry, &[0, 0]);
    entry.extend(data);
    pad(&mut entry);
    entry
}

fn version_info(name: &str, description: &str, version: &str, numbers: [u16; 3]) -> Vec<u8> {
    let [major, minor, patch] = numbers.map(u32::from);
    let (high, low) = ((major << 16) | minor, patch << 16);
    let mut fixed = Vec::new();
    // Signature, version of this structure, version of the file and of the
    // product, no flags, for Windows NT, a program, no subtype, no date.
    put32(
        &mut fixed,
        &[0xfeef_04bd, 0x0001_0000, high, low, high, low],
    );
    put32(&mut fixed, &[0x3f, 0, 0x0004_0004, 1, 0, 0, 0]);

    let file = format!("{name}.exe");
    let texts = [
        ("FileDescription", description),
        ("FileVersion", version),
        ("InternalName", name),
        ("OriginalFilename", file.as_str()),
        ("ProductName", "Multiverse"),
        ("ProductVersion", version),
    ]
    .map(|(key, text)| {
        let text = wide(text);
        let units = text.len() / 2;
        part(key, TEXT, &text, units, &[])
    });
    let table = part(
        &format!("{LANGUAGE:04X}{UNICODE:04X}"),
        TEXT,
        &[],
        0,
        &texts,
    );
    let mut translation = Vec::new();
    put16(&mut translation, &[LANGUAGE, UNICODE]);
    let translation = part("Translation", BINARY, &translation, translation.len(), &[]);
    let children = [
        part("StringFileInfo", TEXT, &[], 0, &[table]),
        part("VarFileInfo", TEXT, &[], 0, &[translation]),
    ];
    part("VS_VERSION_INFO", BINARY, &fixed, fixed.len(), &children)
}

/// One part of the version: its lengths, its type, its key, its value and the
/// parts in it, each of the last two on a multiple of four bytes. `length` is that
/// of the value: UTF-16 units of a text, bytes of anything else.
fn part(key: &str, kind: u16, value: &[u8], length: usize, children: &[Vec<u8>]) -> Vec<u8> {
    let short = |length: usize| u16::try_from(length).expect("a small version resource");
    let mut bytes = Vec::new();
    put16(&mut bytes, &[0, short(length), kind]);
    bytes.extend(wide(key));
    for piece in std::iter::once(value).chain(children.iter().map(Vec::as_slice)) {
        if !piece.is_empty() {
            pad(&mut bytes);
            bytes.extend(piece);
        }
    }
    let whole = short(bytes.len());
    bytes[..2].copy_from_slice(&whole.to_le_bytes());
    bytes
}

fn manifest(name: &str, [major, minor, patch]: [u16; 3]) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="{name}" version="{major}.{minor}.{patch}.0"/>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#
    )
}

/// `text` in UTF-16 with a NUL at its end.
fn wide(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn put16(bytes: &mut Vec<u8>, values: &[u16]) {
    bytes.extend(values.iter().flat_map(|value| value.to_le_bytes()));
}

fn put32(bytes: &mut Vec<u8>, values: &[u32]) {
    bytes.extend(values.iter().flat_map(|value| value.to_le_bytes()));
}

/// Fill up to a multiple of four bytes.
fn pad(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

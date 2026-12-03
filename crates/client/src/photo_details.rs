//! Photo details (Settings → Privacy): photos can carry where and when they were
//! taken and which phone took them. Unless the person chose to keep them, they are
//! removed on this device before a file is encrypted and uploaded, or offered live,
//! from JPEG, PNG and WebP files, whatever their name. They keep only their
//! orientation, so they still show upright. HEIC and HEIF can't be cleaned here: phones turn them into
//! JPEG when picked (`ios::picker`, Android's `MainActivity.copyPicked`), and any
//! other is refused, like a photo that can't be read (`Unremovable`).

use std::{
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use image::metadata::Orientation;

/// The person chose "Keep" (see `audio::Settings::keep_photo_details`).
static KEEP: AtomicBool = AtomicBool::new(false);

/// Tests that change `KEEP`, or rely on it being off, take this: the whole test
/// process shares it.
#[cfg(test)]
pub static KEEP_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Follow the setting; called when settings load or change.
pub fn keep(on: bool) {
    KEEP.store(on, Ordering::Relaxed);
}

/// The largest photo whose details are removed; bigger ones aren't sent, so no
/// more than this is read into memory (live files may be 2 GiB).
const MAX_PHOTO: u64 = 100 * 1024 * 1024;
/// Bytes read to tell what a file is. An `ftyp` box longer than this can't be
/// checked, so it is refused.
const PROBE: usize = 64 * 1024;

/// A photo whose details couldn't be removed, by file name; it isn't sent.
#[derive(Debug)]
pub struct Unremovable(pub String);

impl std::fmt::Display for Unremovable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&t!("files.photo_details_failed", name = self.0))
    }
}

impl std::error::Error for Unremovable {}

/// A file about to be uploaded, without its photo details unless they are kept.
/// Anything that isn't a photo goes as it is.
pub fn prepare(bytes: Vec<u8>, name: &str) -> Result<Vec<u8>, Unremovable> {
    if KEEP.load(Ordering::Relaxed) {
        return Ok(bytes);
    }
    sanitize(bytes, name)
}

fn sanitize(bytes: Vec<u8>, name: &str) -> Result<Vec<u8>, Unremovable> {
    let start = &bytes[..bytes.len().min(PROBE)];
    match kind(start, bytes.len() as u64) {
        Some(Kind::Other) => Ok(bytes),
        kind => clean(kind, &bytes).ok_or_else(|| refused(name)),
    }
}

/// A photo of this kind without its details; `None` when that can't be done.
fn clean(kind: Option<Kind>, bytes: &[u8]) -> Option<Vec<u8>> {
    match kind? {
        Kind::Jpeg => strip_jpeg(bytes),
        Kind::Png => strip_png(bytes),
        Kind::Webp => strip_webp(bytes),
        Kind::Heif | Kind::Raw | Kind::Other => None,
    }
}

fn refused(name: &str) -> Unremovable {
    tracing::warn!("a photo's details couldn't be removed; not sending it");
    Unremovable(name.to_owned())
}

/// The file to offer live, in a temporary folder of its own (`files::TempCopy`)
/// under the same name.
pub struct LiveCopy {
    pub path: PathBuf,
    /// Removes the copy once dropped; `None` when the original goes.
    pub copy: Option<crate::files::TempCopy>,
}

/// The file to offer live. Unless details are kept, it goes as a snapshot, taken
/// now, so what is checked is exactly what is sent, whatever later happens at the
/// original path; a photo's snapshot is without its details. The error is the
/// message to show. Blocking: call off the serve loop.
pub fn live_copy(path: PathBuf, name: &str) -> Result<LiveCopy, String> {
    if KEEP.load(Ordering::Relaxed) {
        return Ok(LiveCopy { path, copy: None });
    }
    stripped_copy(&path, name)
}

fn stripped_copy(path: &Path, name: &str) -> Result<LiveCopy, String> {
    let failed = |error: std::io::Error| {
        tracing::warn!(%error, "copying a live file failed");
        t!("files.open_failed", name = name).to_owned()
    };
    // One handle for checking, reading and copying, so the copy is what was checked.
    let mut file = fs::File::open(path).map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() {
        return Err(failed(std::io::ErrorKind::InvalidInput.into()));
    }
    let size = meta.len();
    if size > rusttalk_core::messages::MAX_LIVE_FILE_SIZE {
        return Err(t!("home.live_file_too_big").to_owned());
    }
    let probe = size.min(PROBE as u64);
    let mut bytes = Vec::new();
    (&mut file)
        .take(probe)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    if bytes.len() as u64 != probe {
        return Err(failed(std::io::ErrorKind::UnexpectedEof.into()));
    }
    let own = path
        .file_name()
        .map(|own| own.to_string_lossy().into_owned());
    let own = own.as_deref().unwrap_or("file");
    let kind = kind(&bytes, size);
    let snapshot = match kind {
        // Streamed on from the same handle, never all in memory.
        Some(Kind::Other) => crate::files::keep_writing(own, |copy| {
            std::io::Write::write_all(copy, &bytes)?;
            let copied = std::io::copy(&mut (&mut file).take(size - probe), copy)?;
            if copied != size - probe {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            Ok(())
        })
        .map_err(failed)?,
        Some(Kind::Jpeg | Kind::Png | Kind::Webp) => {
            // Refused before reading more than the probe.
            if size > MAX_PHOTO {
                return Err(refused(name).to_string());
            }
            file.take(size - probe)
                .read_to_end(&mut bytes)
                .map_err(failed)?;
            if bytes.len() as u64 != size {
                return Err(failed(std::io::ErrorKind::UnexpectedEof.into()));
            }
            let stripped = clean(kind, &bytes).ok_or_else(|| refused(name).to_string())?;
            drop(bytes);
            crate::files::keep_bytes(own, &stripped).map_err(failed)?
        }
        Some(Kind::Heif | Kind::Raw) | None => return Err(refused(name).to_string()),
    };
    Ok(LiveCopy {
        copy: Some(crate::files::TempCopy(snapshot.clone())),
        path: snapshot,
    })
}

/// Phones: whether a picked file is (or may be) HEIC or HEIF, to turn into JPEG.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub fn may_be_heif(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let size = file.metadata().map_or(0, |meta| meta.len());
    let mut start = Vec::new();
    if file.take(PROBE as u64).read_to_end(&mut start).is_err() {
        return false;
    }
    matches!(kind(&start, size), Some(Kind::Heif) | None)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Jpeg,
    Png,
    Webp,
    Heif,
    /// TIFF, the camera RAW files built on it (DNG, CR2, NEF, ARW, …) and CR3:
    /// refused.
    Raw,
    Other,
}

/// What a file of `size` bytes is, from its first bytes (all of them, up to
/// `PROBE`). `None` when it starts like HEIF but its `ftyp` can't be read whole.
fn kind(start: &[u8], size: u64) -> Option<Kind> {
    if start.starts_with(&[0xFF, 0xD8]) {
        return Some(Kind::Jpeg);
    }
    if start.starts_with(PNG) {
        return Some(Kind::Png);
    }
    if start.starts_with(b"RIFF") && start.get(8..12) == Some(b"WEBP") {
        return Some(Kind::Webp);
    }
    // Classic and big TIFF, either byte order.
    if [b"II*\0", b"MM\0*", b"II+\0", b"MM\0+"]
        .iter()
        .any(|magic| start.starts_with(*magic))
    {
        return Some(Kind::Raw);
    }
    if start.get(4..8) != Some(b"ftyp") {
        return Some(Kind::Other);
    }
    let size = match number(start, 0)? {
        // To the end of the file.
        0 => size.min(PROBE as u64 + 1),
        // A 64-bit size follows the type.
        1 => u64::from_be_bytes(start.get(8..16)?.try_into().ok()?),
        size => size,
    };
    let header = if number(start, 0)? == 1 { 16 } else { 8 };
    let end = usize::try_from(size)
        .ok()
        .filter(|&end| end >= header + 8)?;
    let body = start.get(header..end)?;
    // The main brand, the minor version, then compatible brands.
    let (brands, _) = body.as_chunks::<4>();
    let named = || brands.iter().take(1).chain(brands.iter().skip(2));
    Some(if named().any(|brand| HEIF_BRANDS.contains(&brand)) {
        Kind::Heif
    } else if named().any(|brand| brand == CR3_BRAND) {
        Kind::Raw
    } else {
        Kind::Other
    })
}

const HEIF_BRANDS: [&[u8; 4]; 13] = [
    b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs", b"mif1", b"mif2",
    b"msf1", b"avif", b"avis",
];

/// Canon's CR3 RAW, which is boxes too.
const CR3_BRAND: &[u8; 4] = b"crx ";

/// The big-endian 32-bit number at `at`.
fn number(data: &[u8], at: usize) -> Option<u64> {
    let field = data.get(at..at.checked_add(4)?)?;
    Some(u64::from(u32::from_be_bytes(field.try_into().ok()?)))
}

/// A JPEG with only its first picture, colour profile and orientation: EXIF
/// (location, time, camera), XMP, IPTC, comments, thumbnails and anything after the
/// picture (a motion photo's video, an HDR gain map or a stereo pair, with the MPF
/// index pointing at them) are left out. `None` when it can't be read, or is cut
/// short.
fn strip_jpeg(data: &[u8]) -> Option<Vec<u8>> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..2]);
    let (mut exif_orientation, mut xmp_orientation) = (None, None);
    let mut at = 2;
    loop {
        // Markers may be padded with extra 0xFF bytes.
        while data.get(at) == Some(&0xFF) && data.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        if *data.get(at)? != 0xFF {
            return None;
        }
        let marker = *data.get(at + 1)?;
        match marker {
            // End of the picture: drop whatever follows.
            0xD9 => {
                out.extend_from_slice(&[0xFF, 0xD9]);
                break;
            }
            0x01 | 0xD0..=0xD7 => {
                out.extend_from_slice(&data[at..at + 2]);
                at += 2;
                continue;
            }
            _ => {}
        }
        let length = usize::from(u16::from_be_bytes([*data.get(at + 2)?, *data.get(at + 3)?]));
        if length < 2 {
            return None;
        }
        let end = at + 2 + length;
        let segment = data.get(at..end)?;
        let body = &segment[4..];
        match marker {
            // JFIF without its thumbnail; JFXX (thumbnails only) and others go.
            0xE0 => {
                if body.len() >= 14 && body.starts_with(b"JFIF\0") {
                    out.extend_from_slice(&[0xFF, 0xE0, 0, 16]);
                    out.extend_from_slice(&body[..12]);
                    out.extend_from_slice(&[0, 0]);
                }
            }
            0xE1 => {
                if let Some(tiff) = body.strip_prefix(b"Exif\0\0") {
                    exif_orientation = exif_orientation.or(Orientation::from_exif_chunk(tiff));
                } else if body.starts_with(b"http://ns.adobe.com/xap/1.0/\0") {
                    xmp_orientation = xmp_orientation.or(orientation_in_xmp(body));
                }
            }
            // The colour profile, and Adobe's colour transform, needed to show some
            // JPEGs right.
            0xE2 if body.starts_with(b"ICC_PROFILE\0") => out.extend_from_slice(segment),
            0xEE if body.starts_with(b"Adobe") => out.extend_from_slice(segment),
            // Other app data (XMP, IPTC, MPF, makers' own) and comments.
            0xE2..=0xEF | 0xFE => {}
            _ => out.extend_from_slice(segment),
        }
        at = end;
        if marker == 0xDA {
            // The picture's data, up to the next marker.
            let start = at;
            while at + 1 < data.len()
                && !(data[at] == 0xFF && !matches!(data[at + 1], 0x00 | 0xD0..=0xD7 | 0xFF))
            {
                at += 1;
            }
            if at + 1 >= data.len() {
                // Cut short before the end of the picture.
                return None;
            }
            out.extend_from_slice(&data[start..at]);
        }
    }
    if let Some(orientation) = exif_orientation.or(xmp_orientation)
        && orientation != Orientation::NoTransforms
    {
        // Right after SOI, or after JFIF, which comes first.
        let place = if out.get(2..4) == Some(&[0xFF, 0xE0]) {
            20
        } else {
            2
        };
        out.splice(place..place, orientation_exif(orientation.to_exif()));
    }
    Some(out)
}

/// The TIFF namespace, which XMP's orientation is in.
const TIFF_NAMESPACE: &[u8] = b"http://ns.adobe.com/tiff/1.0/";

/// The orientation in an XMP packet, as attribute or element, wherever the
/// whitespace around it falls: `Orientation` under whichever prefix the packet
/// binds to the TIFF namespace (usually `tiff`).
fn orientation_in_xmp(xmp: &[u8]) -> Option<Orientation> {
    let mut prefixes = tiff_prefixes(xmp);
    // A packet cut from a larger one may use `tiff` without declaring it.
    let declared = b"xmlns:tiff";
    if !xmp.windows(declared.len()).any(|window| window == declared) {
        prefixes.push(b"tiff".to_vec());
    }
    (prefixes.iter()).find_map(|prefix| {
        let tag = [&prefix[..], b":Orientation"].concat();
        orientation_named(xmp, &tag)
    })
}

/// The prefixes `xmlns:prefix="…"` binds to the TIFF namespace.
fn tiff_prefixes(xmp: &[u8]) -> Vec<Vec<u8>> {
    let declaration = b"xmlns:";
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = (xmp[from..].windows(declaration.len())).position(|w| w == declaration) {
        from += at + declaration.len();
        let rest = &xmp[from..];
        let length = rest
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            .count();
        let (prefix, rest) = rest.split_at(length);
        let Some((b'=', rest)) = rest.trim_ascii_start().split_first() else {
            continue;
        };
        let Some((&quote @ (b'"' | b'\''), rest)) = rest.trim_ascii_start().split_first() else {
            continue;
        };
        let value = rest.split(|&byte| byte == quote).next().unwrap_or_default();
        if length > 0 && value == TIFF_NAMESPACE {
            found.push(prefix.to_vec());
        }
    }
    found
}

/// The orientation value of the attribute or element named `tag`.
fn orientation_named(xmp: &[u8], tag: &[u8]) -> Option<Orientation> {
    let mut from = 0;
    while let Some(found) = (xmp[from..].windows(tag.len())).position(|window| window == tag) {
        let at = from + found;
        from = at + tag.len();
        // A name of its own: not `</tiff:Orientation>` or part of a longer one.
        if at > 0 && !matches!(xmp[at - 1], b'<' | b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        let rest = xmp[from..].trim_ascii_start();
        let value = match rest.split_first() {
            Some((b'=', rest)) => match rest.trim_ascii_start().split_first() {
                Some((b'"' | b'\'', value)) => value,
                _ => continue,
            },
            Some((b'>', value)) => value,
            _ => continue,
        };
        let value = value.trim_ascii_start();
        let digits = value
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 1
            && let Some(orientation) = Orientation::from_exif(value[0] - b'0')
        {
            return Some(orientation);
        }
    }
    None
}

/// An EXIF segment holding only the orientation.
fn orientation_exif(value: u8) -> Vec<u8> {
    [
        &[0xFF, 0xE1, 0, 34][..],
        b"Exif\0\0",
        &orientation_tiff(value),
    ]
    .concat()
}

/// EXIF's TIFF data holding only the orientation: a big-endian header and one
/// entry, Orientation (0x0112), SHORT, 1; no next IFD.
fn orientation_tiff(value: u8) -> Vec<u8> {
    let mut tiff = b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0".to_vec();
    tiff.extend_from_slice(&[value, 0, 0, 0, 0, 0, 0]);
    tiff
}

/// The orientation in an EXIF chunk, with or without JPEG's `Exif\0\0` before it.
fn exif_orientation(exif: &[u8]) -> Option<Orientation> {
    Orientation::from_exif_chunk(exif.strip_prefix(b"Exif\0\0").unwrap_or(exif))
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The PNG chunks kept: the picture, its colours and animation. Everything else
/// (EXIF, text and XMP, time, C2PA, signatures, makers' own) goes.
const PNG_KEPT: [&[u8; 4]; 19] = [
    b"IHDR", b"PLTE", b"IDAT", b"IEND", b"tRNS", b"cHRM", b"gAMA", b"iCCP", b"sBIT", b"sRGB",
    b"cICP", b"mDCV", b"cLLI", b"bKGD", b"hIST", b"pHYs", b"sPLT", b"acTL", b"fcTL",
];

/// A PNG with only the picture's own chunks (`PNG_KEPT`, and `fdAT`) and its
/// orientation, copied as they are, CRCs included, up to `IEND`. `None` when it
/// can't be read, is cut short or doesn't start with `IHDR`.
fn strip_png(data: &[u8]) -> Option<Vec<u8>> {
    if !data.starts_with(PNG) || data.get(PNG.len() + 4..PNG.len() + 8) != Some(b"IHDR") {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(PNG);
    let (mut orientation, mut exif_at) = (None, None);
    let mut at = PNG.len();
    loop {
        let length = usize::try_from(number(data, at)?).ok()?;
        let end = at.checked_add(12)?.checked_add(length)?;
        let chunk = data.get(at..end)?;
        let kind = &chunk[4..8];
        match kind {
            b"eXIf" => {
                orientation = orientation.or(exif_orientation(&chunk[8..8 + length]));
                exif_at.get_or_insert(out.len());
            }
            kind if kind == b"fdAT" || PNG_KEPT.iter().any(|kept| kind == *kept) => {
                out.extend_from_slice(chunk);
            }
            _ => {}
        }
        at = end;
        if kind == b"IEND" {
            break;
        }
    }
    if let (Some(orientation), Some(exif_at)) = (orientation, exif_at)
        && orientation != Orientation::NoTransforms
    {
        let tiff = orientation_tiff(orientation.to_exif());
        let typed = [&b"eXIf"[..], &tiff].concat();
        let chunk = [
            &(tiff.len() as u32).to_be_bytes()[..],
            &typed,
            &crc32(&typed).to_be_bytes(),
        ]
        .concat();
        out.splice(exif_at..exif_at, chunk);
    }
    Some(out)
}

/// PNG's CRC-32, over a chunk's type and data.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// A WebP chunk: its type, contents and the whole of it, padding included.
type WebpChunk = ([u8; 4], std::ops::Range<usize>, std::ops::Range<usize>);

/// The chunks in `data[at..end]`; `None` when one runs past the end.
fn webp_chunks(data: &[u8], mut at: usize, end: usize) -> Option<Vec<WebpChunk>> {
    let mut chunks = Vec::new();
    while at < end {
        let fourcc: [u8; 4] = data.get(at..at + 4)?.try_into().ok()?;
        let length = u32::from_le_bytes(data.get(at + 4..at + 8)?.try_into().ok()?);
        let length = usize::try_from(length).ok()?;
        // Chunks are padded to an even length.
        let next = (at.checked_add(8)?)
            .checked_add(length)?
            .checked_add(length & 1)?;
        if next > end {
            return None;
        }
        chunks.push((fourcc, at + 8..at + 8 + length, at..next));
        at = next;
    }
    Some(chunks)
}

/// A WebP with only the picture's own chunks and its orientation, its sizes and
/// the extended header's flags to match: EXIF, XMP and anything else go, also from
/// inside animation frames, as does anything after the RIFF data. `None` when it
/// can't be read, is cut short, has two extended headers or no picture.
fn strip_webp(data: &[u8]) -> Option<Vec<u8>> {
    const EXIF_FLAG: u8 = 0x08;
    const XMP_FLAG: u8 = 0x04;
    const PICTURE: [&[u8; 4]; 2] = [b"VP8 ", b"VP8L"];
    if !data.starts_with(b"RIFF") || data.get(8..12) != Some(b"WEBP") {
        return None;
    }
    let size = u32::from_le_bytes(data.get(4..8)?.try_into().ok()?);
    let end = 8usize.checked_add(usize::try_from(size).ok()?)?;
    if end <= 12 || end > data.len() {
        return None;
    }
    let mut out = data[..12].to_vec();
    let (mut orientation, mut flags, mut picture) = (None, None, false);
    for (fourcc, contents, whole) in webp_chunks(data, 12, end)? {
        match &fourcc {
            b"EXIF" => orientation = orientation.or(exif_orientation(&data[contents])),
            b"VP8X" => {
                if flags.is_some() || contents.len() != 10 {
                    return None;
                }
                flags = Some(out.len() + 8);
                out.extend_from_slice(&data[whole]);
            }
            b"ANMF" => {
                // A frame: a 16-byte header, then the frame's own chunks.
                let header = contents
                    .start
                    .checked_add(16)
                    .filter(|&h| h <= contents.end)?;
                let mut frame = data[contents.start..header].to_vec();
                let mut framed = false;
                for (fourcc, _, whole) in webp_chunks(data, header, contents.end)? {
                    if fourcc == *b"ALPH" || PICTURE.contains(&&fourcc) {
                        framed |= fourcc != *b"ALPH";
                        frame.extend_from_slice(&data[whole]);
                    }
                }
                // A frame with no picture of its own isn't one this can vouch for.
                if !framed {
                    return None;
                }
                picture = true;
                out.extend_from_slice(b"ANMF");
                out.extend_from_slice(&u32::try_from(frame.len()).ok()?.to_le_bytes());
                out.extend_from_slice(&frame);
            }
            fourcc if PICTURE.contains(&fourcc) => {
                picture = true;
                out.extend_from_slice(&data[whole]);
            }
            b"ICCP" | b"ANIM" | b"ALPH" => out.extend_from_slice(&data[whole]),
            _ => {}
        }
    }
    if !picture {
        return None;
    }
    if let Some(flags) = flags {
        out[flags] &= !(EXIF_FLAG | XMP_FLAG);
        // EXIF goes after the picture; only the extended format can hold it.
        if let Some(orientation) = orientation
            && orientation != Orientation::NoTransforms
        {
            let tiff = orientation_tiff(orientation.to_exif());
            out.extend_from_slice(b"EXIF");
            out.extend_from_slice(&(tiff.len() as u32).to_le_bytes());
            out.extend_from_slice(&tiff);
            out[flags] |= EXIF_FLAG;
        }
    }
    let size = u32::try_from(out.len() - 8).ok()?;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageDecoder as _, ImageEncoder as _};

    /// Bytes that stand for a GPS position in the test photos.
    const PLACE: &[u8] = b"52N-4E-somewhere";

    /// Little-endian EXIF with an orientation, a GPS IFD holding `PLACE`, and the
    /// camera's make.
    fn exif(orientation: u16) -> Vec<u8> {
        let mut tiff = b"II*\0\x08\0\0\0".to_vec();
        // IFD0 at 8: three entries.
        tiff.extend_from_slice(&3u16.to_le_bytes());
        // Make (0x010F), ASCII, 8 bytes at 50.
        tiff.extend_from_slice(&[0x0F, 0x01, 2, 0, 8, 0, 0, 0, 50, 0, 0, 0]);
        // Orientation (0x0112), SHORT, 1.
        tiff.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0]);
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&[0, 0]);
        // GPS IFD pointer (0x8825), LONG, at 58.
        tiff.extend_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 58, 0, 0, 0]);
        tiff.extend_from_slice(&[0; 4]);
        assert_eq!(tiff.len(), 50);
        tiff.extend_from_slice(b"Phone7\0\0");
        // GPS IFD at 58: one entry, GPSLatitude-ish bytes at 76.
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&[2, 0, 7, 0, 16, 0, 0, 0, 76, 0, 0, 0]);
        tiff.extend_from_slice(&[0; 4]);
        tiff.extend_from_slice(PLACE);
        tiff
    }

    /// A small JPEG, with this EXIF orientation if any.
    fn plain(orientation: Option<u16>) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut bytes);
        if let Some(orientation) = orientation {
            encoder.set_exif_metadata(exif(orientation)).unwrap();
        }
        let pixels = image::RgbImage::from_pixel(8, 4, image::Rgb([200, 30, 30]));
        encoder
            .write_image(pixels.as_raw(), 8, 4, image::ExtendedColorType::Rgb8)
            .unwrap();
        bytes
    }

    fn photo(orientation: u16) -> Vec<u8> {
        let mut bytes = plain(Some(orientation));
        // A motion photo's video, or a maker's trailer, after the picture.
        bytes.extend_from_slice(PLACE);
        bytes
    }

    /// `jpeg` with `segments` right after SOI.
    fn with_segments(jpeg: &[u8], segments: &[Vec<u8>]) -> Vec<u8> {
        [&jpeg[..2], &segments.concat(), &jpeg[2..]].concat()
    }

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let length = (body.len() + 2) as u16;
        [&[0xFF, marker][..], &length.to_be_bytes(), body].concat()
    }

    fn contains(bytes: &[u8], part: &[u8]) -> bool {
        bytes.windows(part.len()).any(|window| window == part)
    }

    fn orientation(bytes: &[u8]) -> Orientation {
        let mut decoder =
            image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(bytes)).unwrap();
        decoder.orientation().unwrap()
    }

    #[test]
    fn jpeg_loses_its_location_and_camera_but_stays_upright() {
        let original = photo(6);
        assert!(contains(&original, PLACE) && contains(&original, b"Phone7"));
        let stripped = strip_jpeg(&original).unwrap();
        assert!(!contains(&stripped, PLACE), "the location is gone");
        assert!(!contains(&stripped, b"Phone7"), "the camera is gone");
        assert!(stripped.ends_with(&[0xFF, 0xD9]));
        assert_eq!(orientation(&stripped), Orientation::Rotate90);
        let picture = image::load_from_memory(&stripped).unwrap();
        assert_eq!((picture.width(), picture.height()), (8, 4));
        // Upright already: no EXIF at all.
        let upright = strip_jpeg(&photo(1)).unwrap();
        assert!(!contains(&upright, b"Exif"));
    }

    #[test]
    fn jpeg_thumbnails_go_but_jfif_stays() {
        // JFIF with a 1x1 thumbnail, then a JFXX thumbnail that is a JPEG with EXIF.
        let thumbnail = [&b"JFIF\0\x01\x02\0\0\x01\0\x01\x01\x01"[..], &PLACE[..3]].concat();
        let jfxx = [&b"JFXX\0\x10"[..], &plain(Some(6))].concat();
        let original = with_segments(
            &plain(None),
            &[segment(0xE0, &thumbnail), segment(0xE0, &jfxx)],
        );
        let stripped = strip_jpeg(&original).unwrap();
        assert!(!contains(&stripped, b"JFXX") && !contains(&stripped, b"Phone7"));
        assert!(!contains(&stripped, &PLACE[..3]));
        assert!(stripped[2..].starts_with(&segment(0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0")));
        image::load_from_memory(&stripped).unwrap();
    }

    #[test]
    fn multi_picture_jpegs_keep_only_the_first() {
        // An MPF index and a second picture (gain map or stereo pair) after the first.
        let mpf = segment(0xE2, &[&b"MPF\0"[..], PLACE].concat());
        let original = [with_segments(&plain(Some(6)), &[mpf]), plain(Some(3))].concat();
        let stripped = strip_jpeg(&original).unwrap();
        assert!(!contains(&stripped, b"MPF\0") && !contains(&stripped, PLACE));
        let ends = stripped.windows(2).filter(|w| *w == [0xFF, 0xD9]).count();
        assert_eq!(ends, 1, "one picture");
        assert_eq!(orientation(&stripped), Orientation::Rotate90);
        image::load_from_memory(&stripped).unwrap();
    }

    #[test]
    fn orientation_only_in_xmp_is_kept() {
        let xmp = [
            &b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta tiff:Orientation=\"8\">"[..],
            PLACE,
        ]
        .concat();
        let original = with_segments(&plain(None), &[segment(0xE1, &xmp)]);
        let stripped = strip_jpeg(&original).unwrap();
        assert!(!contains(&stripped, PLACE) && !contains(&stripped, b"xmpmeta"));
        assert_eq!(orientation(&stripped), Orientation::Rotate270);
        let element = b"<tiff:Orientation>6</tiff:Orientation>";
        assert_eq!(orientation_in_xmp(element), Some(Orientation::Rotate90));
    }

    #[test]
    fn xmp_orientation_follows_the_tiff_namespace() {
        let other =
            b"<rdf:Description xmlns:t = 'http://ns.adobe.com/tiff/1.0/' t:Orientation='6'/>";
        assert_eq!(orientation_in_xmp(other), Some(Orientation::Rotate90));
        // `tiff` bound to something else isn't TIFF's orientation.
        let elsewhere = b"<x xmlns:tiff=\"urn:other\" tiff:Orientation=\"6\"/>";
        assert_eq!(orientation_in_xmp(elsewhere), None);
    }

    /// A PNG with EXIF (orientation, GPS and camera), XMP in iTXt, a text note and
    /// a time, then something after IEND.
    fn tagged_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut bytes);
        encoder.set_exif_metadata(exif(6)).unwrap();
        let pixels = image::RgbImage::from_pixel(8, 4, image::Rgb([200, 30, 30]));
        encoder
            .write_image(pixels.as_raw(), 8, 4, image::ExtendedColorType::Rgb8)
            .unwrap();
        let chunk = |kind: &[u8], data: &[u8]| {
            let typed = [kind, data].concat();
            [
                &(data.len() as u32).to_be_bytes()[..],
                &typed,
                &crc32(&typed).to_be_bytes(),
            ]
            .concat()
        };
        let extra = [
            chunk(b"tEXt", &[&b"Comment\0"[..], PLACE].concat()),
            chunk(
                b"iTXt",
                &[&b"XML:com.adobe.xmp\0\0\0\0\0<x:xmpmeta>"[..], PLACE].concat(),
            ),
            chunk(b"tIME", &[7, 234, 12, 1, 9, 30, 0]),
        ]
        .concat();
        // Right after IHDR (8 + 25 bytes).
        let mut png = [&bytes[..33], &extra, &bytes[33..]].concat();
        png.extend_from_slice(PLACE);
        png
    }

    #[test]
    fn png_loses_its_details_but_stays_upright() {
        let original = tagged_png();
        assert!(contains(&original, PLACE) && contains(&original, b"Phone7"));
        let stripped = strip(original).unwrap();
        assert!(!contains(&stripped, PLACE) && !contains(&stripped, b"Phone7"));
        assert!(!contains(&stripped, b"tIME") && !contains(&stripped, b"iTXt"));
        let mut decoder =
            image::codecs::png::PngDecoder::new(std::io::Cursor::new(&stripped)).unwrap();
        assert_eq!(decoder.orientation().unwrap(), Orientation::Rotate90);
        // The CRCs, old and new, check out.
        let picture = image::load_from_memory(&stripped).unwrap();
        assert_eq!((picture.width(), picture.height()), (8, 4));
    }

    /// A WebP with EXIF (orientation, GPS and camera) and XMP.
    fn tagged_webp() -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut bytes);
        encoder.set_exif_metadata(exif(6)).unwrap();
        let pixels = image::RgbImage::from_pixel(8, 4, image::Rgb([200, 30, 30]));
        encoder
            .write_image(pixels.as_raw(), 8, 4, image::ExtendedColorType::Rgb8)
            .unwrap();
        assert_eq!(&bytes[12..16], b"VP8X");
        let xmp = [&b"<x:xmpmeta>"[..], PLACE].concat();
        bytes.extend_from_slice(b"XMP ");
        bytes.extend_from_slice(&(xmp.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&xmp);
        if xmp.len() % 2 == 1 {
            bytes.push(0);
        }
        bytes[20] |= 0x04;
        let size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        bytes
    }

    #[test]
    fn webp_loses_its_details_but_stays_upright() {
        let original = tagged_webp();
        assert!(contains(&original, PLACE) && contains(&original, b"Phone7"));
        let stripped = strip(original).unwrap();
        assert!(!contains(&stripped, PLACE) && !contains(&stripped, b"Phone7"));
        assert_eq!(stripped[20] & 0x04, 0, "no XMP flag");
        assert_eq!(stripped[20] & 0x08, 0x08, "the orientation's EXIF");
        let size = u32::from_le_bytes(stripped[4..8].try_into().unwrap()) as usize;
        assert_eq!(size + 8, stripped.len());
        let mut decoder =
            image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&stripped)).unwrap();
        assert_eq!(decoder.orientation().unwrap(), Orientation::Rotate90);
        let picture = image::load_from_memory(&stripped).unwrap();
        assert_eq!((picture.width(), picture.height()), (8, 4));
    }

    /// A PNG chunk, with its CRC.
    fn png_chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
        let typed = [kind, data].concat();
        [
            &(data.len() as u32).to_be_bytes()[..],
            &typed,
            &crc32(&typed).to_be_bytes(),
        ]
        .concat()
    }

    #[test]
    fn png_keeps_only_the_pictures_own_chunks() {
        let png = tagged_png();
        // C2PA, a maker's EXIF, a signature and Apple's IDAT index, after IHDR.
        let extra = [
            png_chunk(b"caBX", PLACE),
            png_chunk(b"zxIf", PLACE),
            png_chunk(b"dSIG", PLACE),
            png_chunk(b"iDOT", &[0; 28]),
        ]
        .concat();
        let original = [&png[..33], &extra, &png[33..]].concat();
        let stripped = strip(original).unwrap();
        for kind in [b"caBX", b"zxIf", b"dSIG", b"iDOT"] {
            assert!(!contains(&stripped, kind));
        }
        assert!(!contains(&stripped, PLACE));
        image::load_from_memory(&stripped).unwrap();
        // Without IHDR first, it isn't a PNG this can clean.
        let headless = [&png[..8], &png_chunk(b"tEXt", PLACE), &png[8..]].concat();
        assert_eq!(strip(headless), None);
    }

    /// A RIFF chunk, padded.
    fn riff_chunk(fourcc: &[u8], data: &[u8]) -> Vec<u8> {
        let mut chunk = [fourcc, &(data.len() as u32).to_le_bytes(), data].concat();
        if data.len() % 2 == 1 {
            chunk.push(0);
        }
        chunk
    }

    /// `webp` with `chunks` added at its end, its RIFF size fixed.
    fn with_chunks(webp: &[u8], chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = [webp, &chunks.concat()].concat();
        let size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        bytes
    }

    #[test]
    fn webp_keeps_only_the_pictures_own_chunks() {
        let original = with_chunks(
            &tagged_webp(),
            &[
                riff_chunk(
                    b"LIST",
                    &[&b"INFO"[..], &riff_chunk(b"IART", PLACE)].concat(),
                ),
                riff_chunk(b"exif", PLACE),
                riff_chunk(b"JUMB", PLACE),
            ],
        );
        let stripped = strip(original).unwrap();
        assert!(!contains(&stripped, PLACE));
        for fourcc in [b"LIST", b"exif", b"JUMB"] {
            assert!(!contains(&stripped, fourcc));
        }
        image::load_from_memory(&stripped).unwrap();
    }

    #[test]
    fn broken_webps_are_refused() {
        // A RIFF size of 4 or less: nothing after the header.
        for size in 0u32..=4 {
            let tiny = [&b"RIFF"[..], &size.to_le_bytes(), b"WEBP"].concat();
            assert_eq!(strip(tiny), None);
        }
        // Two extended headers, or no picture at all.
        let webp = tagged_webp();
        let vp8x = webp[12..30].to_vec();
        assert_eq!(&vp8x[..4], b"VP8X");
        assert_eq!(strip(with_chunks(&webp, std::slice::from_ref(&vp8x))), None);
        let header_only = with_chunks(&webp[..12], &[vp8x.clone(), riff_chunk(b"ICCP", b"icc!")]);
        assert_eq!(strip(header_only), None);
        // An extended header of another size than 10 bytes.
        let picture = webp[30..].to_vec();
        for size in [9, 11, 12] {
            let header = riff_chunk(b"VP8X", &vec![0; size]);
            assert_eq!(
                strip(with_chunks(&webp[..12], &[header, picture.clone()])),
                None
            );
        }
        assert!(strip(with_chunks(&webp[..12], &[vp8x.clone(), picture.clone()])).is_some());
        // An animation frame without a picture of its own.
        let frame = riff_chunk(
            b"ANMF",
            &[&[0u8; 16][..], &riff_chunk(b"ALPH", b"ab")].concat(),
        );
        let animation = with_chunks(
            &webp[..12],
            // A picture elsewhere doesn't make up for it.
            &[vp8x, riff_chunk(b"ANIM", &[0; 6]), frame, picture],
        );
        assert_eq!(strip(animation), None);
    }

    #[test]
    fn tiff_and_raw_files_are_refused() {
        for magic in [&b"II*\0"[..], b"MM\0*", b"II+\0", b"MM\0+"] {
            let raw = [magic, b"\x08\0\0\0", PLACE].concat();
            assert_eq!(kind(&raw, raw.len() as u64), Some(Kind::Raw));
            assert_eq!(strip(raw), None);
        }
        let cr3 = ftyp(&[b"crx ", b"isom"]);
        assert_eq!(kind(&cr3, cr3.len() as u64), Some(Kind::Raw));
        assert_eq!(strip(cr3.clone()), None);
        // Not HEIF: phones don't turn it into JPEG.
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("IMG_4.CR3");
        std::fs::write(&path, &cr3).unwrap();
        assert!(!may_be_heif(&path));
        std::fs::write(&path, ftyp(&[b"heic"])).unwrap();
        assert!(may_be_heif(&path));
    }

    #[test]
    fn broken_pngs_and_webps_never_panic() {
        for original in [tagged_png(), tagged_webp()] {
            for end in 0..original.len() {
                let _ = strip(original[..end].to_vec());
            }
            for at in 0..original.len() {
                for value in [0x00, 0x01, 0x7F, 0xFF] {
                    let mut bytes = original.clone();
                    bytes[at] = value;
                    let _ = strip(bytes);
                }
            }
        }
    }

    #[test]
    fn indented_xmp_orientation_is_found() {
        let attribute = b"<rdf:Description\n      tiff:Orientation\n        =\n   '6'\n/>";
        assert_eq!(orientation_in_xmp(attribute), Some(Orientation::Rotate90));
        let element = b"<rdf:Description>\n  <tiff:Orientation>\n    3\n  </tiff:Orientation>";
        assert_eq!(orientation_in_xmp(element), Some(Orientation::Rotate180));
        // Not a value of its own, or not a valid one.
        for xmp in [
            &b"<x:tiff:Orientation=\"6\">"[..],
            b"tiff:OrientationX=\"6\"",
            b"tiff:Orientation=\"16\"",
            b"tiff:Orientation=\"9\"",
            b"</tiff:Orientation>6",
        ] {
            assert_eq!(orientation_in_xmp(xmp), None);
        }
    }

    /// `sanitize` without the name.
    fn strip(bytes: Vec<u8>) -> Option<Vec<u8>> {
        sanitize(bytes, "photo").ok()
    }

    #[test]
    fn only_photos_change_and_broken_ones_are_refused() {
        assert!(!contains(&strip(photo(6)).unwrap(), PLACE));
        assert_eq!(strip(b"hello".to_vec()).unwrap(), b"hello");
        let gif = b"GIF89a52N-4E-somewhere".to_vec();
        assert_eq!(strip(gif.clone()).unwrap(), gif);
        // A PNG or WebP that can't be read isn't sent either.
        assert_eq!(strip(b"\x89PNG\r\n\x1a\n52N-4E-somewhere".to_vec()), None);
        assert_eq!(strip(b"RIFF\xFF\0\0\0WEBPVP8X".to_vec()), None);
        // A segment running past the end, or a bad length.
        let original = photo(6);
        assert_eq!(strip(original[..30].to_vec()), None);
        assert_eq!(strip(b"\xFF\xD8\xFF\xE1\0\x01".to_vec()), None);
        assert_eq!(strip(b"\xFF\xD8garbage".to_vec()), None);
    }

    #[test]
    fn a_jpeg_cut_short_is_refused() {
        let original = plain(Some(6));
        let end = original.len() - 2;
        assert_eq!(&original[end..], [0xFF, 0xD9]);
        // In the middle of the picture's data, and just before its end.
        assert_eq!(strip(original[..end - 10].to_vec()), None);
        assert_eq!(strip(original[..end].to_vec()), None);
        assert!(strip(original).is_some());
    }

    #[test]
    fn broken_jpegs_never_panic() {
        let original = with_segments(
            &photo(6),
            &[segment(0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0")],
        );
        for end in 0..original.len() {
            let _ = strip(original[..end].to_vec());
        }
        for at in 0..original.len() {
            for value in [0x00, 0x01, 0xD9, 0xDA, 0xE0, 0xFF] {
                let mut bytes = original.clone();
                bytes[at] = value;
                let _ = strip(bytes);
            }
        }
    }

    /// An `ftyp` box with these brands, then something after it.
    fn ftyp(brands: &[&[u8; 4]]) -> Vec<u8> {
        let body: Vec<u8> = brands
            .iter()
            .take(1)
            .flat_map(|brand| brand.to_vec())
            .chain([0; 4])
            .chain(brands.iter().skip(1).flat_map(|brand| brand.to_vec()))
            .collect();
        [
            &(body.len() as u32 + 8).to_be_bytes()[..],
            b"ftyp",
            &body,
            b"\0\0\0\x10mdat52N-4E",
        ]
        .concat()
    }

    #[test]
    fn heic_and_heif_are_refused_videos_are_not() {
        for file in [
            ftyp(&[b"heic", b"mif1"]),
            // Known only by a compatible brand.
            ftyp(&[b"isom", b"mif1"]),
            ftyp(&[b"avif"]),
        ] {
            assert_eq!(kind(&file, file.len() as u64), Some(Kind::Heif));
            assert_eq!(strip(file), None);
        }
        let video = ftyp(&[b"isom", b"mp41"]);
        assert_eq!(strip(video.clone()), Some(video));
    }

    #[test]
    fn ftyp_with_a_64_bit_size_is_read() {
        let body = b"mp41\0\0\0\0isomheic";
        let size = (16 + body.len()) as u64;
        let file = [&1u32.to_be_bytes()[..], b"ftyp", &size.to_be_bytes(), body].concat();
        assert_eq!(kind(&file, file.len() as u64), Some(Kind::Heif));
        assert_eq!(strip(file), None);
    }

    #[test]
    fn an_ftyp_that_cant_be_read_whole_is_refused() {
        // Longer than the file, longer than what is read, or too short to hold brands.
        let long = [
            &(1u32 << 20).to_be_bytes()[..],
            b"ftyp",
            b"isom\0\0\0\0isom",
        ]
        .concat();
        let short = [&10u32.to_be_bytes()[..], b"ftypis"].concat();
        let huge = [&1u32.to_be_bytes()[..], b"ftyp", &u64::MAX.to_be_bytes()].concat();
        let cut = [&1u32.to_be_bytes()[..], b"ftyp\0\0"].concat();
        for file in [long, short, huge, cut] {
            assert_eq!(kind(&file, file.len() as u64), None);
            assert_eq!(strip(file), None);
        }
        // Size 0 runs to the end of a file bigger than what is read.
        let to_end = [&0u32.to_be_bytes()[..], b"ftypisom\0\0\0\0isom"].concat();
        assert_eq!(kind(&to_end, 1 << 30), None);
        assert_eq!(kind(&to_end, to_end.len() as u64), Some(Kind::Other));
    }

    #[test]
    fn a_live_photo_goes_as_a_stripped_copy() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("IMG_1.jpg");
        std::fs::write(&path, photo(6)).unwrap();
        let live = stripped_copy(&path, "IMG_1.jpg").unwrap();
        let copy = live.path.clone();
        assert_ne!(copy, path);
        assert_eq!(copy.file_name(), path.file_name());
        assert!(!contains(&std::fs::read(&copy).unwrap(), PLACE));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(copy.parent().unwrap()), 0o700);
            assert_eq!(mode(&copy), 0o600);
        }
        // Dropping the offer's copy removes it.
        drop(live);
        assert!(!copy.parent().unwrap().exists());
        // Not a photo: a snapshot as it is, so a photo put at the path later
        // isn't what goes.
        let notes = data.path().join("notes.txt");
        std::fs::write(&notes, b"plain notes, 32 bytes long......").unwrap();
        let live = stripped_copy(&notes, "notes.txt").unwrap();
        assert!(live.path != notes && live.copy.is_some());
        let tagged = photo(6);
        std::fs::write(&notes, &tagged).unwrap();
        assert_eq!(
            std::fs::read(&live.path).unwrap(),
            b"plain notes, 32 bytes long......"
        );
        drop(live);
        // PNG and WebP go without their details too.
        let png_path = data.path().join("shot.png");
        std::fs::write(&png_path, tagged_png()).unwrap();
        let live = stripped_copy(&png_path, "shot.png").unwrap();
        assert!(!contains(&std::fs::read(&live.path).unwrap(), PLACE));
        let webp_path = data.path().join("shot.webp");
        std::fs::write(&webp_path, tagged_webp()).unwrap();
        let live = stripped_copy(&webp_path, "shot.webp").unwrap();
        assert!(!contains(&std::fs::read(&live.path).unwrap(), PLACE));
        // A broken photo, HEIC and a missing file aren't offered, and leave nothing.
        let unremovable = |name: &str| Unremovable(name.into()).to_string();
        let broken = data.path().join("broken.jpg");
        std::fs::write(&broken, b"\xFF\xD8\xFF\xE1\0\x01").unwrap();
        let refused = stripped_copy(&broken, "broken.jpg").err();
        assert_eq!(refused, Some(unremovable("broken.jpg")));
        let heic = data.path().join("IMG_2.HEIC");
        std::fs::write(&heic, ftyp(&[b"heic"])).unwrap();
        assert_eq!(
            stripped_copy(&heic, "IMG_2.HEIC").err(),
            Some(unremovable("IMG_2.HEIC"))
        );
        let raw = data.path().join("IMG_3.DNG");
        std::fs::write(&raw, [&b"II*\0\x08\0\0\0"[..], PLACE].concat()).unwrap();
        assert_eq!(
            stripped_copy(&raw, "IMG_3.DNG").err(),
            Some(unremovable("IMG_3.DNG"))
        );
        // A file that can't be read, or a folder, is a plain file problem.
        let open_failed = |name: &str| t!("files.open_failed", name = name).to_owned();
        let gone = stripped_copy(&data.path().join("gone.jpg"), "gone.jpg").err();
        assert_eq!(gone, Some(open_failed("gone.jpg")));
        assert_eq!(
            stripped_copy(data.path(), "folder").err(),
            Some(open_failed("folder"))
        );
        let leftovers = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            // The originals' own folder aside.
            .filter(|entry| entry.path() != data.path())
            .filter(|entry| {
                std::fs::read_dir(entry.path()).is_ok_and(|mut files| {
                    files.any(|file| {
                        file.is_ok_and(|file| {
                            ["broken.jpg", "IMG_2.HEIC", "IMG_3.DNG"]
                                .contains(&file.file_name().to_string_lossy().as_ref())
                        })
                    })
                })
            })
            .count();
        assert_eq!(leftovers, 0, "nothing is copied before it is checked");
    }

    #[test]
    fn live_files_too_big_are_refused_before_copying() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("huge.bin");
        let file = std::fs::File::create(&path).unwrap();
        // Sparse: nothing is written.
        file.set_len(rusttalk_core::messages::MAX_LIVE_FILE_SIZE + 1)
            .unwrap();
        let refused = stripped_copy(&path, "huge.bin").err();
        assert_eq!(refused.as_deref(), Some(t!("home.live_file_too_big")));
    }

    #[test]
    fn photos_too_big_to_clean_are_refused_unread() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("huge.jpg");
        let file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut &file, &photo(6)).unwrap();
        // Sparse: nothing past the photo is written.
        file.set_len(MAX_PHOTO + 1).unwrap();
        assert!(stripped_copy(&path, "huge.jpg").is_err());
    }
}

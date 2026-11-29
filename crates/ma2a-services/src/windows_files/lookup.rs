use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::{OsStrExt as _, OsStringExt as _},
    path::Path,
};

use super::{find_first_entry, verbatim_wide};

const fn is_windows_invalid_byte(byte: u8) -> bool {
    byte < 0x20
        || matches!(
            byte,
            b'<' | b'>' | b':' | b'"' | b'/' | b'\\' | b'|' | b'?' | b'*'
        )
}

fn utf16_folded<I: IntoIterator<Item = u16>>(
    units: I,
) -> impl Iterator<Item = Result<char, std::char::DecodeUtf16Error>> {
    char::decode_utf16(units).flat_map(|res| {
        let (first, rest) = match res {
            Ok(ch) => {
                let mut upper = ch.to_uppercase();
                (upper.next().map(Ok), Some(upper))
            }
            Err(surrogate) => (Some(Err(surrogate)), None),
        };
        first.into_iter().chain(rest.into_iter().flatten().map(Ok))
    })
}

fn eq_ignore_windows_case(left: &[u16], right: &[u16]) -> bool {
    utf16_folded(left.iter().copied()).eq(utf16_folded(right.iter().copied()))
}

/// Returns whether two Windows file names match under Unicode case folding.
pub fn eq_ignore_case(left: &OsStr, right: &OsStr) -> bool {
    utf16_folded(left.encode_wide()).eq(utf16_folded(right.encode_wide()))
}

fn utf16_cstr(units: &[u16]) -> &[u16] {
    let len = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    units.get(..len).unwrap_or_default()
}

/// Returns the stored directory entry name matching `name` in `directory` (resolving an 8.3
/// short alias or case variant to the entry's actual name), or `None` when absent.
///
/// # Errors
/// Returns the operating system's error, or [`io::ErrorKind::InvalidInput`] for an invalid path.
pub fn actual_entry_name(directory: &Path, name: &OsStr) -> io::Result<Option<OsString>> {
    let bytes = name.as_encoded_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file name is empty or contains an interior NUL character",
        ));
    }
    if bytes == b"." || bytes == b".." || bytes.iter().copied().any(is_windows_invalid_byte) {
        return Ok(None);
    }
    let wide = verbatim_wide(&directory.join(name))?;
    let Some(data) = find_first_entry(&wide)? else {
        return Ok(None);
    };
    let long = utf16_cstr(&data.cFileName);
    let short = utf16_cstr(&data.cAlternateFileName);
    let requested = name.encode_wide().collect::<Vec<_>>();
    if !eq_ignore_windows_case(long, &requested)
        && (short.is_empty() || !eq_ignore_windows_case(short, &requested))
    {
        return Ok(None);
    }
    Ok(Some(OsString::from_wide(long)))
}

pub(super) fn is_verbatim_or_device(wide: &[u16]) -> bool {
    [r"\\?\", r"\\.\", r"\??\"].iter().any(|prefix| {
        wide.len() >= prefix.len()
            && wide
                .iter()
                .zip(prefix.bytes())
                .all(|(unit, byte)| *unit == u16::from(byte))
    })
}

pub(super) fn wrap_verbatim(mut full: Vec<u16>) -> Vec<u16> {
    if is_verbatim_or_device(&full) {
        full.push(0);
        return full;
    }
    let unc = [u16::from(b'\\'), u16::from(b'\\')];
    let (prefix, suffix): (&[u8], &[u16]) = if full.starts_with(&unc) {
        (br"\\?\UNC\", full.get(2..).unwrap_or_default())
    } else {
        (br"\\?\", &full)
    };
    let mut verbatim = Vec::with_capacity(prefix.len() + suffix.len() + 1);
    verbatim.extend(prefix.iter().copied().map(u16::from));
    verbatim.extend_from_slice(suffix);
    verbatim.push(0);
    verbatim
}

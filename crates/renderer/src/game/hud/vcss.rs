//! Compiled Panorama stylesheets (`.vcss_c`): a Source 2 resource whose DATA block holds the
//! plain CSS source.

use super::{HudError, usize_at};

/// Appends CSS to a compiled stylesheet. The resource's blocks are re-laid out (16-byte
/// aligned); the DATA block's CRC is kept as it covers the original source, not the CSS text.
pub fn append_css(name: &'static str, resource: &[u8], css: &str) -> Result<Vec<u8>, HudError> {
    let bad = |what| HudError::Stylesheet(name, what);
    let table = 8 + usize_at(resource, 8).ok_or_else(|| bad("truncated header"))?;
    let count = usize_at(resource, 12).ok_or_else(|| bad("truncated header"))?;
    let mut blocks = Vec::with_capacity(count);
    for i in 0..count {
        let entry = table + i * 12;
        let kind = resource.get(entry..entry + 4).ok_or_else(|| bad("truncated block table"))?;
        let offset = entry + 4 + usize_at(resource, entry + 4).ok_or_else(|| bad("truncated block table"))?;
        let size = usize_at(resource, entry + 8).ok_or_else(|| bad("truncated block table"))?;
        let payload = resource.get(offset..offset + size).ok_or_else(|| bad("block out of range"))?;
        let mut payload = payload.to_vec();
        if kind == b"DATA" {
            payload.extend_from_slice(b"\n");
            payload.extend_from_slice(css.as_bytes());
        }
        blocks.push((kind, payload));
    }
    let mut out = resource.get(..table + count * 12).ok_or_else(|| bad("truncated block table"))?.to_vec();
    for (i, (kind, payload)) in blocks.into_iter().enumerate() {
        while out.len() % 16 != 0 {
            out.push(0);
        }
        let entry = table + i * 12;
        let rel = u32::try_from(out.len() - (entry + 4)).map_err(|_| bad("too large"))?;
        let len = u32::try_from(payload.len()).map_err(|_| bad("too large"))?;
        let slot = out.get_mut(entry..entry + 12).ok_or_else(|| bad("truncated block table"))?;
        slot.copy_from_slice(&[kind, &rel.to_le_bytes()[..], &len.to_le_bytes()[..]].concat());
        out.extend_from_slice(&payload);
    }
    let total = u32::try_from(out.len()).map_err(|_| bad("too large"))?;
    if let Some(size) = out.get_mut(..4) {
        size.copy_from_slice(&total.to_le_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal resource: header, two blocks (RED2, DATA).
    fn resource() -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&0u32.to_le_bytes()); // file size (patched below)
        r.extend_from_slice(&[12, 0, 3, 0]);
        r.extend_from_slice(&8u32.to_le_bytes()); // block table at 8 + 8 = 16
        r.extend_from_slice(&2u32.to_le_bytes());
        let red2 = b"meta".to_vec();
        let data = b"\x01\x02\x03\x04\x00\x00#a{x:1;}".to_vec();
        // table: 2 * 12 bytes at 16..40, blocks at 48 and 64
        for (i, (kind, off, len)) in [(b"RED2", 48usize, red2.len()), (b"DATA", 64, data.len())].iter().enumerate() {
            let entry = 16 + i * 12;
            r.extend_from_slice(*kind);
            r.extend_from_slice(&u32::try_from(off - (entry + 4)).unwrap().to_le_bytes());
            r.extend_from_slice(&u32::try_from(*len).unwrap().to_le_bytes());
        }
        r.resize(48, 0);
        r.extend_from_slice(&red2);
        r.resize(64, 0);
        r.extend_from_slice(&data);
        let n = u32::try_from(r.len()).unwrap();
        r[..4].copy_from_slice(&n.to_le_bytes());
        r
    }

    #[test]
    fn appends_css_to_the_data_block() {
        let patched = append_css("test", &resource(), "#b{visibility:collapse;}").unwrap();
        assert_eq!(usize_at(&patched, 0), Some(patched.len()));
        let data_entry = 16 + 12;
        let off = data_entry + 4 + usize_at(&patched, data_entry + 4).unwrap();
        let len = usize_at(&patched, data_entry + 8).unwrap();
        assert_eq!(&patched[off..off + len], b"\x01\x02\x03\x04\x00\x00#a{x:1;}\n#b{visibility:collapse;}");
        assert_eq!(off % 16, 0);
        assert!(append_css("test", &[1, 2, 3], "x").is_err());
    }
}

//! VPK v2 archives: reading files from the game's VPK and writing a single-archive addon VPK.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::{HudError, u16_at, u32_at, usize_at};

const SIGNATURE: u32 = 0x55aa_1234;
const DIR_ARCHIVE: u16 = 0x7fff;

/// Reads files from a VPK (`pak01_dir.vpk` + numbered archives) in one pass over its directory
/// tree. Files that are not in the VPK are missing from the result.
pub fn read_files(dir_vpk: &Path, wanted: &[&str]) -> Result<HashMap<String, Vec<u8>>, HudError> {
    let bad = |what| HudError::Vpk(dir_vpk.to_owned(), what);
    let mut f = std::fs::File::open(dir_vpk)?;
    let mut header = [0u8; 28];
    f.read_exact(&mut header)?;
    if u32_at(&header, 0) != Some(SIGNATURE) {
        return Err(bad("bad signature"));
    }
    let header_len: u64 = if u32_at(&header, 4) == Some(2) { 28 } else { 12 };
    let tree_len = usize_at(&header, 8).ok_or_else(|| bad("bad header"))?;
    let mut tree = vec![0u8; tree_len];
    f.seek(SeekFrom::Start(header_len))?;
    f.read_exact(&mut tree)?;
    let data_start = header_len + u64::try_from(tree_len).unwrap_or(u64::MAX);

    let mut found = HashMap::new();
    let mut pos = 0;
    let cstr = |pos: &mut usize| -> Result<String, HudError> {
        let rest = tree.get(*pos..).ok_or_else(|| bad("truncated tree"))?;
        let end = rest.iter().position(|&b| b == 0).ok_or_else(|| bad("unterminated string"))?;
        let s = String::from_utf8_lossy(rest.get(..end).unwrap_or_default()).into_owned();
        *pos += end + 1;
        Ok(s)
    };
    // extension → directory → name, each list terminated by an empty string
    loop {
        let ext = cstr(&mut pos)?;
        if ext.is_empty() {
            return Ok(found);
        }
        loop {
            let dir = cstr(&mut pos)?;
            if dir.is_empty() {
                break;
            }
            loop {
                let name = cstr(&mut pos)?;
                if name.is_empty() {
                    break;
                }
                let entry = tree.get(pos..pos + 18).ok_or_else(|| bad("truncated entry"))?;
                // crc u32, preload u16, archive u16, offset u32, length u32, terminator u16
                let preload = usize::from(u16_at(entry, 4).ok_or_else(|| bad("truncated entry"))?);
                let archive = u16_at(entry, 6).ok_or_else(|| bad("truncated entry"))?;
                let offset = u64::from(u32_at(entry, 8).ok_or_else(|| bad("truncated entry"))?);
                let length = usize_at(entry, 12).ok_or_else(|| bad("truncated entry"))?;
                let preload_bytes = tree.get(pos + 18..pos + 18 + preload).ok_or_else(|| bad("truncated preload"))?;
                pos += 18 + preload;
                let path = if dir.trim().is_empty() { format!("{name}.{ext}") } else { format!("{dir}/{name}.{ext}") };
                if !wanted.contains(&path.as_str()) {
                    continue;
                }
                let mut content = preload_bytes.to_vec();
                let mut body = vec![0u8; length];
                if archive == DIR_ARCHIVE {
                    f.seek(SeekFrom::Start(data_start + offset))?;
                    f.read_exact(&mut body)?;
                } else {
                    let base = dir_vpk.to_string_lossy();
                    let mut a = std::fs::File::open(format!("{}{archive:03}.vpk", base.trim_end_matches("dir.vpk")))?;
                    a.seek(SeekFrom::Start(offset))?;
                    a.read_exact(&mut body)?;
                }
                content.extend_from_slice(&body);
                found.insert(path, content);
            }
        }
    }
}

/// A single-archive VPK v2 with all data in the directory file.
/// extension → directory → (name, content)
type VpkTree<'a> = BTreeMap<&'a str, BTreeMap<&'a str, Vec<(&'a str, &'a [u8])>>>;

pub fn write(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut by_ext: VpkTree<'_> = BTreeMap::new();
    for (path, content) in files {
        let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
        let (name, ext) = file.rsplit_once('.').unwrap_or((file, ""));
        by_ext.entry(ext).or_default().entry(dir).or_default().push((name, content));
    }
    let mut tree = Vec::new();
    let mut data = Vec::new();
    let cstr = |tree: &mut Vec<u8>, s: &str| {
        tree.extend_from_slice(s.as_bytes());
        tree.push(0);
    };
    for (ext, dirs) in &by_ext {
        cstr(&mut tree, ext);
        for (dir, names) in dirs {
            cstr(&mut tree, dir);
            for (name, content) in names {
                cstr(&mut tree, name);
                tree.extend_from_slice(&crc32fast::hash(content).to_le_bytes());
                tree.extend_from_slice(&0u16.to_le_bytes());
                tree.extend_from_slice(&DIR_ARCHIVE.to_le_bytes());
                tree.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_le_bytes());
                tree.extend_from_slice(&u32::try_from(content.len()).unwrap_or(u32::MAX).to_le_bytes());
                tree.extend_from_slice(&0xffffu16.to_le_bytes());
                data.extend_from_slice(content);
            }
            tree.push(0);
        }
        tree.push(0);
    }
    tree.push(0);
    let mut out = Vec::with_capacity(28 + tree.len() + data.len());
    for v in [SIGNATURE, 2, u32::try_from(tree.len()).unwrap_or(u32::MAX), u32::try_from(data.len()).unwrap_or(u32::MAX), 0, 0, 0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&tree);
    out.extend_from_slice(&data);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vpk_round_trip() {
        let dir = std::env::temp_dir().join(format!("dlr-vpk-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pak01_dir.vpk");
        std::fs::write(&path, write(&[("panorama/styles/hud.vcss_c", b"hello".to_vec()), ("a/b.txt", b"xy".to_vec())])).unwrap();
        let files = read_files(&path, &["panorama/styles/hud.vcss_c", "a/b.txt", "a/c.txt"]).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files["panorama/styles/hud.vcss_c"], b"hello");
        assert_eq!(files["a/b.txt"], b"xy");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

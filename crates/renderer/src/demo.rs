//! Demo download, decompression and metadata cache.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::demo_info::{DemoInfo, DemoInfoError};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

const DEMO_MAGIC: &[u8; 8] = b"PBDEMS2\0";
const ZSTD_MAGIC: &[u8; 4] = &[0x28, 0xb5, 0x2f, 0xfd];
const BZIP2_MAGIC: &[u8; 3] = b"BZh";

#[derive(Debug, thiserror::Error)]
pub enum DemoError {
    #[error("downloading {url} failed")]
    Download { url: String, source: reqwest::Error },
    #[error("demo {0} is neither an http(s) URL nor an existing file")]
    NotFound(String),
    #[error("unknown demo format (magic {0:02x?})")]
    UnknownFormat(Vec<u8>),
    #[error("decompressed file is not a Source 2 demo")]
    NotADemo,
    #[error("parsing the demo failed")]
    Parse(#[from] DemoInfoError),
    #[error("I/O error")]
    Io(#[from] std::io::Error),
    #[error("background task failed")]
    Task(#[from] tokio::task::JoinError),
}

#[derive(Debug)]
pub struct DemoStore {
    dir: PathBuf,
    http: reqwest::Client,
    lock: Mutex<()>,
    last_info: Mutex<Option<(PathBuf, Arc<DemoInfo>)>>,
}

impl DemoStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, http: reqwest::Client::new(), lock: Mutex::new(()), last_info: Mutex::new(None) }
    }

    /// Returns a local, uncompressed `.dem` for a URL or a local path. Downloads and
    /// compressed files are cached by source; plain local demos are used in place.
    pub async fn resolve(&self, source: &str) -> Result<PathBuf, DemoError> {
        let _guard = self.lock.lock().await;
        let remote = source.starts_with("http://") || source.starts_with("https://");
        if !remote {
            let path = Path::new(source);
            if !path.is_file() {
                return Err(DemoError::NotFound(source.to_owned()));
            }
            if read_magic(path)?.starts_with(DEMO_MAGIC) {
                return Ok(tokio::fs::canonicalize(path).await?);
            }
        }
        tokio::fs::create_dir_all(&self.dir).await?;
        let key = cache_key(source);
        let target = self.dir.join(format!("{key}.dem"));
        if tokio::fs::try_exists(&target).await? {
            return Ok(target);
        }
        let tmp = self.dir.join(format!("{key}.dem.tmp"));
        if remote {
            let raw = self.dir.join(format!("{key}.download"));
            tracing::info!("downloading demo {source}");
            self.download(source, &raw).await?;
            let (src, dst) = (raw.clone(), tmp.clone());
            tokio::task::spawn_blocking(move || decompress(&src, &dst)).await??;
            tokio::fs::remove_file(&raw).await?;
        } else {
            let (src, dst) = (PathBuf::from(source), tmp.clone());
            tokio::task::spawn_blocking(move || decompress(&src, &dst)).await??;
        }
        tokio::fs::rename(&tmp, &target).await?;
        Ok(target)
    }

    async fn download(&self, url: &str, to: &Path) -> Result<(), DemoError> {
        let err = |source| DemoError::Download { url: url.to_owned(), source };
        let resp = self.http.get(url).send().await.and_then(reqwest::Response::error_for_status).map_err(err)?;
        let mut file = tokio::fs::File::create(to).await?;
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            file.write_all(&chunk.map_err(err)?).await?;
        }
        file.flush().await?;
        Ok(())
    }

    /// Parses demo metadata: players, tick rate, match clock, kills and position tracks. The
    /// result of the last demo is kept in memory (videos of a batch usually share demos).
    pub async fn info(&self, demo: &Path) -> Result<Arc<DemoInfo>, DemoError> {
        let mut last = self.last_info.lock().await;
        if let Some((path, info)) = last.as_ref()
            && path == demo
        {
            return Ok(Arc::clone(info));
        }
        let path = demo.to_path_buf();
        let info = Arc::new(tokio::task::spawn_blocking(move || crate::demo_info::parse_demo_info(&path)).await??);
        *last = Some((demo.to_path_buf(), Arc::clone(&info)));
        Ok(info)
    }
}

fn cache_key(source: &str) -> String {
    Sha256::digest(source.as_bytes()).iter().take(12).fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn read_magic(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut magic = Vec::with_capacity(8);
    std::fs::File::open(path)?.take(8).read_to_end(&mut magic)?;
    Ok(magic)
}

/// Valve's replay CDN serves `.dem.bz2` files that are actually zstd compressed; accept both and
/// plain demos.
fn decompress(src: &Path, dst: &Path) -> Result<(), DemoError> {
    let magic = read_magic(src)?;
    let input = std::io::BufReader::new(std::fs::File::open(src)?);
    let mut out = std::io::BufWriter::new(std::fs::File::create(dst)?);
    if magic.starts_with(ZSTD_MAGIC) {
        zstd::stream::copy_decode(input, &mut out)?;
    } else if magic.starts_with(BZIP2_MAGIC) {
        std::io::copy(&mut bzip2::read::MultiBzDecoder::new(input), &mut out)?;
    } else if magic.starts_with(DEMO_MAGIC) {
        std::io::copy(&mut { input }, &mut out)?;
    } else {
        return Err(DemoError::UnknownFormat(magic));
    }
    out.flush()?;
    let mut check = [0u8; 8];
    std::fs::File::open(dst)?.read_exact(&mut check)?;
    if &check != DEMO_MAGIC {
        return Err(DemoError::NotADemo);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_is_stable_hex() {
        let k = cache_key("http://replay181.valve.net/1422450/113347457_1793946351.dem.bz2");
        assert_eq!(k.len(), 24);
        assert!(k.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(k, cache_key("http://replay181.valve.net/1422450/113347457_1793946351.dem.bz2"));
    }

    #[test]
    fn decompresses_zstd_and_rejects_garbage() {
        let dir = std::env::temp_dir().join(format!("dlr-demo-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut demo = DEMO_MAGIC.to_vec();
        demo.extend_from_slice(b"payload");
        let src = dir.join("a.zst");
        std::fs::write(&src, zstd::encode_all(&demo[..], 3).unwrap()).unwrap();
        let dst = dir.join("a.dem");
        decompress(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), demo);

        std::fs::write(&src, b"garbage!").unwrap();
        assert!(matches!(decompress(&src, &dst), Err(DemoError::UnknownFormat(_))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

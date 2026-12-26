//! Small helpers shared across modules.

use std::error::Error;
use std::path::Path;
use std::time::Duration;

/// `error: cause: cause …` for log messages.
pub fn error_chain(e: &dyn Error) -> String {
    let mut msg = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        source = s.source();
    }
    msg
}

/// Writes `content` to a temporary file next to `path` and renames it into place, so readers
/// never see a partial file.
pub async fn write_atomic(path: &Path, content: impl AsRef<[u8]>) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    tokio::fs::write(&tmp, content).await?;
    tokio::fs::rename(&tmp, path).await
}

/// Calls `check` every `interval` until it returns `true` (→ `Ok(true)`) or `timeout` passed
/// (→ `Ok(false)`).
pub async fn poll_until<F, Fut, E>(timeout: Duration, interval: Duration, mut check: F) -> Result<bool, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<bool, E>>,
{
    let until = tokio::time::Instant::now() + timeout;
    loop {
        if check().await? {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= until {
            return Ok(false);
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("outer")]
    struct Outer(#[source] std::io::Error);

    #[test]
    fn chains_sources() {
        let e = Outer(std::io::Error::other("inner"));
        assert_eq!(error_chain(&e), "outer: inner");
    }

    #[tokio::test]
    async fn polls_until_true_or_timeout() {
        let mut n = 0;
        let done = poll_until(Duration::from_secs(1), Duration::from_millis(1), || {
            n += 1;
            let ready = n >= 3;
            async move { Ok::<_, std::io::Error>(ready) }
        })
        .await
        .unwrap();
        assert!(done);
        assert_eq!(n, 3);
        let never = poll_until(Duration::from_millis(5), Duration::from_millis(1), || async { Ok::<_, std::io::Error>(false) }).await.unwrap();
        assert!(!never);
    }
}

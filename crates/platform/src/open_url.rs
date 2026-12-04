//! Open a URL in the user's default browser through [`crate::process`].
//!
//! The UI must never spawn browsers itself — it sends a command to the engine, which calls here.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::process::{self, ProcessError, ProcessSpec};

/// How long to wait for the OS URL opener.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors opening a URL in the default browser.
#[derive(Debug, thiserror::Error)]
pub enum OpenUrlError {
    /// The URL was empty or not `http(s)`.
    #[error("refusing to open non-http(s) URL")]
    NotHttp,
    /// The URL contains characters that are unsafe for OS URL launchers.
    #[error("refusing URL with unsafe characters")]
    UnsafeChars,
    /// The opener process could not be started or supervised.
    #[error("{0}")]
    Process(#[from] ProcessError),
    /// The opener exited non-zero or was killed.
    #[error("could not open URL (exit {code:?})")]
    Failed {
        /// Exit code when known.
        code: Option<i32>,
    },
}

/// Open `url` in the default browser. Only `http://` and `https://` are accepted.
pub async fn open_url(url: &str) -> Result<(), OpenUrlError> {
    let url = http_url(url)?;
    let spec = open_spec(url);
    let (outcome, _lines) = process::run_collect(spec, CancellationToken::new()).await?;
    if outcome.success() {
        Ok(())
    } else {
        Err(OpenUrlError::Failed {
            code: outcome.exit_code,
        })
    }
}

/// Accept only `http://` / `https://` URLs (trimmed).
pub fn http_url(url: &str) -> Result<&str, OpenUrlError> {
    let url = url.trim();
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(OpenUrlError::NotHttp);
    }
    if url.chars().any(is_unsafe_url_char) {
        return Err(OpenUrlError::UnsafeChars);
    }
    Ok(url)
}

fn open_spec(url: &str) -> ProcessSpec {
    #[cfg(windows)]
    {
        // Avoid cmd.exe because shell metacharacters in URLs can execute commands.
        ProcessSpec::new("rundll32.exe", OPEN_TIMEOUT).args(["url.dll,FileProtocolHandler", url])
    }
    #[cfg(target_os = "macos")]
    {
        ProcessSpec::new("open", OPEN_TIMEOUT).arg(url)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        ProcessSpec::new("xdg-open", OPEN_TIMEOUT).arg(url)
    }
}

fn is_unsafe_url_char(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(c, '"' | '\'' | '^' | '&' | '|' | '<' | '>' | '%')
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn rejects_non_http_schemes() {
        assert!(matches!(
            http_url("file:///etc/passwd"),
            Err(OpenUrlError::NotHttp)
        ));
        assert!(matches!(
            http_url("javascript:alert(1)"),
            Err(OpenUrlError::NotHttp)
        ));
        assert!(matches!(http_url(""), Err(OpenUrlError::NotHttp)));
        assert_eq!(
            http_url(" https://example.com/x ").unwrap(),
            "https://example.com/x"
        );
    }

    #[test]
    fn rejects_urls_with_unsafe_characters() {
        for url in [
            "https://example.com/a b",
            "https://example.com/a\tb",
            "https://example.com/a\"b",
            "https://example.com/a'b",
            "https://example.com/a^b",
            "https://example.com/a&b",
            "https://example.com/a|b",
            "https://example.com/a<b",
            "https://example.com/a>b",
            "https://example.com/a%b",
            "https://example.com/a\nb",
        ] {
            assert!(
                matches!(http_url(url), Err(OpenUrlError::UnsafeChars)),
                "{url}"
            );
        }
    }
}

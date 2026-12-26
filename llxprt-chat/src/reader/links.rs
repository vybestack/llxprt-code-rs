//! Validation of destinations found in untrusted text. Only a value of
//! [`Link`] can reach the opener.

pub const LINK_CAP: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    #[error("only http and https links can be opened")]
    Scheme,
    #[error("link has no host")]
    NoHost,
    #[error("link carries credentials")]
    Credentials,
    #[error("link contains spaces, controls or non-ASCII characters")]
    Characters,
    #[error("link was altered by secret redaction")]
    Redacted,
    #[error("link host or encoding is misleading")]
    Misleading,
    #[error("link is longer than {LINK_CAP} bytes")]
    TooLong,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Link(std::sync::Arc<str>);

impl Link {
    pub fn parse(url: &str) -> Result<Self, LinkError> {
        if url.len() > LINK_CAP {
            return Err(LinkError::TooLong);
        }
        if !url.bytes().all(|b| b.is_ascii_graphic()) || url.contains('\\') {
            return Err(LinkError::Characters);
        }
        // The worker overwrites a redacted query or fragment with `[r---`;
        // opening what is left would reach a different page.
        if url.contains("[r-") || url.ends_with("[r") || url.contains("[redacted]") {
            return Err(LinkError::Redacted);
        }
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .ok_or(LinkError::Scheme)?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return Err(LinkError::Credentials);
        }
        check_authority(authority)?;
        let lower = url.to_ascii_lowercase();
        if ["%00", "%0a", "%0d", "%1b"]
            .iter()
            .any(|e| lower.contains(e))
        {
            return Err(LinkError::Misleading);
        }
        Ok(Self(url.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn check_authority(authority: &str) -> Result<(), LinkError> {
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']').ok_or(LinkError::NoHost)?,
        None => authority.split_at(authority.find(':').unwrap_or(authority.len())),
    };
    if host.is_empty() {
        return Err(LinkError::NoHost);
    }
    let port_ok = port.is_empty()
        || port
            .strip_prefix(':')
            .is_some_and(|p| p.parse::<u16>().is_ok());
    let host_ok = host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
    // Punycode labels render as lookalike names in browsers.
    let punycode = host.split('.').any(|label| label.starts_with("xn--"));
    if port_ok && host_ok && !punycode {
        Ok(())
    } else {
        Err(LinkError::Misleading)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_web_links() {
        for url in [
            "https://example.test/a?b=c&d=2#e",
            "http://127.0.0.1:8080/",
            "http://[::1]:9/x",
        ] {
            assert!(Link::parse(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn rejects_other_schemes_credentials_and_lookalikes() {
        for (url, want) in [
            ("javascript:alert(1)", LinkError::Scheme),
            ("file:///etc/passwd", LinkError::Scheme),
            ("https://user:pw@example.test/", LinkError::Credentials),
            ("https://ex\u{430}mple.test/", LinkError::Characters),
            ("https://xn--exmple-cua.test/", LinkError::Misleading),
            ("https://%65xample.test/", LinkError::Misleading),
            ("https:///path", LinkError::NoHost),
            ("https://a.test/%1b]8", LinkError::Misleading),
            ("https://a.test/path[r-------", LinkError::Redacted),
            ("https://a.test/path/[redacted]", LinkError::Redacted),
        ] {
            assert_eq!(Link::parse(url), Err(want), "{url}");
        }
    }
}

//! SSRF 対策: サーバー側 fetch 前の URL / 宛先 IP 検証

use std::net::IpAddr;

use crate::{AppError, Result};

const MAX_FETCH_BYTES: usize = 32 * 1024 * 1024; // 32 MiB

pub fn max_fetch_bytes() -> usize {
    MAX_FETCH_BYTES
}

/// Literal hosts bypass reqwest's DNS resolver. Validate them at the URL boundary.
pub fn validate_public_url(raw: &str) -> Result<()> {
    let url = url::Url::parse(raw).map_err(|_| AppError::Validation("Invalid URL".into()))?;
    let valid_host = match url.host() {
        Some(url::Host::Ipv4(ip)) => !is_blocked_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => !is_blocked_ip(ip.into()),
        Some(url::Host::Domain(_)) => true,
        None => false,
    };
    if !valid_host
        || !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(AppError::Validation("Expected a public HTTP(S) URL".into()));
    }
    Ok(())
}

/// Follow only validated GET redirects. Never forward signed POSTs or credentials.
pub(crate) async fn public_get(
    client: &reqwest::Client,
    raw: &str,
    accept: &str,
    budget: std::time::Duration,
) -> Result<reqwest::Response> {
    let mut url = url::Url::parse(raw).map_err(|_| AppError::Validation("Invalid URL".into()))?;
    let deadline = tokio::time::Instant::now() + budget;
    for _ in 0..=10 {
        validate_public_url(url.as_str())?;
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .ok_or_else(|| AppError::Internal("Remote fetch timed out".into()))?;
        let response = client
            .get(url.clone())
            .header("Accept", accept)
            .timeout(remaining)
            .send()
            .await
            .map_err(|err| AppError::Internal(err.without_url().to_string()))?;
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let Some(next) = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
        else {
            return Ok(response);
        };
        url = url
            .join(next)
            .map_err(|_| AppError::Validation("Invalid redirect".into()))?;
    }
    Err(AppError::Validation("Too many redirects".into()))
}

/// Check the same addresses that the connector will use, without blocking Tokio.
pub(crate) struct PublicDns;

impl reqwest::dns::Resolve for PublicDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if addresses.is_empty() || addresses.iter().any(|a| is_blocked_ip(a.ip())) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Non-public DNS destination",
                )
                .into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.octets()[0] >= 240
                || matches!(v4.octets(), [198,18..=19,_,_] | [192,0,0,_])
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.octets()[0] == 0
                // CGNAT 100.64.0.0/10
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast()
                || matches!(v6.segments(), [0x2001,0xdb8,..] | [0x64,0xff9b,..] | [0x2002,..])
                // IPv4-mapped
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| is_blocked_ip(IpAddr::V4(v4)))
                    .unwrap_or(false)
        }
    }
}

/// Content-Length があれば上限チェック。無ければストリーム読みで上限を適用。
pub async fn read_body_limited(response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len as usize > max_bytes
    {
        return Err(AppError::Validation(format!(
            "Remote content too large (max {max_bytes} bytes)"
        )));
    }

    let mut out = Vec::new();
    let mut response = response;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if out.len() + chunk.len() > max_bytes {
                    return Err(AppError::Validation(format!(
                        "Remote content too large (max {max_bytes} bytes)"
                    )));
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                return Err(AppError::Internal(format!("Failed to read response: {e}")));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_url_boundaries() {
        for url in [
            "file:///tmp",
            "http://127.0.0.1",
            "https://[::1]",
            "https://[::ffff:10.0.0.1]",
            "https://user@example.org",
            "http://224.1.1.1",
        ] {
            assert!(validate_public_url(url).is_err());
        }
        assert!(validate_public_url("https://example.org/inbox").is_ok());
    }
    #[tokio::test]
    async fn connector_rejects_loopback_resolution() {
        use reqwest::dns::Resolve;
        assert!(
            PublicDns
                .resolve("localhost".parse().unwrap())
                .await
                .is_err()
        );
    }
}

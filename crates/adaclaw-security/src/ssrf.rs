//! SSRF (Server-Side Request Forgery) protection module.
//!
//! Defends against:
//! - Private / loopback / link-local / metadata / CGNAT / ULA / multicast / NAT64 IPs
//! - IPv4-mapped IPv6 bypasses (`::ffff:127.0.0.1`, `::ffff:169.254.169.254`)
//! - `0.0.0.0/8` bypasses (`0.0.0.1`)
//! - Userinfo `@` authority confusion (`http://safe.com@127.0.0.1/`)
//! - Fail-open DNS errors (now **fail-closed**)
//! - DNS rebinding (via [`resolve_and_verify_host`] for connect-time IP pinning)
//! - Optional egress domain allowlisting

use anyhow::{Result, anyhow, bail};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use url::Url;

/// Returns `true` if `ip` must be blocked by SSRF filtering.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()           // 127.0.0.0/8
        || v4.is_private()     // 10/8, 172.16-31/12, 192.168/16
        || v4.is_link_local()  // 169.254.0.0/16 (cloud metadata)
        || v4.is_unspecified() // 0.0.0.0
        || o[0] == 0           // 0.0.0.0/8 ("this network")
        || v4.is_broadcast()   // 255.255.255.255
        || v4.is_multicast()   // 224.0.0.0/4
        || is_cgnat_v4(v4)     // 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 IETF protocol assignments
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15 benchmarking
        || o[0] >= 240 // 240.0.0.0/4 reserved
}

fn is_blocked_v6(v6: Ipv6Addr) -> bool {
    // Unmap IPv4-mapped IPv6 addresses (e.g. ::ffff:127.0.0.1, ::ffff:169.254.169.254)
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_v4(v4);
    }
    let segs = v6.segments();
    v6.is_loopback()                    // ::1
        || v6.is_unspecified()          // ::
        || v6.is_multicast()            // ff00::/8
        || (segs[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        || (segs[0] & 0xfe00) == 0xfc00 // fc00::/7 Unique Local (private IPv6)
        || (segs[0] == 0x0064 && segs[1] == 0xff9b) // 64:ff9b::/96 NAT64 well-known prefix
}

fn is_cgnat_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

/// Strictly parse an `http://` or `https://` URL using the WHATWG `url` crate.
///
/// Rejects:
/// - Non-HTTP(S) schemes
/// - Embedded userinfo (`username@` or `user:pass@`), preventing authority confusion
/// - Missing host
pub fn parse_and_validate_url(raw: &str) -> Result<(Url, String, u16)> {
    let parsed =
        Url::parse(raw).map_err(|e| anyhow!("SSRF check: invalid URL '{}': {}", raw, e))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => bail!("SSRF check: unsupported URL scheme '{}'", other),
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("SSRF blocked: URLs with embedded userinfo (@) are not allowed");
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("SSRF check: URL '{}' has no host", raw))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();

    if host.is_empty() {
        bail!("SSRF check: URL '{}' has empty host", raw);
    }

    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow!("SSRF check: cannot determine port for '{}'", raw))?;

    Ok((parsed, host, port))
}

/// Check optional egress domain allowlist.
///
/// When `allowlist` is empty, all public domains are permitted. When non-empty,
/// `host` must match an entry exactly or as a subdomain (`*.example.com` or `example.com`).
pub fn check_egress_allowlist(host: &str, allowlist: &[String]) -> Result<()> {
    if allowlist.is_empty() {
        return Ok(());
    }
    let host_lc = host.to_ascii_lowercase();
    for entry in allowlist {
        let pat = entry.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "*" {
            return Ok(());
        }
        if let Some(suffix) = pat.strip_prefix("*.") {
            if host_lc == suffix || host_lc.ends_with(&format!(".{}", suffix)) {
                return Ok(());
            }
        } else if host_lc == pat {
            return Ok(());
        }
    }
    bail!(
        "Egress blocked: host '{}' is not in the configured allowed_egress_domains list",
        host
    );
}

/// Resolve `host:port` and verify **every** returned IP address is public/allowed.
///
/// **Fail-closed**: DNS resolution failure or an empty result set returns `Err`.
/// Returns the verified socket addresses so callers (such as a custom
/// `reqwest::dns::Resolve`) can pin connections to the exact validated IPs,
/// eliminating DNS rebinding TOCTOU attacks.
pub async fn resolve_and_verify_host(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');

    // Fast path: raw IP literal
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            bail!("SSRF blocked: '{}' is a private/internal IP address", ip);
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    // Block well-known localhost aliases even before DNS lookup
    let lc = clean_host.to_ascii_lowercase();
    if lc == "localhost" || lc.ends_with(".localhost") || lc == "metadata.google.internal" {
        bail!(
            "SSRF blocked: '{}' is a forbidden internal hostname",
            clean_host
        );
    }

    let addr_str = format!("{}:{}", clean_host, port);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(&addr_str)
        .await
        .map_err(|e| {
            anyhow!(
                "SSRF check: DNS resolution failed for '{}': {}",
                clean_host,
                e
            )
        })?
        .collect();

    if addrs.is_empty() {
        bail!("SSRF check: DNS returned no addresses for '{}'", clean_host);
    }

    for sock_addr in &addrs {
        let ip = sock_addr.ip();
        if is_blocked_ip(ip) {
            bail!(
                "SSRF blocked: '{}' resolves to private/internal IP {}",
                clean_host,
                ip
            );
        }
    }

    Ok(addrs)
}

/// Verify that `url` is a valid HTTP(S) URL without userinfo and resolves only
/// to public, non-blocked IP addresses (fail-closed).
pub async fn check_ssrf_url(url: &str) -> Result<()> {
    let (_parsed, host, port) = parse_and_validate_url(url)?;
    let _ = resolve_and_verify_host(&host, port).await?;
    Ok(())
}

/// Verify both SSRF rules and an optional egress domain allowlist.
pub async fn check_ssrf_url_with_allowlist(url: &str, allowlist: &[String]) -> Result<()> {
    let (_parsed, host, port) = parse_and_validate_url(url)?;
    check_egress_allowlist(&host, allowlist)?;
    let _ = resolve_and_verify_host(&host, port).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_loopback_private_link_local_cgnat_blocked() {
        for ip in [
            "127.0.0.1",
            "127.255.255.255",
            "::1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "0.0.0.1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "224.0.0.1",
            "ff02::1",
            "64:ff9b::1",
        ] {
            assert!(
                is_blocked_ip(ip.parse().unwrap()),
                "IP must be blocked: {ip}"
            );
        }
    }

    #[test]
    fn test_public_ips_allowed() {
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "2606:2800:21f:cb07:6820:80da:af6b:8b2c",
        ] {
            assert!(
                !is_blocked_ip(ip.parse().unwrap()),
                "Public IP should be allowed: {ip}"
            );
        }
    }

    #[tokio::test]
    async fn test_userinfo_bypass_blocked() {
        let res = check_ssrf_url("http://safe.example.com@127.0.0.1/").await;
        assert!(res.is_err(), "userinfo @ URL must be rejected");
    }

    #[tokio::test]
    async fn test_blocks_private_and_metadata_literals() {
        assert!(check_ssrf_url("http://192.168.1.1/admin").await.is_err());
        assert!(check_ssrf_url("http://127.0.0.1:8080").await.is_err());
        assert!(
            check_ssrf_url("http://169.254.169.254/latest/meta-data/")
                .await
                .is_err()
        );
        assert!(check_ssrf_url("http://[::1]:80/").await.is_err());
        assert!(check_ssrf_url("http://[::ffff:127.0.0.1]/").await.is_err());
        assert!(check_ssrf_url("ftp://files.example.com").await.is_err());
        assert!(check_ssrf_url("http://localhost:8080").await.is_err());
    }

    #[test]
    fn test_egress_allowlist() {
        let allow = vec!["api.github.com".into(), "*.openai.com".into()];
        assert!(check_egress_allowlist("api.github.com", &allow).is_ok());
        assert!(check_egress_allowlist("sub.openai.com", &allow).is_ok());
        assert!(check_egress_allowlist("evil.example", &allow).is_err());
    }
}

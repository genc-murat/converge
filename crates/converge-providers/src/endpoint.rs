//! Endpoint URL parsing shared by config validation (§10 rules 18/19) and the
//! provider clients (§8.1: an endpoint belongs to the config, never to a request).
//!
//! §6.3 keeps the MVP dependency set closed, so this is the workspace's one
//! hand-written parser for `http(s)://authority/prefix`, together with the
//! private-address classification rule 18 needs. Query strings and fragments are
//! not part of the endpoint form §10 defines.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

/// An absolute `http(s)` endpoint, split once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint<'a> {
    /// `host[:port]` as written, for the connection and the `Host` header.
    pub authority: &'a str,
    /// `/prefix` without a trailing slash, or `""`.
    pub prefix: &'a str,
    scheme: &'a str,
    host: &'a str,
    port: u16,
}

impl<'a> Endpoint<'a> {
    /// `Err` carries a rule 19 message: not an absolute, valid `http(s)` URL.
    pub fn parse(raw: &'a str) -> Result<Self, String> {
        if raw
            .chars()
            .any(|ch| ch == '?' || ch == '#' || ch.is_ascii_whitespace() || ch.is_control())
        {
            return Err(format!(
                "endpoint `{raw}` must not contain query strings, fragments, or whitespace"
            ));
        }
        let (scheme, rest) = raw
            .split_once("://")
            .ok_or_else(|| format!("endpoint `{raw}` is not an absolute http(s) URL"))?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(format!(
                "endpoint `{raw}` must use http or https, not `{scheme}`"
            ));
        }
        let (authority, prefix) = match rest.find('/') {
            Some(index) => rest.split_at(index),
            None => (rest, ""),
        };
        // §12.2: the MVP's credentials are a header (`api_key_env`), so a URL carrying
        // userinfo is refused here instead of being masked out of the snapshot later.
        if authority.contains('@') {
            return Err(format!(
                "endpoint `{raw}` carries userinfo; credentials belong in `api_key_env`, not the \
                 URL (§12.2)"
            ));
        }
        let (host, port) =
            split_host_port(authority).map_err(|message| format!("endpoint `{raw}`: {message}"))?;
        if host.is_empty() {
            return Err(format!("endpoint `{raw}` has no host"));
        }
        let port = match port {
            Some(port) => port
                .parse::<u16>()
                .map_err(|_| format!("endpoint `{raw}` has an invalid port `{port}`"))?,
            None if scheme.eq_ignore_ascii_case("https") => 443,
            None => 80,
        };
        Ok(Self {
            authority,
            prefix: prefix.trim_end_matches('/'),
            scheme,
            host,
            port,
        })
    }

    #[must_use]
    pub fn is_http(&self) -> bool {
        self.scheme.eq_ignore_ascii_case("http")
    }

    #[must_use]
    pub fn base_url(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme.to_ascii_lowercase(),
            self.authority,
            self.prefix
        )
    }

    /// §10 rule 18: the host must resolve, and to private addresses only. The check
    /// runs once, when the config is loaded: an MVP run talks to operator-written local
    /// endpoints, so a per-request re-check against DNS rebinding is out of scope (§12.2).
    pub fn ensure_private(&self) -> Result<(), String> {
        if let Ok(ip) = self.host.parse::<IpAddr>() {
            return check_private(ip, self.host);
        }
        let resolved: Vec<SocketAddr> = (self.host, self.port)
            .to_socket_addrs()
            .map_err(|err| format!("endpoint host `{}` does not resolve ({err})", self.host))?
            .collect();
        if resolved.is_empty() {
            return Err(format!(
                "endpoint host `{}` resolved to no address",
                self.host
            ));
        }
        resolved
            .iter()
            .try_for_each(|address| check_private(address.ip(), self.host))
    }
}

/// `host`, `host:port`, `[v6]` or `[v6]:port`.
fn split_host_port(authority: &str) -> Result<(&str, Option<&str>), String> {
    let Some(bracketed) = authority.strip_prefix('[') else {
        return match authority.rsplit_once(':') {
            Some((host, port)) => {
                if host.contains(':') {
                    return Err(format!("invalid host `{host}` in `{authority}`"));
                }
                Ok((host, Some(port)))
            }
            None => Ok((authority, None)),
        };
    };
    let (host, tail) = bracketed
        .split_once(']')
        .ok_or_else(|| format!("unterminated IPv6 host in `{authority}`"))?;
    match tail {
        "" => Ok((host, None)),
        _ => tail
            .strip_prefix(':')
            .map(|port| (host, Some(port)))
            .ok_or_else(|| format!("unexpected `{tail}` after the IPv6 host")),
    }
}

fn check_private(ip: IpAddr, host: &str) -> Result<(), String> {
    if is_private_ip(ip) {
        Ok(())
    } else {
        Err(format!(
            "host `{host}` resolves to the public address {ip}; set allow_public_endpoints = true to allow it"
        ))
    }
}

/// localhost, 10/8, 172.16/12, 192.168/16 (§10 rule 18), plus IPv6 loopback and ULA
/// (`fc00::/7`). Link-local ranges (`169.254.0.0/16` IMDS, `fe80::/10`) are excluded.
fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xfe00) == 0xfc00
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_authority_prefix_and_port() {
        let url = Endpoint::parse("http://192.168.68.55:8000/v1/").unwrap();
        assert_eq!((url.authority, url.prefix), ("192.168.68.55:8000", "/v1"));
        assert_eq!((url.port, url.is_http()), (8000, true));

        let url = Endpoint::parse("https://api.example.com").unwrap();
        assert_eq!((url.prefix, url.port), ("", 443));
        assert!(!url.is_http());

        let url = Endpoint::parse("http://[::1]:11434").unwrap();
        assert_eq!((url.host, url.port), ("::1", 11434));

        assert!(Endpoint::parse("192.168.68.55:8000").is_err());
        assert!(Endpoint::parse("ftp://192.168.68.55").is_err());
        assert!(Endpoint::parse("https://api.example.com/v1?key=secret").is_err());
        assert!(Endpoint::parse("http://127.0.0.1:8000/v1#frag").is_err());
        assert!(Endpoint::parse("http://127.0.0.1:8000:9000/v1").is_err());
        assert!(is_private_ip("127.0.0.1".parse().unwrap()));
        assert!(is_private_ip("10.0.0.5".parse().unwrap()));
        assert!(!is_private_ip("169.254.169.254".parse().unwrap()));
        assert!(!is_private_ip("fe80::1".parse().unwrap()));
    }

    /// §12.2: credentials are a header, so a userinfo URL never reaches the snapshot.
    #[test]
    fn rejects_userinfo_in_the_endpoint() {
        for url in [
            "http://user:pass@127.0.0.1:8000/v1",
            "http://user@127.0.0.1:8000/v1",
        ] {
            let error = Endpoint::parse(url).unwrap_err();
            assert!(error.contains("api_key_env"), "{error}");
            assert!(error.contains("userinfo"), "{error}");
        }
    }
}

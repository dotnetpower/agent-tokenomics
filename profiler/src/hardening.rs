//! Synthesized Pure-Rust Module (`hardening`).
//! Layer: L6/L7 | Domain: autonomous_synth/hardening
//! Goal: tokprof 안전 비율 클램핑·입력 정규화·핑거프린트·이스케이프·오버플로 방지 가드레일 모듈
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn clamp_ratio_unit(numerator: f64, denominator: f64) -> f64 {
    if !numerator.is_finite() || !denominator.is_finite() || denominator.abs() <= 1e-12 {
        0.0
    } else {
        (numerator / denominator).clamp(0.0, 1.0)
    }
}

#[inline]
#[must_use]
pub fn clamp_pct_0_100(numerator: f64, denominator: f64) -> f64 {
    if !numerator.is_finite() || !denominator.is_finite() || denominator.abs() <= 1e-12 {
        0.0
    } else {
        ((numerator / denominator) * 100.0).clamp(0.0, 100.0)
    }
}

#[inline]
#[must_use]
pub fn safe_midpoint_i64(a: i64, b: i64) -> i64 {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let diff = (hi as i128 - lo as i128) / 2;
    (lo as i128 + diff) as i64
}

#[inline]
#[must_use]
pub fn is_valid_nonneg_finite(v: f64) -> bool {
    v.is_finite() && v >= 0.0
}

#[inline]
#[must_use]
pub fn normalize_identifier(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == '_' || c == ' ' { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
        .collect()
}

#[inline]
#[must_use]
pub fn fingerprint_identifier(value: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in value.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Escape a string for safe embedding inside a KQL single-quoted string literal (`'...'`).
/// Escapes backslashes, single quotes, and strips control characters (CR/LF/NUL).
#[must_use]
pub fn escape_kql_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\r' | '\n' | '\0' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Strict duration validator: `<positive digits><s|m|h|d>` (e.g., `30m`, `24h`, `7d`).
#[must_use]
pub fn is_valid_duration_expr(raw: &str) -> bool {
    let s = raw.trim();
    if s.len() < 2 || s.len() > 12 {
        return false;
    }
    let bytes = s.as_bytes();
    let unit = bytes[bytes.len() - 1].to_ascii_lowercase();
    if !matches!(unit, b's' | b'm' | b'h' | b'd') {
        return false;
    }
    let digits = &s[..s.len() - 1];
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits.parse::<u64>().is_ok_and(|n| n > 0)
}

/// Detect spreadsheet formula injection including leading whitespace/control characters.
#[must_use]
pub fn needs_csv_formula_prefix(s: &str) -> bool {
    let trimmed = s.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
    let first = match trimmed.as_bytes().first() {
        Some(&b) => b,
        None => return false,
    };
    if matches!(first, b'=' | b'@' | b'\t' | b'\r') {
        return true;
    }
    if matches!(first, b'+' | b'-') {
        // Pure negative/positive numbers like "-12.3" are safe; formulas like "-cmd|..." are not.
        let rest = &trimmed[1..];
        return rest.parse::<f64>().is_err();
    }
    false
}

/// Check if a listen host string refers exclusively to loopback.
#[must_use]
pub fn is_loopback_listen_host(host: &str) -> bool {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']');
    h.eq_ignore_ascii_case("localhost")
        || h == "::1"
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Escape a value for POSIX single-quoted shell literal.
#[must_use]
pub fn shell_escape_posix(s: &str) -> String {
    let clean: String = s.chars().filter(|&c| c != '\0' && c != '\r' && c != '\n').collect();
    format!("'{}'", clean.replace('\'', "'\"'\"'"))
}

/// Escape a value for Windows `cmd.exe` `set "VAR=VAL"` syntax.
#[must_use]
pub fn shell_escape_cmd(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\0' | '\r' | '\n' => {}
            '%' => out.push_str("%%"),
            '^' | '&' | '|' | '<' | '>' | '"' | '!' => {
                out.push('^');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out
}

/// Escape a value for PowerShell single-quoted literal.
#[must_use]
pub fn shell_escape_ps(s: &str) -> String {
    let clean: String = s.chars().filter(|&c| c != '\0' && c != '\r' && c != '\n').collect();
    format!("'{}'", clean.replace('\'', "''"))
}

/// Validate an RFC-compliant hostname (no `@`, `:`, whitespace, CR/LF, or path tricks).
#[must_use]
pub fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// Validate that an HTTP header value contains no CR, LF, NUL, or control bytes.
#[must_use]
pub fn is_safe_http_header_value(val: &str) -> bool {
    !val.bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
}

/// Detect cloud Instance Metadata Service (IMDS) IP addresses (including IPv4-mapped IPv6 & link-local).
#[must_use]
pub fn is_blocked_metadata_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_link_local()
                || v4 == std::net::Ipv4Addr::new(169, 254, 169, 254)
                || v4 == std::net::Ipv4Addr::new(169, 254, 170, 2)
                || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_metadata_ip(std::net::IpAddr::V4(v4));
            }
            let segs = v6.segments();
            // AWS IPv6 IMDS fd00:ec2::254 or link-local fe80::/10
            (segs[0] == 0xfd00 && segs[1] == 0x0ec2 && segs[7] == 0x0254)
                || (segs[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Detect cloud Instance Metadata Service (IMDS) hosts to prevent SSRF unless explicitly opted in.
#[must_use]
pub fn is_blocked_metadata_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if matches!(
        h.as_str(),
        "169.254.169.254"
            | "169.254.170.2"
            | "100.100.100.200"
            | "fd00:ec2::254"
            | "metadata.google.internal"
            | "metadata.goog"
            | "metadata"
    ) {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return is_blocked_metadata_ip(ip);
    }
    false
}

/// Standard IEEE 802.3 CRC32 (used by AWS EventStream binary frame prelude/message checks).
#[must_use]
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_ne!(fingerprint_identifier("a"), fingerprint_identifier("b"));
        assert_eq!(safe_midpoint_i64(i64::MAX - 2, i64::MAX), i64::MAX - 1);
        assert_eq!(safe_midpoint_i64(i64::MIN, i64::MIN + 2), i64::MIN + 1);
        assert_eq!(clamp_ratio_unit(f64::NAN, 10.0), 0.0);
        assert_eq!(clamp_ratio_unit(50.0, 100.0), 0.5);
        assert_eq!(clamp_pct_0_100(150.0, 100.0), 100.0);
        assert!(is_valid_nonneg_finite(0.0));
        assert!(!is_valid_nonneg_finite(-0.1));
        assert!(!is_valid_nonneg_finite(f64::NAN));
    }

    #[test]
    fn test_kql_and_duration_guards() {
        assert_eq!(escape_kql_string("a'b\\c\nd"), "a\\'b\\\\cd");
        assert!(is_valid_duration_expr("24h"));
        assert!(is_valid_duration_expr("7d"));
        assert!(!is_valid_duration_expr("1h2d"));
        assert!(!is_valid_duration_expr("0h"));
        assert!(!is_valid_duration_expr("24h; drop"));
    }

    #[test]
    fn test_csv_formula_and_shell_guards() {
        assert!(needs_csv_formula_prefix("  =1+1"));
        assert!(needs_csv_formula_prefix(" +cmd|' /C calc'!A0"));
        assert!(!needs_csv_formula_prefix("-42.5"));
        assert!(is_loopback_listen_host("127.0.0.1"));
        assert!(is_loopback_listen_host("::1"));
        assert!(!is_loopback_listen_host("0.0.0.0"));
        assert_eq!(shell_escape_posix("a'b"), "'a'\"'\"'b'");
        assert_eq!(shell_escape_cmd("a&b%PATH%"), "a^&b%%PATH%%");
        assert_eq!(shell_escape_ps("a'b"), "'a''b'");
    }
}

//! Redaction on the Pi before the first byte of a log is counted
//! (`docs/sentry-usb-logs.md` section 4): VINs (and the car's Bluetooth name,
//! made from it), BLE keys and tokens, Wi-Fi and share passwords (the values
//! set on this Pi as well as anything written as `password=…`), signed URL
//! queries, and exact positions. Wi-Fi names, BSSIDs and LAN addresses are
//! kept (the contract: drop-outs can't be told apart without them).
//!
//! Whole lines only, on bytes: a line that is no UTF-8 keeps its other bytes
//! as they are. The [`Redactor::fingerprint`] changes with the rules and with
//! the secrets, so a generation never mixes two redactions.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::bytes::{Captures, Regex};

/// Raised whenever a rule below changes.
const RULES_VERSION: &str = "pilogs-redact/2";

/// Configuration keys whose values are secrets (`sentryusb.conf`).
/// Also the URLs whose path holds a token (webhooks, Signal, ntfy topics) and
/// the home position of keep-accessory (an exact position).
fn is_secret_key(k: &str) -> bool {
    let k = k.to_ascii_uppercase();
    ["PASS", "PSK", "SECRET", "TOKEN", "_KEY", "APIKEY", "CREDENTIAL", "_LAT", "_LON", "LATITUDE", "LONGITUDE"]
        .iter()
        .any(|w| k.contains(w))
        || ["WEBHOOK_URL", "SIGNAL_URL", "NTFY_URL", "TOPIC_ARN", "CHAT_ID"].iter().any(|w| k.ends_with(w))
}

/// A value that is no secret even under a secret's key (`…_KEY_ENABLED=true`):
/// redacting it would hide every `true` in the logs.
fn is_plain_value(v: &str) -> bool {
    let l = v.trim().to_ascii_lowercase();
    ["true", "false", "yes", "no", "on", "off", "none", "null"].contains(&l.as_str())
        || (l.len() < 6 && !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

struct Rule {
    re: Regex,
    with: fn(&Captures<'_>) -> Vec<u8>,
}

fn rules() -> &'static [Rule] {
    static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
        let re = |p: &str| Regex::new(p).expect("a constant pattern");
        vec![
            // A signed download link: its query.
            Rule { re: re(r#"(https?://[^\s?"']+)\?[^\s)"']+"#), with: |c| cat(&[&c[1], b"?[hidden]"]) },
            // `vin=…`, `"vin":"…"`, also shortened (`5YJ…0001`).
            Rule {
                re: re(r#"(?i)\b(vin["']?\s*[=:]\s*["']?)[^\s,;)}"']+"#),
                with: |c| cat(&[&c[1], b"[hidden]"]),
            },
            // A VIN: 17 characters ending in 4 digits.
            Rule { re: re(r"(?i)\b[A-HJ-NPR-Z0-9]{13}[0-9]{4}\b"), with: |_| b"[VIN]".to_vec() },
            // The car's Bluetooth name is made from its VIN.
            Rule { re: re(r"\bS[0-9a-fA-F]{16}[A-Z]\b"), with: |_| b"[car]".to_vec() },
            // `Bearer …` / `Basic …` credentials.
            Rule {
                re: re(r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}"),
                with: |c| cat(&[&c[1], b" [redacted]"]),
            },
            // `password=…`, `"token": "…"`, `psk …`, keys and secrets: the value.
            Rule {
                re: re(concat!(
                    r#"(?i)\b([a-z0-9_.-]*(?:password|passwd|passphrase|psk|secret|token|api[_-]?key|private[_-]?key|"#,
                    r#"authorization|credentials?|device_secret|wifipass|ap_pass)["']?\s*[=:]\s*)"#,
                    r#"("[^"]*"?|'[^']*'?|[^\s,;}&"']+)"#
                )),
                with: |c| {
                    let v = &c[2];
                    let q = v.first().copied().filter(|q| *q == b'"' || *q == b'\'');
                    match q {
                        Some(q) => {
                            let qs = [q];
                            let close: &[u8] = if v.len() > 1 && v.ends_with(&qs) { &qs } else { b"" };
                            cat(&[&c[1], &qs, b"[redacted]", close])
                        }
                        None => cat(&[&c[1], b"[redacted]"]),
                    }
                },
            },
            // `scheme://user:password@host`: the password.
            Rule {
                re: re(r"\b([a-zA-Z][a-zA-Z0-9+.-]*://[^\s:/@\[\]]+:)[^\s/@]+@"),
                with: |c| cat(&[&c[1], b"[redacted]@"]),
            },
            // A JSON web token (`eyJ…`), whatever is written before it.
            Rule {
                re: re(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*"),
                with: |_| b"[token]".to_vec(),
            },
            // A PEM private key: its armour lines, and (redaction is line by line)
            // every line that is only a base64 run of 40 or more characters, as the
            // key's own lines are. A run of hex digits alone (a hash) stays.
            Rule {
                re: re(r"-----(?:BEGIN|END) [A-Z0-9 ]*PRIVATE KEY-----.*"),
                with: |_| b"[private key]".to_vec(),
            },
            Rule {
                re: re(r"^(\s*)([A-Za-z0-9+/]{40,}={0,2})(\s*)$"),
                with: |c| {
                    if c[2].iter().all(u8::is_ascii_hexdigit) {
                        c[0].to_vec()
                    } else {
                        cat(&[&c[1], b"[private key]", &c[3]])
                    }
                },
            },
            // `lat=…`, `"longitude": …`, also with a name before it (`home_lat`,
            // `est_lon`, `locationLat`) and as Rust's `Some(…)`: the value.
            Rule {
                re: re(concat!(
                    r#"\b((?i:(?:[a-z0-9]+_)*(?:lat|latitude|lon|lng|long|longitude))|[a-z0-9]+(?:Lat|Latitude|Lon|Lng|Long|Longitude))"#,
                    r#"(["']?\s*[=:]\s*(?:Some\()?["']?)-?[0-9]{1,3}\.[0-9]+"#
                )),
                with: |c| cat(&[&c[1], &c[2], b"[position]"]),
            },
            // `12.345678, -98.765432` or `12.345678 -98.765432`: a pair with 4 or
            // more decimals each.
            Rule {
                re: re(r"-?\b[0-9]{1,3}\.[0-9]{4,}(?:\s*,\s*|\s+)-?[0-9]{1,3}\.[0-9]{4,}\b"),
                with: |_| b"[position]".to_vec(),
            },
        ]
    });
    &RULES
}

/// The rules and the secret values of this Pi.
#[derive(Clone, Default)]
pub(crate) struct Redactor {
    /// Longest first, so one value can't leave part of a longer one.
    secrets: Vec<Vec<u8>>,
}

impl Redactor {
    pub(crate) fn new(mut secrets: Vec<String>) -> Self {
        secrets.retain(|s| s.len() >= 4);
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        Redactor { secrets: secrets.into_iter().map(String::into_bytes).collect() }
    }

    /// The secret values of `sentryusb.conf`.
    pub(crate) fn from_config() -> Self {
        let path = sentryusb_config::find_config_path();
        let values = match sentryusb_config::parse_file(path) {
            Ok((active, _)) => active.into_iter().filter(|(k, v)| is_secret_key(k) && !is_plain_value(v)).map(|(_, v)| v).collect(),
            Err(_) => Vec::new(),
        };
        Redactor::new(values)
    }

    /// Changes whenever a rule or a secret changes (never shows a secret).
    pub(crate) fn fingerprint(&self) -> String {
        let mut all = RULES_VERSION.as_bytes().to_vec();
        for s in &self.secrets {
            all.push(0);
            all.extend_from_slice(s);
        }
        sentryusb_carlink::files::sha256_hex(&all)[..16].to_string()
    }

    /// One line (its line feed included, when it has one).
    pub(crate) fn line<'a>(&self, line: &'a [u8]) -> Cow<'a, [u8]> {
        let mut text: Cow<'a, [u8]> = Cow::Borrowed(line);
        for s in &self.secrets {
            if find(&text, s).is_some() {
                text = Cow::Owned(replace_all(&text, s, b"[redacted]"));
            }
        }
        for r in rules() {
            if r.re.is_match(&text) {
                let out = r.re.replace_all(&text, |c: &Captures<'_>| (r.with)(c)).into_owned();
                text = Cow::Owned(out);
            }
        }
        text
    }

    /// Where a line too long to wait for (over 64 KiB) is cut, near `at`, so
    /// that no secret and nothing a rule matches is split by the cut (each
    /// piece is redacted on its own, section 4): after the last blank or
    /// delimiter in the 4 KiB before `at`, and before any match that crosses it.
    pub(crate) fn safe_cut(&self, buf: &[u8], at: usize) -> usize {
        const NEAR: usize = 4096;
        let at = at.min(buf.len());
        let lo = at.saturating_sub(NEAR);
        let mut cut = buf[lo..at]
            .iter()
            .rposition(|b| matches!(b, b' ' | b'\t' | b',' | b';' | b'&'))
            .map_or(at, |p| lo + p + 1);
        for _ in 0..16 {
            let w0 = cut.saturating_sub(NEAR);
            let w1 = (cut + NEAR).min(buf.len());
            let win = &buf[w0..w1];
            let mut start = None::<usize>;
            let mut cross = |a: usize, z: usize| {
                if w0 + a < cut && cut < w0 + z {
                    start = Some(start.map_or(w0 + a, |s: usize| s.min(w0 + a)));
                }
            };
            for s in &self.secrets {
                let mut i = 0;
                while let Some(p) = find(&win[i..], s) {
                    cross(i + p, i + p + s.len());
                    i += p + 1;
                }
            }
            for r in rules() {
                for m in r.re.find_iter(win) {
                    cross(m.start(), m.end());
                }
            }
            match start {
                Some(s) if s > 0 => cut = s,
                _ => break,
            }
        }
        if cut == 0 { at } else { cut }
    }

    /// A whole text, line by line.
    pub(crate) fn text(&self, text: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len());
        for l in text.split_inclusive(|b| *b == b'\n') {
            out.extend_from_slice(&self.line(l));
        }
        out
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w == n)
}

fn replace_all(h: &[u8], n: &[u8], with: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(h.len());
    let mut i = 0;
    while let Some(p) = find(&h[i..], n) {
        out.extend_from_slice(&h[i..i + p]);
        out.extend_from_slice(with);
        i += p + n.len();
    }
    out.extend_from_slice(&h[i..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> String {
        String::from_utf8(Redactor::new(vec!["hunter2-made-up".into(), "share-secret".into()]).line(s.as_bytes()).into_owned()).unwrap()
    }

    #[test]
    fn secrets_go_and_what_tells_wifi_apart_stays() {
        // Made-up values.
        assert_eq!(r("vin=5YJ3E1EA0KF000001 ok\n"), "vin=[hidden] ok\n");
        assert_eq!(r("car 5YJ3E1EA0KF000001 seen\n"), "car [VIN] seen\n");
        assert_eq!(r("beacon S0123456789abcdefC\n"), "beacon [car]\n");
        assert_eq!(r("joined with password hunter2-made-up\n"), "joined with password [redacted]\n");
        assert_eq!(r("mount -o password=share-secret,vers=3\n"), "mount -o password=[redacted],vers=3\n");
        assert_eq!(r(r#"{"token":"abc.def","x":1}"#), r#"{"token":"[redacted]","x":1}"#);
        assert_eq!(r("Authorization: Bearer abcdefghijkl\n"), "Authorization: [redacted] [redacted]\n");
        assert_eq!(r("psk=made-up-psk\n"), "psk=[redacted]\n");
        assert_eq!(r("GET https://x.example/a.zip?sig=made-up done\n"), "GET https://x.example/a.zip?[hidden] done\n");
        assert_eq!(r(r#"{"lat":30.123456,"lon":-97.654321}"#), r#"{"lat":[position],"lon":[position]}"#);
        assert_eq!(r("at 30.123456, -97.654321 now\n"), "at [position] now\n");
        let kept = "2026-12-19T18:29:31-06:00 Wi-Fi \"Example Net\" bssid aa:bb:cc:dd:ee:ff dropped (192.0.2.17) gw 192.168.1.1\n";
        assert_eq!(r(kept), kept);
        let times = "2026-12-14T10:11:12.123456-0600 sda: 1953525168 512-byte blocks, v2026.49.4 boot 0123456789abcdef0123456789abcdef\n";
        assert_eq!(r(times), times);
    }

    #[test]
    fn keys_positions_and_tokens_in_other_forms_go() {
        // Made-up values.
        assert_eq!(r("-----BEGIN OPENSSH PRIVATE KEY-----\n"), "[private key]\n");
        assert_eq!(r("b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n"), "[private key]\n");
        assert_eq!(r("  MC4CAQAwBQYDK2VwBCIEIMadeUpMadeUpMadeUpMadeUpMadeUpMadeUp==\n"), "  [private key]\n");
        assert_eq!(r("-----END PRIVATE KEY-----\n"), "[private key]\n");
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
        assert_eq!(r(hash), hash, "a hash alone is no key");
        assert_eq!(r("KEEP_ACCESSORY_HOME_LAT=30.123456\n"), "KEEP_ACCESSORY_HOME_LAT=[position]\n");
        assert_eq!(r(r#"{"est_lat":"30.261234","est_lon":"-97.743210"}"#), r#"{"est_lat":"[position]","est_lon":"[position]"}"#);
        assert_eq!(r(r#"{"locationLat":30.1234,"homeLng":-97.6543}"#), r#"{"locationLat":[position],"homeLng":[position]}"#);
        assert_eq!(r("latitude: Some(30.123456), longitude: Some(-97.654321)\n"), "latitude: Some([position]), longitude: Some([position])\n");
        assert_eq!(r("fix 30.1234 -97.6543 ok\n"), "fix [position] ok\n");
        assert_eq!(r("rclone https://user:made-up-pass@dav.example/x\n"), "rclone https://user:[redacted]@dav.example/x\n");
        assert_eq!(r("sent eyJhbGciOiJFUzI1NiJ9.eyJzdWIiOiJtYWRlLXVwIn0.c2ln ok\n"), "sent [token] ok\n");
        let kept = "load 0.12 0.34, timeout_s=12.5, [   12.345678] usb 1-1.4: new device, 192.168.1.20:8080/x\n";
        assert_eq!(r(kept), kept);
    }

    #[test]
    fn config_values_that_are_secrets() {
        assert!(is_secret_key("DISCORD_WEBHOOK_URL") && is_secret_key("NTFY_URL") && is_secret_key("KEEP_ACCESSORY_HOME_LON"));
        assert!(!is_secret_key("MATRIX_SERVER_URL") && !is_secret_key("SSID") && !is_secret_key("WEBHOOK_ENABLED"));
        assert!(is_plain_value("true") && is_plain_value("443") && !is_plain_value("30.123456") && !is_plain_value("made-up"));
    }

    #[test]
    fn a_cut_never_splits_a_secret_or_a_match() {
        let red = Redactor::new(vec!["made-up-secret".into()]);
        let mut buf = b"ab.".repeat(30).to_vec();
        buf.extend_from_slice(b"made-up-secret");
        buf.extend_from_slice(&b"cd.".repeat(30));
        let at = 95;
        assert_eq!(red.safe_cut(&buf, at), 90, "before the secret");
        let mut buf = b"ab ".repeat(10).to_vec();
        buf.extend_from_slice(b"x".repeat(50).as_slice());
        assert_eq!(red.safe_cut(&buf, 40), 30, "after the last blank");
    }

    #[test]
    fn bytes_that_are_no_utf8_stay_as_they_are() {
        let line = b"\xff\xfe token=abc \xc3\n";
        assert_eq!(&*Redactor::default().line(line), b"\xff\xfe token=[redacted] \xc3\n");
    }

    #[test]
    fn the_fingerprint_follows_rules_and_secrets() {
        let a = Redactor::new(vec!["made-up-1".into()]).fingerprint();
        assert_eq!(a, Redactor::new(vec!["made-up-1".into(), "abc".into()]).fingerprint(), "too short to be a secret");
        assert_ne!(a, Redactor::new(vec!["made-up-2".into()]).fingerprint());
        assert!(!a.contains("made"));
    }
}

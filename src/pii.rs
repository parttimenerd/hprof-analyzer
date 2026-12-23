//! Personal-data (PII) detection rules for `detect-secrets`: e-mail addresses,
//! IBANs and unseparated payment-card numbers.
//!
//! Precision over recall: every rule validates structurally (TLD shape, ISO 13616
//! mod-97 checksum + per-country length, Luhn + known IIN prefix) and ignores the
//! look-alikes that fill a JVM heap (`@Override`, `git@github.com`, `icon@2x.png`,
//! `Foo@1a2b3c`, long digit runs such as ids and timestamps). There is deliberately
//! no "person name" rule: it would be mostly noise. Who holds the value
//! (`Customer.email`) comes from the referrer attribution, not from here.

use regex::Regex;
use std::sync::OnceLock;

pub const EMAIL: &str = "Email address";
pub const IBAN: &str = "IBAN";
pub const CARD: &str = "Payment card number";
/// Category of the separator-based card rule (`1234-5678-...`) kept in `secrets.rs`.
pub const CARD_SEPARATED: &str = "Credit card number";

/// True for the categories that belong to the "Personal data" group.
pub fn is_pii_category(category: &str) -> bool {
    matches!(category, EMAIL | IBAN | CARD | CARD_SEPARATED)
}

/// Scan one String for e-mail / IBAN / card matches; calls `emit(category, value)`.
pub fn scan(value: &str, emit: &mut dyn FnMut(&'static str, String)) {
    if value.len() < 6 {
        return;
    }
    if value.contains('@') {
        scan_emails(value, emit);
    }
    // Digit-bearing strings only; cheap byte checks keep millions of Strings fast.
    if value.len() <= 1 << 16 && value.bytes().any(|b| b.is_ascii_digit()) {
        scan_ibans(value, emit);
        scan_cards(value, emit);
    }
}

// ── E-mail ──────────────────────────────────────────────────────────────────

fn email_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9\-]+(?:\.[A-Za-z0-9\-]+)+").expect("email regex")
    })
}

/// File extensions that look like a TLD (`icon@2x.png`, `Foo@bar.class`).
const FILE_EXT_TLDS: &[&str] = &[
    "java",
    "class",
    "jar",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "svg",
    "xml",
    "json",
    "yml",
    "yaml",
    "html",
    "htm",
    "js",
    "css",
    "properties",
    "txt",
    "md",
    "so",
    "dll",
    "war",
    "zip",
    "gz",
    "log",
    "kt",
    "py",
    "sh",
    "bin",
    "dat",
    "ico",
    "ttf",
    "woff",
    "woff2",
    "pdf",
    "sql",
    "csv",
    "tmp",
    "lock",
    "conf",
    "cfg",
    "ini",
    "toml",
    "rb",
    "go",
    "rs",
    "ts",
];

/// Local parts that denote tooling / non-personal mailboxes.
const NON_PERSONAL_LOCALS: &[&str] = &[
    "git",
    "hg",
    "svn",
    "ssh",
    "noreply",
    "no-reply",
    "no_reply",
    "donotreply",
    "do-not-reply",
    "mailer-daemon",
    "postmaster",
];

fn scan_emails(value: &str, emit: &mut dyn FnMut(&'static str, String)) {
    for m in email_re().find_iter(value) {
        let cand = m.as_str().trim_end_matches(['.', '-']);
        let Some((local, domain)) = cand.split_once('@') else {
            continue;
        };
        let local = local.trim_start_matches(['.', '-', '+', '%']);
        if local.is_empty()
            || local.len() > 64
            || local.ends_with('.')
            || local.contains("..")
            || NON_PERSONAL_LOCALS.contains(&local.to_ascii_lowercase().as_str())
        {
            continue;
        }
        let labels: Vec<&str> = domain.split('.').collect();
        if labels
            .iter()
            .any(|l| l.is_empty() || l.starts_with('-') || l.ends_with('-') || l.len() > 63)
        {
            continue;
        }
        let tld = labels[labels.len() - 1];
        if !(2..=24).contains(&tld.len())
            || !tld.bytes().all(|b| b.is_ascii_alphabetic())
            || FILE_EXT_TLDS.contains(&tld.to_ascii_lowercase().as_str())
        {
            continue;
        }
        // `@2x.png`-style: the first domain label must contain a letter.
        if !labels[0].bytes().any(|b| b.is_ascii_alphabetic()) {
            continue;
        }
        emit(EMAIL, format!("{local}@{domain}"));
    }
}

// ── IBAN ────────────────────────────────────────────────────────────────────

/// ISO 13616 IBAN length per country (SEPA plus the other common registry entries).
fn iban_len(country: &[u8]) -> Option<usize> {
    Some(match country {
        b"AL" => 28,
        b"AD" => 24,
        b"AT" => 20,
        b"BA" => 20,
        b"BE" => 16,
        b"BG" => 22,
        b"CH" => 21,
        b"CY" => 28,
        b"CZ" => 24,
        b"DE" => 22,
        b"DK" => 18,
        b"EE" => 20,
        b"ES" => 24,
        b"FI" => 18,
        b"FR" => 27,
        b"GB" => 22,
        b"GI" => 23,
        b"GR" => 27,
        b"HR" => 21,
        b"HU" => 28,
        b"IE" => 22,
        b"IS" => 26,
        b"IT" => 27,
        b"LI" => 21,
        b"LT" => 20,
        b"LU" => 20,
        b"LV" => 21,
        b"MC" => 27,
        b"MD" => 24,
        b"ME" => 22,
        b"MK" => 19,
        b"MT" => 31,
        b"NL" => 18,
        b"NO" => 15,
        b"PL" => 28,
        b"PT" => 25,
        b"RO" => 24,
        b"RS" => 22,
        b"SE" => 24,
        b"SI" => 19,
        b"SK" => 24,
        b"SM" => 27,
        b"TR" => 26,
        b"UA" => 29,
        b"VA" => 22,
        _ => return None,
    })
}

/// ISO 7064 mod-97-10: move the first four chars to the end, letters become 10..35.
fn iban_mod97_ok(iban: &[u8]) -> bool {
    let mut rem: u32 = 0;
    for &b in iban[4..].iter().chain(iban[..4].iter()) {
        let v = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'A'..=b'Z' => (b - b'A') as u32 + 10,
            _ => return false,
        };
        let shifted = if v >= 10 { rem * 100 + v } else { rem * 10 + v };
        rem = shifted % 97;
    }
    rem == 1
}

fn scan_ibans(value: &str, emit: &mut dyn FnMut(&'static str, String)) {
    let b = value.as_bytes();
    let mut i = 0;
    while i + 15 <= b.len() {
        let boundary_before = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        if boundary_before
            && b[i].is_ascii_uppercase()
            && b[i + 1].is_ascii_uppercase()
            && b[i + 2].is_ascii_digit()
            && b[i + 3].is_ascii_digit()
        {
            if let Some(len) = iban_len(&b[i..i + 2]) {
                // Collect `len` alphanumerics, allowing ONE space only after every
                // 4th character (the printed grouping).
                let mut norm: Vec<u8> = Vec::with_capacity(len);
                let mut j = i;
                let mut prev_space = false;
                while j < b.len() && norm.len() < len {
                    let c = b[j];
                    if c.is_ascii_digit() || c.is_ascii_uppercase() {
                        norm.push(c);
                        prev_space = false;
                        j += 1;
                    } else if c == b' ' && !prev_space && norm.len() % 4 == 0 && !norm.is_empty() {
                        prev_space = true;
                        j += 1;
                    } else {
                        break;
                    }
                }
                let boundary_after = j >= b.len() || !b[j].is_ascii_alphanumeric();
                if norm.len() == len && boundary_after && iban_mod97_ok(&norm) {
                    // Compact form: "DE89 3704..." and "DE893704..." dedup to one finding.
                    emit(IBAN, String::from_utf8_lossy(&norm).into_owned());
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
}

// ── Payment cards without separators ────────────────────────────────────────

/// Known issuer prefix + allowed lengths for the major networks.
fn card_iin_ok(d: &[u8]) -> bool {
    let n = d.len();
    let p = |k: usize| -> u32 { d[..k].iter().fold(0u32, |a, &x| a * 10 + (x - b'0') as u32) };
    // Visa
    if d[0] == b'4' && matches!(n, 13 | 16 | 19) {
        return true;
    }
    // Mastercard 51-55, 2221-2720
    if n == 16 && ((51..=55).contains(&p(2)) || (2221..=2720).contains(&p(4))) {
        return true;
    }
    // American Express
    if n == 15 && matches!(p(2), 34 | 37) {
        return true;
    }
    // Discover (6011, 65, 644-649), UnionPay (62), JCB (3528-3589)
    if (16..=19).contains(&n)
        && (p(4) == 6011
            || p(2) == 65
            || (644..=649).contains(&p(3))
            || p(2) == 62
            || (3528..=3589).contains(&p(4)))
    {
        return true;
    }
    // Diners Club
    n == 14 && ((300..=305).contains(&p(3)) || matches!(p(2), 36 | 38 | 39))
}

fn scan_cards(value: &str, emit: &mut dyn FnMut(&'static str, String)) {
    let b = value.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let run = &b[start..i];
        if !(13..=19).contains(&run.len()) {
            continue; // shorter, or part of a longer digit run (ids, timestamps)
        }
        // Digits glued to letters / `.-_+` are part of a larger token (`abc4111...`,
        // `1.4111...`, `12-4111...`).
        let before = if start == 0 { None } else { Some(b[start - 1]) };
        let after = b.get(i).copied();
        let glued = |c: Option<u8>| {
            c.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b'+'))
        };
        if glued(before) || glued(after) {
            continue;
        }
        let digits = String::from_utf8_lossy(run);
        if card_iin_ok(run) && crate::secrets::luhn_check(&digits) {
            emit(CARD, digits.into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only(value: &str, cat: &str) -> Vec<String> {
        let mut out = Vec::new();
        scan(value, &mut |c, v| {
            if c == cat {
                out.push(v)
            }
        });
        out
    }

    // ── E-mail ───────────────────────────────────────────────────────────────
    #[test]
    fn email_positive() {
        assert_eq!(
            only("customer42@example.com", EMAIL),
            ["customer42@example.com"]
        );
        assert_eq!(
            only("Jane.Doe+tag@sub.mail.co.uk", EMAIL),
            ["Jane.Doe+tag@sub.mail.co.uk"]
        );
        assert_eq!(
            only("contact: a.b@corp.de, thanks", EMAIL),
            ["a.b@corp.de"],
            "embedded in text, trailing comma excluded"
        );
        assert_eq!(only("mailto:bob@example.org.", EMAIL), ["bob@example.org"]);
    }

    #[test]
    fn email_negative_lookalikes() {
        for s in [
            "@Override",
            "@Value(\"${x.y}\")",
            "git@github.com:org/repo.git",
            "noreply@example.com",
            "No-Reply@corp.io",
            "user@host",
            "icon@2x.png",
            "Foo@bar.class",
            "org.foo:bar@1.2.3",
            "com.sun.Foo@1a2b3c4d",
            "java.lang.Object@7852e922",
            "a@b.c",
            "x@@y.com",
            "foo@-bad.com",
        ] {
            assert!(only(s, EMAIL).is_empty(), "false positive: {s:?}");
        }
    }

    // ── IBAN ─────────────────────────────────────────────────────────────────
    #[test]
    fn iban_positive_with_and_without_spaces() {
        assert_eq!(
            only("DE89370400440532013000", IBAN),
            ["DE89370400440532013000"]
        );
        assert_eq!(
            only("DE89 3704 0044 0532 0130 00", IBAN),
            ["DE89370400440532013000"]
        );
        assert_eq!(
            only("GB82 WEST 1234 5698 7654 32", IBAN),
            ["GB82WEST12345698765432"]
        );
        assert_eq!(
            only("iban=FR1420041010050500013M02606;", IBAN),
            ["FR1420041010050500013M02606"]
        );
        assert_eq!(only("NL91ABNA0417164300", IBAN), ["NL91ABNA0417164300"]);
    }

    #[test]
    fn iban_negative() {
        // wrong check digits, wrong length for the country, unknown country,
        // glued to a longer token, irregular spacing
        for s in [
            "DE88370400440532013000",
            "DE8937040044053201300",
            "DE893704004405320130000",
            "XX89370400440532013000",
            "abcDE89370400440532013000",
            "DE89370400440532013000X",
            "DE89  3704 0044 0532 0130 00",
        ] {
            assert!(only(s, IBAN).is_empty(), "false positive: {s:?}");
        }
    }

    // ── Cards ────────────────────────────────────────────────────────────────
    #[test]
    fn card_positive_unseparated() {
        assert_eq!(only("4111111111111111", CARD), ["4111111111111111"]); // Visa
        assert_eq!(only("5555555555554444", CARD), ["5555555555554444"]); // Mastercard 51-55
        assert_eq!(only("2223003122003222", CARD), ["2223003122003222"]); // Mastercard 2-series
        assert_eq!(only("378282246310005", CARD), ["378282246310005"]); // Amex
        assert_eq!(only("6011111111111117", CARD), ["6011111111111117"]); // Discover
        assert_eq!(only("card=4111111111111111;", CARD), ["4111111111111111"]);
    }

    #[test]
    fn card_negative() {
        for s in [
            "4111111111111112",     // fails Luhn
            "1234567890123452",     // Luhn ok, no known IIN
            "41111111111111111111", // 20 digits
            "12344111111111111111", // longer digit run
            "x4111111111111111",    // glued to a letter
            "1.4111111111111111",   // decimal fraction
            "411111111111",         // 12 digits
            "1735689600000000000",  // epoch nanoseconds
            "9223372036854775807",  // Long.MAX_VALUE
        ] {
            assert!(only(s, CARD).is_empty(), "false positive: {s:?}");
        }
    }
}

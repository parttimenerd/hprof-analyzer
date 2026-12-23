//! Sensitive-data detection over a pre-built string-values map.
//!
//! Pattern sources:
//! - **betterleaks** (MIT License, <https://github.com/betterleaks/betterleaks>):
//!   467 rules (v1.10.1) compiled from `config/betterleaks.toml` at build time.
//!   Low-confidence rules and `skipReport = true` component-identifier rules are skipped.
//!   Active rules: ~233 standalone + ~186 context-dependent = ~419 total.
//!   Standalone rules match the full string value; context-dependent rules (186)
//!   also require the holding field's name to match a service keyword.
//! - **EXTRA_PATTERN_SPECS**: heap-dump-specific patterns added here — database connection
//!   URLs (JDBC, PostgreSQL, MySQL, MongoDB, Redis, AMQP), JWT tokens, HTTP Basic auth,
//!   URL query parameters, Spring-style property values, high-entropy hex secrets, and PEM headers.
//!
//! One pass builds `HashMap<dense_idx, String>` (via `ReplCache::build_string_values`).
//! A second pass builds `HashMap<dense_idx, Vec<(owner_class, field_label)>>` (via
//! `ReplCache::build_string_referrers`), which also handles Map/Entry structures by using
//! the map key's string text as the field label — covering `HashMap`, `Properties`,
//! `ConcurrentHashMap`, and similar containers.
//! Then every pattern is applied in-memory — no additional file I/O.

use regex::RegexBuilder;
use std::collections::HashMap;

/// A single detected secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretFinding {
    /// Human-readable category label.
    pub category: String,
    /// The raw matched string value.
    pub value: String,
    /// Where this String was referenced from: (owner_class_name, field_name).
    /// Empty when attribution was not requested or the referrer was not found.
    pub locations: Vec<(String, String)>,
}

/// Which kind of sensitive data a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindingGroup {
    /// Passwords, API keys, tokens, connection strings, private keys.
    Credentials,
    /// E-mail addresses, IBANs, payment-card numbers (see `crate::pii`).
    PersonalData,
}

impl FindingGroup {
    pub fn label(self) -> &'static str {
        match self {
            FindingGroup::Credentials => "Credentials",
            FindingGroup::PersonalData => "Personal data",
        }
    }
}

impl SecretFinding {
    pub fn group(&self) -> FindingGroup {
        if crate::pii::is_pii_category(&self.category) {
            FindingGroup::PersonalData
        } else {
            FindingGroup::Credentials
        }
    }
}

/// A compiled pattern set. Build once, reuse across scans.
pub struct SecretPatterns {
    /// Standalone patterns: value matched in full regardless of field name.
    standalone: Vec<CompiledPattern>,
    /// Context patterns: field name must match keyword AND value must match value regex.
    context: Vec<CompiledContextPattern>,
    /// Unanchored `name=value` credential assignments found anywhere inside a
    /// (possibly multi-line) string: `-Ddb.password=...`, `.properties`/YAML text.
    assignment_re: regex::Regex,
    /// Also run the personal-data rules (e-mail, IBAN, payment cards).
    include_pii: bool,
}

/// Accumulates findings across several `scan_batch` calls so the heap can be
/// scanned in bounded batches (never holding every decoded String at once).
#[derive(Default)]
pub struct ScanState {
    seen: HashMap<(String, String), usize>,
    findings: Vec<SecretFinding>,
}

impl ScanState {
    pub fn new() -> Self {
        Self::default()
    }
}

struct CompiledPattern {
    category: &'static str,
    re: regex::Regex,
}

struct CompiledContextPattern {
    category: &'static str,
    keyword_re: regex::Regex,
    value_re: regex::Regex,
}

// Standalone patterns generated at build time from config/betterleaks.toml.
// betterleaks contributors, MIT License — https://github.com/betterleaks/betterleaks
// Additional heap-specific patterns (JDBC URLs, bearer tokens, credit cards) follow.
include!(concat!(env!("OUT_DIR"), "/secret_patterns.rs"));

// Context-dependent patterns: (category, keyword_regex, value_regex).
// Matched when a field name matches the keyword AND the value matches the value regex.
include!(concat!(env!("OUT_DIR"), "/context_patterns.rs"));

// Extra patterns not in betterleaks that are common in Java heap dumps.
// These cover database connection strings (credentials embedded in the URL), JWT tokens,
// HTTP Basic auth headers, URL query parameters, and common Java property formats.
// betterleaks patterns (MIT License) cover service-specific keys; these cover generic formats.
#[rustfmt::skip]
static EXTRA_PATTERN_SPECS: &[(&str, &str)] = &[
    // JDBC URLs with embedded credentials
    ("JDBC URL with credentials",       r"jdbc:.*[;?&][Pp]assword=[^;?&\s\x00-\x1f]+"),
    ("JDBC URL with credentials",       r"jdbc:.*[;?&][Pp]asswd=[^;?&\s\x00-\x1f]+"),
    // Database connection URLs with userinfo (postgres://, mysql://, mongodb://, redis://, amqp://)
    ("PostgreSQL connection URL",       r"postgres(?:ql)?://(?:[^:/@]*:)?[^/@\x00-\x1f]{6,}@[^ ]+"),
    ("MySQL connection URL",            r"mysql://(?:[^:/@]*:)?[^/@\x00-\x1f]{6,}@[^ ]+"),
    ("MongoDB connection URL",          r"mongodb(?:\+srv)?://(?:[^:/@]*:)?[^/@\x00-\x1f]{6,}@[^ ]+"),
    ("Redis connection URL",            r"redis://:[A-Za-z0-9._\-~!$&'()*+,;=:]{6,}@[^ ]+"),
    ("AMQP/RabbitMQ connection URL",    r"amqps?://[^:/@]+:[^/@\x00-\x1f]{6,}@[^ ]+"),
    ("HTTP URL with embedded credentials", r"https?://[^:/@]+:[^/@\x00-\x1f]{6,}@[^ ]+"),
    // JWT tokens (header.payload.signature — all base64url segments)
    ("JWT token",                       r"eyJ[A-Za-z0-9_\-]+=*\.eyJ[A-Za-z0-9_\-]+=*\.[A-Za-z0-9_\-]+=*"),
    // JWT / OAuth bearer tokens as bare strings
    ("Bearer token",                    r"Bearer [A-Za-z0-9._~+/=\-]{20,}"),
    // HTTP Basic auth header value (base64-encoded user:pass)
    ("HTTP Basic auth header",          r"Basic [A-Za-z0-9+/]{16,}={0,2}"),
    // URL query parameters carrying credentials
    ("URL with API key param",          r".*[?&](?:api[_-]?key|apikey|api_secret)=[^\s&\x00-\x1f]{8,}.*"),
    ("URL with credential param",       r".*[?&](?:password|passwd|secret|token|access_token)=[^\s&\x00-\x1f]{6,}.*"),
    // Credit card numbers (space or dash separated)
    ("Credit card number",              r"[0-9]{4}[- ][0-9]{4}[- ][0-9]{4}[- ][0-9]{4}"),
    // Spring-style property values: password=, Password:, etc.
    ("Password property value",         r"[Pp]assword[ \t]*[=:][ \t]*[^\s\x00-\x1f]{6,}"),
    // Generic secret= / secret: property values
    ("Secret property value",           r"[Ss]ecret[ \t]*[=:][ \t]*[^\s\x00-\x1f]{6,}"),
    // Generic token= / token: / api_token= etc.
    ("Token property value",            r"(?:[Aa]pi[_-]?)?[Tt]oken[ \t]*[=:][ \t]*[A-Za-z0-9._\-]{8,}"),
    // Generic api_key= / apiKey= etc.
    ("API key property value",          r"(?:[Aa]pi[_.-]?)?\b[Kk]ey[ \t]*[=:][ \t]*[A-Za-z0-9._\-]{8,}"),
    // High-entropy hex secrets (32–64 hex chars, post-filtered by Shannon entropy).
    // Longer strings are usually bitsets/bitmaps, not secrets.
    ("High-entropy hex secret",         r"[0-9a-f]{32,64}"),
    // PEM private key / certificate headers (heap strings often contain just the header line)
    ("Private key / certificate",       r"-----BEGIN [A-Z ]+ KEY-----"),
    // Spring Security {noop} prefix — explicitly marks a plaintext (unencrypted) password
    ("Spring Security plaintext password", r"\{noop\}.+"),
    // Spring Security delegating-password-encoder hashes — still a stored credential value
    ("Spring Security encoded password",   r"\{(?:bcrypt|pbkdf2|scrypt|argon2|sha256)\}\$.{10,}"),
];

impl Default for SecretPatterns {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretPatterns {
    /// Compile all patterns, personal-data rules included.
    /// Panics only if a built-in pattern is malformed (a bug).
    pub fn new() -> Self {
        Self::with_personal_data(true)
    }

    /// Like `new`, but `include_pii = false` leaves out the personal-data group
    /// (e-mail, IBAN, payment cards) so only credentials are reported.
    pub fn with_personal_data(include_pii: bool) -> Self {
        let standalone = PATTERN_SPECS
            .iter()
            .chain(EXTRA_PATTERN_SPECS.iter())
            .filter(|&&(category, _)| include_pii || !crate::pii::is_pii_category(category))
            .filter_map(|&(category, pat)| {
                let anchored = format!("^(?:{pat})$");
                // Some betterleaks patterns compile to very large automata; skip those
                // rather than panicking. 64 MB is generous for a single pattern.
                match RegexBuilder::new(&anchored)
                    .size_limit(64 * 1024 * 1024)
                    .build()
                {
                    Ok(re) => Some(CompiledPattern { category, re }),
                    Err(_) => None,
                }
            })
            .collect();
        let context = CONTEXT_PATTERN_SPECS
            .iter()
            .filter_map(|&(category, kw_pat, val_pat)| {
                let kw_anchored = format!("(?i)^(?:{kw_pat})$");
                let val_anchored = format!("^(?:{val_pat})$");
                let keyword_re = RegexBuilder::new(&kw_anchored)
                    .size_limit(64 * 1024 * 1024)
                    .build()
                    .ok()?;
                let value_re = RegexBuilder::new(&val_anchored)
                    .size_limit(64 * 1024 * 1024)
                    .build()
                    .ok()?;
                Some(CompiledContextPattern {
                    category,
                    keyword_re,
                    value_re,
                })
            })
            .collect();
        let assignment_re = RegexBuilder::new(ASSIGNMENT_PATTERN)
            .case_insensitive(true)
            .multi_line(true)
            .build()
            .expect("ASSIGNMENT_PATTERN is valid");
        Self {
            standalone,
            context,
            assignment_re,
            include_pii,
        }
    }

    /// Scan one batch of decoded Strings, merging into `state`.
    pub fn scan_batch(
        &self,
        string_values: &HashMap<u32, String>,
        attribution: &HashMap<u32, Vec<(String, String)>>,
        state: &mut ScanState,
    ) {
        self.scan_heap_strings_into(
            string_values,
            attribution,
            &mut state.seen,
            &mut state.findings,
        );
    }

    /// Scan JVM symbol-table strings into `state` and return all findings.
    pub fn finish_with_symbol_table(
        &self,
        mut state: ScanState,
        symbol_strings: &HashMap<u64, String>,
    ) -> Vec<SecretFinding> {
        self.scan_symbol_strings_into(symbol_strings, &mut state.seen, &mut state.findings);
        state.findings
    }

    /// Scan `string_values` (dense_idx → decoded string) for all patterns.
    /// `attribution` maps the same dense_idx to `[(owner_class, field_name)]` referrers;
    /// pass an empty map when attribution is not needed.
    ///
    /// Runs both standalone patterns (value-only) and context patterns (field-name-gated).
    /// Deduplicates by (category, value). Returns findings in scan order.
    pub fn scan(
        &self,
        string_values: &HashMap<u32, String>,
        attribution: &HashMap<u32, Vec<(String, String)>>,
    ) -> Vec<SecretFinding> {
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        let mut findings: Vec<SecretFinding> = Vec::new();
        self.scan_heap_strings_into(string_values, attribution, &mut seen, &mut findings);
        findings
    }

    /// Scan both heap `java.lang.String` instances and JVM symbol table strings
    /// (`STRING_IN_UTF8` records). Symbol table strings include annotation literals
    /// (`@Value("${spring.datasource.url}")`), `@RequestMapping` paths, Spring EL
    /// expressions, and other class-file constant-pool strings that lean-mode redaction
    /// does not zero. Findings from both sources are merged and deduplicated.
    ///
    /// Symbol-table findings have location `[("JVM symbol table", "STRING_IN_UTF8")]`.
    pub fn scan_with_symbol_table(
        &self,
        string_values: &HashMap<u32, String>,
        attribution: &HashMap<u32, Vec<(String, String)>>,
        symbol_strings: &HashMap<u64, String>,
    ) -> Vec<SecretFinding> {
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        let mut findings: Vec<SecretFinding> = Vec::new();
        self.scan_heap_strings_into(string_values, attribution, &mut seen, &mut findings);
        self.scan_symbol_strings_into(symbol_strings, &mut seen, &mut findings);
        findings
    }

    fn scan_heap_strings_into(
        &self,
        string_values: &HashMap<u32, String>,
        attribution: &HashMap<u32, Vec<(String, String)>>,
        seen: &mut HashMap<(String, String), usize>,
        findings: &mut Vec<SecretFinding>,
    ) {
        for (dense_idx, value) in string_values {
            let locations = attribution.get(dense_idx).cloned().unwrap_or_default();

            // I-08: skip common sentinel / non-secret values before pattern matching.
            if is_sentinel_value(value) {
                continue;
            }

            // Standalone patterns: match value alone.
            let mut standalone_hit = false;
            for pattern in &self.standalone {
                if pattern.re.is_match(value) {
                    // High-entropy hex: require Shannon entropy ≥ 3.0 bits/char.
                    // This filters out H2/JVM bitsets which are mostly zeros.
                    if pattern.category == "High-entropy hex secret"
                        && hex_shannon_entropy(value) < 3.0
                    {
                        continue;
                    }
                    // I-07: Credit card numbers must pass Luhn checksum validation.
                    if pattern.category == "Credit card number" && !luhn_check(value) {
                        continue;
                    }
                    // SEC-03: HTTP Basic auth must decode as valid base64 containing ':'.
                    if pattern.category == "HTTP Basic auth header" && !http_basic_has_colon(value)
                    {
                        continue;
                    }
                    standalone_hit = true;
                    let key = (pattern.category.to_owned(), value.clone());
                    // I-09: merge locations into the existing finding rather than dropping.
                    match seen.entry(key) {
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(findings.len());
                            findings.push(SecretFinding {
                                category: pattern.category.to_owned(),
                                value: value.clone(),
                                locations: locations.clone(),
                            });
                        }
                        std::collections::hash_map::Entry::Occupied(e) => {
                            let idx = *e.get();
                            for loc in &locations {
                                if !findings[idx].locations.contains(loc) {
                                    findings[idx].locations.push(loc.clone());
                                }
                            }
                        }
                    }
                }
            }

            // Context patterns: match field name against keyword, then value against value regex.
            let mut context_hit = false;
            if !self.context.is_empty() && !locations.is_empty() {
                for pattern in &self.context {
                    if !pattern.value_re.is_match(value) {
                        continue;
                    }
                    // Check if any referrer field name matches the keyword.
                    let matched_locs: Vec<(String, String)> = locations
                        .iter()
                        .filter(|(_, field)| pattern.keyword_re.is_match(field))
                        .cloned()
                        .collect();
                    if matched_locs.is_empty() {
                        continue;
                    }
                    context_hit = true;
                    let key = (pattern.category.to_owned(), value.clone());
                    // I-09: merge locations into the existing finding rather than dropping.
                    match seen.entry(key) {
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(findings.len());
                            findings.push(SecretFinding {
                                category: pattern.category.to_owned(),
                                value: value.clone(),
                                locations: matched_locs,
                            });
                        }
                        std::collections::hash_map::Entry::Occupied(e) => {
                            let idx = *e.get();
                            for loc in &matched_locs {
                                if !findings[idx].locations.contains(loc) {
                                    findings[idx].locations.push(loc.clone());
                                }
                            }
                        }
                    }
                }
            }

            let any_hit = standalone_hit || context_hit;

            // Credential held under a password/secret/token-like key (Properties,
            // System env, Map entries) or field name; the value need not look like
            // anything on its own.
            // (Skipped when a dedicated rule already reported this value.)
            for (owner, label) in &locations {
                if !any_hit && is_credential_name(label) && is_plausible_credential_value(value) {
                    add_finding(
                        seen,
                        findings,
                        KEYED_CREDENTIAL_CATEGORY,
                        value,
                        vec![(owner.clone(), label.clone())],
                    );
                }
            }

            // Personal data: e-mail addresses, IBANs, unseparated card numbers. The
            // referrer attribution (`Customer.email`) is kept as the location.
            if self.include_pii {
                crate::pii::scan(value, &mut |category, matched| {
                    add_finding(seen, findings, category, &matched, locations.clone());
                });
            }

            // `name=value` credential assignments embedded in larger text: JVM args
            // (`-Ddb.password=...`) and multi-line config / properties / YAML text.
            if !standalone_hit && value.len() <= 1 << 20 {
                for caps in self.assignment_re.captures_iter(value) {
                    let (Some(line), Some(v)) = (caps.get(1), caps.get(2)) else {
                        continue;
                    };
                    if is_plausible_credential_value(v.as_str()) {
                        add_finding(
                            seen,
                            findings,
                            ASSIGNMENT_CATEGORY,
                            line.as_str(),
                            locations.clone(),
                        );
                    }
                }
            }
        }
    }

    /// Scan JVM symbol table strings (`STRING_IN_UTF8` id → text).
    /// Only standalone patterns are applied — there are no field-name referrers.
    fn scan_symbol_strings_into(
        &self,
        symbol_strings: &HashMap<u64, String>,
        seen: &mut HashMap<(String, String), usize>,
        findings: &mut Vec<SecretFinding>,
    ) {
        let symbol_location = vec![("JVM symbol table".to_owned(), "STRING_IN_UTF8".to_owned())];
        for value in symbol_strings.values() {
            for pattern in &self.standalone {
                if pattern.re.is_match(value) {
                    if pattern.category == "High-entropy hex secret"
                        && hex_shannon_entropy(value) < 3.0
                    {
                        continue;
                    }
                    // I-07: Credit card numbers must pass Luhn checksum validation.
                    if pattern.category == "Credit card number" && !luhn_check(value) {
                        continue;
                    }
                    // SEC-03: HTTP Basic auth must decode as valid base64 containing ':'.
                    if pattern.category == "HTTP Basic auth header" && !http_basic_has_colon(value)
                    {
                        continue;
                    }
                    let key = (pattern.category.to_owned(), value.clone());
                    // I-09: merge locations into the existing finding rather than dropping.
                    match seen.entry(key) {
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(findings.len());
                            findings.push(SecretFinding {
                                category: pattern.category.to_owned(),
                                value: value.clone(),
                                locations: symbol_location.clone(),
                            });
                        }
                        std::collections::hash_map::Entry::Occupied(e) => {
                            let idx = *e.get();
                            for loc in &symbol_location {
                                if !findings[idx].locations.contains(loc) {
                                    findings[idx].locations.push(loc.clone());
                                }
                            }
                        }
                    }
                }
            }
            // Personal data in class-file literals (e.g. a default address in the source).
            if self.include_pii {
                crate::pii::scan(value, &mut |category, matched| {
                    add_finding(seen, findings, category, &matched, symbol_location.clone());
                });
            }
        }
    }
}

/// Category for a plausible credential stored under a password-like map key / field name.
const KEYED_CREDENTIAL_CATEGORY: &str = "Credential under password/secret/token key";
/// Category for `name=value` credential assignments found inside larger text.
const ASSIGNMENT_CATEGORY: &str = "Password assignment in text/config";

/// Unanchored, multi-line `<name>password=<value>` (also `:`; optional quotes).
/// Group 1 = the assignment (name through value), group 2 = the value.
const ASSIGNMENT_PATTERN: &str =
    r#"([\w.\-]*(?:password|passwd|pwd)["']?[ \t]*[=:][ \t]*["']?([^\s"',;]{6,}))"#;

/// Insert a finding or merge its locations into an existing (category, value) one.
fn add_finding(
    seen: &mut HashMap<(String, String), usize>,
    findings: &mut Vec<SecretFinding>,
    category: &str,
    value: &str,
    locations: Vec<(String, String)>,
) {
    match seen.entry((category.to_owned(), value.to_owned())) {
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(findings.len());
            findings.push(SecretFinding {
                category: category.to_owned(),
                value: value.to_owned(),
                locations,
            });
        }
        std::collections::hash_map::Entry::Occupied(e) => {
            let idx = *e.get();
            for loc in locations {
                if !findings[idx].locations.contains(&loc) {
                    findings[idx].locations.push(loc);
                }
            }
        }
    }
}

/// True when a map key / field name denotes a credential: after lowercasing and
/// dropping `._- ` separators it ENDS with password/secret/token/apikey/...
/// (`db.password`, `SPRING_DATASOURCE_PASSWORD`, `clientSecret`, `apiKey`).
/// Suffix-only, so `passwordEncoder` or `tokenizer` do not match.
fn is_credential_name(label: &str) -> bool {
    if label.len() > 128 {
        return false;
    }
    let norm: String = label
        .chars()
        .filter(|c| !matches!(c, '.' | '_' | '-' | ' '))
        .flat_map(char::to_lowercase)
        .collect();
    // `PWD` / `OLDPWD` are the shell's working directories, not passwords.
    if matches!(norm.as_str(), "pwd" | "oldpwd") {
        return false;
    }
    const SUFFIXES: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "accesskey",
        "privatekey",
        "credential",
        "credentials",
    ];
    SUFFIXES.iter().any(|s| norm.ends_with(s))
}

/// True when `value` could be a real credential: at least 6 non-space characters,
/// no control characters, and not a placeholder (`${...}`, `changeme`, `****`,
/// `<...>`), boolean, number or the usual sentinel values.
fn is_plausible_credential_value(value: &str) -> bool {
    let v = value.trim();
    if v.chars().filter(|c| !c.is_whitespace()).count() < 6
        || v.chars().count() > 512
        || v.chars().any(char::is_control)
        || is_sentinel_value(v)
    {
        return false;
    }
    if v.contains("${")
        || v.starts_with("#{")
        || v.starts_with("{{")
        || v.starts_with("%{")
        || (v.starts_with('<') && v.ends_with('>'))
        || (v.starts_with('@') && v.ends_with('@'))
    {
        return false;
    }
    // Masked values: only mask characters.
    if v.chars()
        .all(|c| matches!(c, '*' | '#' | 'x' | 'X' | '.' | '-' | '_' | '\u{2022}'))
    {
        return false;
    }
    // Numbers only (ports, timeouts, sizes).
    if v.chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | '+'))
    {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "changeme"
            | "change-me"
            | "change_me"
            | "changeit"
            | "yourpassword"
            | "your-password"
            | "your_password"
            | "required"
            | "optional"
            | "invalid"
            | "incorrect"
            | "expired"
            | "hidden"
            | "masked"
            | "redacted"
            | "encrypted"
            | "password"
            | "secret"
            | "username"
    )
}

/// I-08: true if `value` is a well-known non-secret sentinel that would otherwise
/// trigger broad pattern matches (e.g. `secret=false`, `token=null`).
fn is_sentinel_value(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "null"
            | "none"
            | "false"
            | "true"
            | "n/a"
            | "na"
            | "undefined"
            | "unknown"
            | "(null)"
            | "empty"
    ) || value.is_empty()
}

/// Shannon entropy of a hex string in bits per character (max 4.0 for 16 symbols).
/// Values below ~3.0 are dominated by a single nibble (e.g. all-zero bitsets).
fn hex_shannon_entropy(s: &str) -> f64 {
    let mut counts = [0u32; 16];
    let mut total = 0u32;
    for b in s.bytes() {
        let nibble = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => continue,
        };
        counts[nibble as usize] += 1;
        total += 1;
    }
    if total == 0 {
        return 0.0;
    }
    let n = total as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// SEC-03: Validate that "Basic <b64>" decodes to something with a ':' separator.
/// Rejects non-credential base64 strings like enum names or log messages.
fn http_basic_has_colon(value: &str) -> bool {
    let b64 = value.trim_start_matches("Basic ");
    // base64 alphabet: A-Z a-z 0-9 + / with = padding
    let clean: String = b64
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    // Attempt standard (padded) base64 decode
    let mut decoded = Vec::new();
    let result = (|| -> Option<()> {
        let bytes = clean.as_bytes();
        let mut out = Vec::new();
        let chunks = bytes.chunks(4);
        for chunk in chunks {
            if chunk.len() < 4 {
                break;
            }
            let decode = [
                base64_char(chunk[0])?,
                base64_char(chunk[1])?,
                base64_char(chunk[2])?,
                base64_char(chunk[3])?,
            ];
            out.push((decode[0] << 2) | (decode[1] >> 4));
            if chunk[2] != b'=' {
                out.push((decode[1] << 4) | (decode[2] >> 2));
            }
            if chunk[3] != b'=' {
                out.push((decode[2] << 6) | decode[3]);
            }
        }
        decoded = out;
        Some(())
    })();
    if result.is_none() {
        return false;
    }
    decoded.contains(&b':')
}

fn base64_char(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        b'=' => Some(0),
        _ => None,
    }
}

/// I-07: Luhn algorithm check for credit card numbers.
/// Strips spaces/dashes, then validates using the Luhn checksum.
pub(crate) fn luhn_check(s: &str) -> bool {
    let digits: Vec<u8> = s
        .bytes()
        .filter(|b| b.is_ascii_digit())
        .map(|b| b - b'0')
        .collect();
    if digits.len() < 13 {
        return false;
    }
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| {
            let v = if i % 2 == 1 {
                let v = d * 2;
                if v > 9 { v - 9 } else { v }
            } else {
                d
            };
            v as u32
        })
        .sum();
    sum % 10 == 0
}

/// The PATTERN_SPECS slice (generated from betterleaks.toml) plus EXTRA_PATTERN_SPECS
/// are the single source of truth for both the Rust scanner and the browser JS.
/// The JS page calls `find_secrets()` which uses this directly.
#[cfg(test)]
mod tests {
    use super::*;

    fn scan(values: &[&str]) -> Vec<SecretFinding> {
        let map: HashMap<u32, String> = values
            .iter()
            .enumerate()
            .map(|(i, s)| (i as u32, s.to_string()))
            .collect();
        SecretPatterns::new().scan(&map, &HashMap::new())
    }

    fn has_category(findings: &[SecretFinding], cat: &str) -> bool {
        findings.iter().any(|f| f.category == cat)
    }

    // ── False positives ──────────────────────────────────────────────────────

    #[test]
    fn spring_bean_names_under_map_keys_are_not_secrets() {
        // Spring registers bean names as ConcurrentHashMap keys; the Alibaba rules
        // (keyword `secret|key`, value `[A-Za-z0-9]{30,64}`) used to flag them.
        let names = [
            "standardJacksonObjectMapperBuilderCustomizer",
            "simpleAsyncTaskExecutorBuilder",
            "threadPoolTaskSchedulerBuilder",
            "simpleControllerHandlerAdapter",
            "httpMessageConvertersRestClientCustomizer",
            "MessageDigestCredentialHandler",
        ];
        let map: HashMap<u32, String> = names
            .iter()
            .enumerate()
            .map(|(i, s)| (i as u32, s.to_string()))
            .collect();
        let attribution: HashMap<u32, Vec<(String, String)>> = (0..names.len() as u32)
            .map(|i| {
                let loc = vec![
                    (
                        "java.util.concurrent.ConcurrentHashMap".to_string(),
                        "key".to_string(),
                    ),
                    ("java.util.HashMap".to_string(), "key".to_string()),
                ];
                (i, loc)
            })
            .collect();
        let r = SecretPatterns::new().scan(&map, &attribution);
        assert!(r.is_empty(), "bean names flagged as secrets: {r:?}");
    }

    // ── JDBC URLs ────────────────────────────────────────────────────────────

    #[test]
    fn jdbc_semicolon_password() {
        let r = scan(&["jdbc:h2:mem:petclinic;DB_CLOSE_DELAY=-1;password=petclinic123"]);
        assert!(!r.is_empty(), "expected JDBC match");
        assert_eq!(r[0].category, "JDBC URL with credentials");
        assert!(r[0].value.contains("password=petclinic123"));
    }

    #[test]
    fn jdbc_question_mark_password() {
        let r = scan(&["jdbc:postgresql://host/db?password=hunter2"]);
        assert!(!r.is_empty());
        assert_eq!(r[0].category, "JDBC URL with credentials");
    }

    #[test]
    fn jdbc_passwd_variant() {
        let r = scan(&["jdbc:mysql://host/db;passwd=s3cr3t"]);
        assert!(!r.is_empty());
        assert_eq!(r[0].category, "JDBC URL with credentials");
    }

    #[test]
    fn jdbc_no_password_clean() {
        let r = scan(&["jdbc:h2:mem:petclinic", "jdbc:postgresql://host/db?user=sa"]);
        assert!(r.is_empty(), "plain JDBC URL should not match");
    }

    #[test]
    fn jdbc_control_char_placeholder_is_not_a_password() {
        // StringConcatFactory recipe literals in the symbol table look like
        // `jdbc:...&password=\u{1}` (\u0001 marks a runtime argument slot).
        let r = scan(&[
            "jdbc:postgresql://db/app?user=\u{1}&password=\u{1}",
            "jdbc:mysql://db/app;passwd=\u{1}\u{2}",
        ]);
        assert!(r.is_empty(), "recipe placeholders flagged: {r:?}");
        let r = scan(&["jdbc:postgresql://db/app?user=sa&password=hunter2"]);
        assert!(has_category(&r, "JDBC URL with credentials"));
    }

    // ── Credentials held as key/value pairs ──────────────────────────────────

    fn scan_kv(pairs: &[(&str, &str)]) -> Vec<SecretFinding> {
        let map: HashMap<u32, String> = pairs
            .iter()
            .enumerate()
            .map(|(i, (_, v))| (i as u32, v.to_string()))
            .collect();
        let attribution: HashMap<u32, Vec<(String, String)>> = pairs
            .iter()
            .enumerate()
            .map(|(i, (k, _))| {
                (
                    i as u32,
                    vec![("java.util.Hashtable".into(), k.to_string())],
                )
            })
            .collect();
        SecretPatterns::new().scan(&map, &attribution)
    }

    #[test]
    fn credential_under_password_like_key_is_found() {
        let r = scan_kv(&[
            ("db.password", "s3cr3t-Pa55"),
            ("SPRING_DATASOURCE_PASSWORD", "hunter2hunter2"),
            ("clientSecret", "abcDEF123xyz"),
        ]);
        assert_eq!(r.len(), 3, "{r:?}");
        assert!(r.iter().all(|f| f.category == KEYED_CREDENTIAL_CATEGORY));
        let db = r.iter().find(|f| f.value == "s3cr3t-Pa55").unwrap();
        assert_eq!(db.locations[0].1, "db.password");
    }

    #[test]
    fn placeholders_and_non_credential_keys_are_not_flagged() {
        let r = scan_kv(&[
            ("db.password", "${DB_PASSWORD}"),
            ("db.password", "changeme"),
            ("db.password", "********"),
            ("db.password", "<password>"),
            ("db.password", ""),
            ("db.password", "false"),
            ("db.password", "123456789"),
            ("db.password", "short"),
            ("db.password", "has\u{1}ctl-char"),
            ("PWD", "/home/user/projects"),
            ("OLDPWD", "/home/user"),
            ("db.url", "jdbc-looking-but-not-a-secret"),
            ("passwordEncoder", "bcryptPasswordEncoder"),
            ("key", "standardJacksonObjectMapperBuilderCustomizer"),
        ]);
        assert!(r.is_empty(), "false positives: {r:?}");
    }

    #[test]
    fn keyed_rule_does_not_duplicate_a_dedicated_finding() {
        let tok = "Bearer eyJhbGciOiJSUzI1NiJ9.abcdefghijklmnopqrstuvwxyz";
        let r = scan_kv(&[("bearerToken", tok)]);
        assert_eq!(r.len(), r.iter().filter(|f| f.value == tok).count());
        assert!(
            r.iter().all(|f| f.category != KEYED_CREDENTIAL_CATEGORY),
            "value already reported by a dedicated rule: {r:?}"
        );
    }

    #[test]
    fn password_assignment_in_jvm_arg_and_multiline_config() {
        let r = scan(&[
            "-Ddb.password=Tr0ub4dor&3xyz",
            "spring.datasource.url=jdbc:h2:mem:x\nspring.datasource.password=hunter2hunter2\nserver.port=8080\n",
            "spring.datasource.password: ${DB_PASSWORD}\nother=1",
        ]);
        let vals: Vec<&str> = r
            .iter()
            .filter(|f| f.category == ASSIGNMENT_CATEGORY)
            .map(|f| f.value.as_str())
            .collect();
        assert!(vals.contains(&"-Ddb.password=Tr0ub4dor&3xyz"), "{r:?}");
        assert!(
            vals.contains(&"spring.datasource.password=hunter2hunter2"),
            "{r:?}"
        );
        assert_eq!(vals.len(), 2, "placeholder must not match: {r:?}");
    }

    #[test]
    fn plain_english_after_key_or_token_is_not_a_property_value() {
        // JDK TLS/crypto strings: a space is not an assignment.
        let r = scan(&[
            "key compromise",
            "key wrapping",
            "key unwrapping",
            "token validation",
            "password expired",
            "secret handshake",
        ]);
        assert!(r.is_empty(), "prose flagged: {r:?}");
        let r = scan(&["api.key=Zk39dLmQ81xPq", "token: abcdef123456"]);
        assert!(has_category(&r, "API key property value"), "{r:?}");
        assert!(has_category(&r, "Token property value"), "{r:?}");
    }

    // ── API keys ─────────────────────────────────────────────────────────────

    #[test]
    fn anthropic_key_matches() {
        // betterleaks anthropic-api-key: sk-ant-api03-<93 chars>AA
        let key = format!("sk-ant-api03-{}AA", "a".repeat(93));
        let r = scan(&[&key]);
        assert!(!r.is_empty(), "expected Anthropic key match");
        assert_eq!(r[0].category, "An Anthropic API Key");
    }

    #[test]
    fn huggingface_token_matches() {
        // betterleaks: hf_(?i:[a-z]{34}) — exactly 34 lowercase letters
        let r = scan(&["hf_abcdefghijklmnopqrstuvwxyzabcdefgh"]);
        assert!(!r.is_empty(), "expected HuggingFace token match");
        assert_eq!(r[0].category, "A Hugging Face Access token");
    }

    #[test]
    fn aws_access_key_matches() {
        let r = scan(&["AKIAIOSFODNN7EXAMPLE"]);
        assert!(!r.is_empty());
        assert_eq!(
            r[0].category,
            "An AWS access key ID paired with a secret access key"
        );
    }

    #[test]
    fn aws_key_wrong_prefix() {
        let r = scan(&["AXIAIOSFODNN7EXAMPLE"]);
        assert!(r.is_empty());
    }

    // ── Bearer tokens ────────────────────────────────────────────────────────

    #[test]
    fn bearer_token_matches() {
        let r = scan(&["Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload"]);
        assert!(!r.is_empty());
        assert_eq!(r[0].category, "Bearer token");
    }

    #[test]
    fn bearer_token_too_short() {
        let r = scan(&["Bearer short"]);
        assert!(r.is_empty());
    }

    // ── Credit cards ─────────────────────────────────────────────────────────

    #[test]
    fn credit_card_space_separated() {
        let r = scan(&["4111 1111 1111 1111"]);
        assert!(!r.is_empty());
        assert_eq!(r[0].category, "Credit card number");
    }

    #[test]
    fn credit_card_dash_separated() {
        let r = scan(&["4111-1111-1111-1111"]);
        assert!(!r.is_empty());
        assert_eq!(r[0].category, "Credit card number");
    }

    #[test]
    fn credit_card_no_separator() {
        // Valid Luhn + known issuer prefix (Visa/Mastercard/Amex), unseparated: found.
        for card in ["4111111111111111", "5555555555554444", "378282246310005"] {
            let r = scan(&[card]);
            assert!(
                r.iter().any(|f| f.category == "Payment card number"),
                "{card} must be reported: {r:?}"
            );
        }
        // Random 16-digit numbers, non-Luhn, and ids inside longer digit runs are not.
        for s in [
            "1234567890123456",
            "4111111111111112",
            "99994111111111111111",
            "order-4111111111111111",
        ] {
            let r = scan(&[s]);
            assert!(
                !r.iter().any(|f| f.category == "Payment card number"),
                "{s:?} must not be reported: {r:?}"
            );
        }
    }

    #[test]
    fn personal_data_can_be_excluded_and_is_grouped() {
        let map: HashMap<u32, String> = [
            (0u32, "jane.doe@example.com".to_string()),
            (1, "4111-1111-1111-1111".to_string()),
        ]
        .into();
        let attribution: HashMap<u32, Vec<(String, String)>> = [(
            0u32,
            vec![("shop.Customer".to_string(), "email".to_string())],
        )]
        .into();
        let all = SecretPatterns::new().scan(&map, &attribution);
        let email = all.iter().find(|f| f.category == "Email address").unwrap();
        assert_eq!(email.group(), FindingGroup::PersonalData);
        assert_eq!(email.locations, [("shop.Customer".into(), "email".into())]);
        assert!(all.iter().any(|f| f.category == "Credit card number"));
        let creds = SecretPatterns::with_personal_data(false).scan(&map, &attribution);
        assert!(creds.is_empty(), "PII must be excluded: {creds:?}");
    }

    #[test]
    fn credit_card_luhn_reject() {
        // I-07: regex-matching number that fails Luhn checksum must be rejected.
        let r = scan(&["4111 1111 1111 1112"]);
        assert!(r.is_empty(), "invalid Luhn should be filtered out");
    }

    // ── PEM headers ──────────────────────────────────────────────────────────

    #[test]
    fn pem_private_key() {
        // betterleaks private-key pattern requires the full PEM block, not just the header.
        // For heap strings the header alone is what's stored; check it's found by our
        // EXTRA_PATTERN_SPECS fallback (Private key / certificate).
        let r = scan(&["-----BEGIN RSA PRIVATE KEY-----"]);
        // May match either betterleaks or extra patterns
        assert!(!r.is_empty(), "expected PEM header match");
    }

    #[test]
    fn pem_ec_key() {
        let r = scan(&["-----BEGIN EC PRIVATE KEY-----"]);
        assert!(!r.is_empty(), "expected EC PEM header match");
    }

    // ── Password property values ─────────────────────────────────────────────

    #[test]
    fn password_equals() {
        // The generic-password rule is excluded (conf=low, noisy on heap strings).
        // A different rule still matches the `password=` key pattern.
        let r = scan(&["password=hunter2abc"]);
        assert!(
            !r.is_empty(),
            "expected at least one finding for password= pattern"
        );
    }

    #[test]
    fn password_colon() {
        let r = scan(&["Password: secretvalue"]);
        assert!(!r.is_empty());
    }

    #[test]
    fn password_too_short() {
        // generic-password requires at least 5 chars after the separator
        let r = scan(&["password=abc"]);
        assert!(r.is_empty());
    }

    // ── Deduplication ────────────────────────────────────────────────────────

    #[test]
    fn deduplicates_same_value() {
        // Same string appears twice in the map under different dense indices.
        let aws_key = "AKIAIOSFODNN7EXAMPLE";
        let map: HashMap<u32, String> =
            [(0u32, aws_key.to_string()), (1u32, aws_key.to_string())].into();
        let findings = SecretPatterns::new().scan(&map, &HashMap::new());
        assert_eq!(findings.len(), 1, "duplicate values should be deduplicated");
    }

    // ── Clean strings ────────────────────────────────────────────────────────

    #[test]
    fn clean_strings_no_findings() {
        let r = scan(&[
            "Hello, World!",
            "java.lang.String",
            "SELECT * FROM users",
            "http://example.com",
            "jdbc:h2:mem:test",
            "2024-01-01",
        ]);
        assert!(r.is_empty(), "no secrets in clean strings");
    }

    // ── Multiple matches in one scan ─────────────────────────────────────────

    #[test]
    fn multiple_secret_types() {
        let r = scan(&[
            "AKIAIOSFODNN7EXAMPLE",
            "jdbc:h2:mem:db;password=petclinic123",
            "not a secret",
        ]);
        assert!(has_category(
            &r,
            "An AWS access key ID paired with a secret access key"
        ));
        assert!(has_category(&r, "JDBC URL with credentials"));
        assert_eq!(r.len(), 2);
    }

    // ── GitHub tokens ─────────────────────────────────────────────────────────

    #[test]
    fn github_pat_classic() {
        let r = scan(&["ghp_FAKE000000000000000000000000000000XX"]);
        assert!(has_category(&r, "A GitHub Personal Access Token"));
    }

    #[test]
    fn github_app_token() {
        let r = scan(&["ghs_FAKE000000000000000000000000000000XX"]);
        assert!(has_category(&r, "A GitHub App Token"));
    }

    // ── Google API keys ───────────────────────────────────────────────────────

    #[test]
    fn google_api_key() {
        let r = scan(&["AIzaFAKE00000000000000000000000000000XX"]);
        assert!(has_category(&r, "A GCP API key"));
    }

    // ── Slack tokens ─────────────────────────────────────────────────────────

    #[test]
    fn slack_bot_token() {
        // betterleaks xoxb-{10,13}-{10,13}...
        let r = scan(&["xoxb-1234567890-1234567890-aaaaaaaaaaaaaaaaaaaaaaaa"]);
        assert!(has_category(&r, "A Slack Bot token"));
    }

    #[test]
    fn slack_user_token() {
        // betterleaks: xox[pe](?:-[0-9]{10,13}){3}-[a-zA-Z0-9-]{28,34}
        let token = "xoxp-1234567890-1234567890-1234567890-abcdefghijklmnopqrstuvwxyz12";
        let r = scan(&[token]);
        assert!(
            has_category(&r, "Found a Slack User token"),
            "findings: {r:?}"
        );
    }

    // ── High-entropy hex ─────────────────────────────────────────────────────

    #[test]
    fn high_entropy_hex_secret() {
        let r = scan(&["a3f1b2c4d5e6f7a8b9c0d1e2f3a4b5c6"]);
        assert!(has_category(&r, "High-entropy hex secret"));
    }

    #[test]
    fn short_hex_not_flagged() {
        let r = scan(&["deadbeef"]);
        assert!(!has_category(&r, "High-entropy hex secret"));
    }

    // ── Connection URLs ──────────────────────────────────────────────────────

    #[test]
    fn postgres_url_with_password() {
        let r = scan(&["postgresql://admin:s3cr3t@db.example.com/mydb"]);
        assert!(
            has_category(&r, "PostgreSQL connection URL"),
            "findings: {r:?}"
        );
    }

    #[test]
    fn mysql_url_with_password() {
        let r = scan(&["mysql://root:hunter2@localhost/app"]);
        assert!(has_category(&r, "MySQL connection URL"), "findings: {r:?}");
    }

    #[test]
    fn mongodb_url_with_password() {
        let r = scan(&["mongodb://user:pass1234@mongo.internal:27017/dbname"]);
        assert!(
            has_category(&r, "MongoDB connection URL"),
            "findings: {r:?}"
        );
    }

    #[test]
    fn redis_url_with_password() {
        let r = scan(&["redis://:secretpassword@redis.internal:6379/0"]);
        assert!(has_category(&r, "Redis connection URL"), "findings: {r:?}");
    }

    #[test]
    fn amqp_url_with_password() {
        let r = scan(&["amqp://guest:guest123@rabbitmq.internal:5672/vhost"]);
        assert!(
            has_category(&r, "AMQP/RabbitMQ connection URL"),
            "findings: {r:?}"
        );
    }

    #[test]
    fn http_url_no_credentials_clean() {
        let r = scan(&[
            "https://example.com/api/v1/users",
            "http://localhost:8080/health",
        ]);
        assert!(!has_category(&r, "HTTP URL with embedded credentials"));
    }

    // ── JWT tokens ───────────────────────────────────────────────────────────

    #[test]
    fn jwt_token_matches() {
        let r = scan(&[
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        ]);
        assert!(has_category(&r, "JWT token"), "findings: {r:?}");
    }

    // ── HTTP Basic auth ──────────────────────────────────────────────────────

    #[test]
    fn http_basic_auth_matches() {
        let r = scan(&["Basic dXNlcjpwYXNzd29yZA=="]);
        assert!(
            has_category(&r, "HTTP Basic auth header"),
            "findings: {r:?}"
        );
    }

    #[test]
    fn http_basic_auth_too_short() {
        let r = scan(&["Basic dXNlcg=="]);
        assert!(!has_category(&r, "HTTP Basic auth header"));
    }

    // ── URL query parameters ─────────────────────────────────────────────────

    #[test]
    fn url_with_api_key_param() {
        let r = scan(&["https://api.example.com/data?api_key=abc123def456xyz"]);
        assert!(
            has_category(&r, "URL with API key param"),
            "findings: {r:?}"
        );
    }

    #[test]
    fn url_with_password_param() {
        let r = scan(&["https://example.com/login?username=admin&password=supersecret"]);
        assert!(
            has_category(&r, "URL with credential param"),
            "findings: {r:?}"
        );
    }

    // ── Spring Security password encoding ────────────────────────────────────

    #[test]
    fn spring_noop_password() {
        let r = scan(&["{noop}myplaintextpassword"]);
        assert!(
            has_category(&r, "Spring Security plaintext password"),
            "findings: {r:?}"
        );
    }

    #[test]
    fn spring_bcrypt_password() {
        let r = scan(&["{bcrypt}$2a$10$EixZaYVK1fsbw1ZfbX3OXePaWxn96p36WQoeG6Lruj3vjPGga31lW"]);
        assert!(
            has_category(&r, "Spring Security encoded password"),
            "findings: {r:?}"
        );
    }

    #[test]
    fn spring_noop_too_short() {
        // {noop} alone with empty value shouldn't match
        let r = scan(&["{noop}"]);
        assert!(!has_category(&r, "Spring Security plaintext password"));
    }

    // ── Symbol table scanning ─────────────────────────────────────────────────

    fn scan_sym(values: &[(&str, &str)]) -> Vec<SecretFinding> {
        let map: HashMap<u64, String> = values
            .iter()
            .enumerate()
            .map(|(i, (_, s))| (i as u64, s.to_string()))
            .collect();
        SecretPatterns::new().scan_with_symbol_table(&HashMap::new(), &HashMap::new(), &map)
    }

    #[test]
    fn symbol_table_jdbc_url_found() {
        let r = scan_sym(&[("", "jdbc:postgresql://host/db?password=s3cr3t")]);
        assert!(!r.is_empty(), "expected JDBC match in symbol strings");
        assert_eq!(r[0].category, "JDBC URL with credentials");
        assert_eq!(
            r[0].locations,
            vec![("JVM symbol table".to_owned(), "STRING_IN_UTF8".to_owned())]
        );
    }

    #[test]
    fn symbol_table_heap_string_deduplication() {
        // Same secret appears in both heap strings and symbol table — must appear exactly once.
        let heap: HashMap<u32, String> = [(0u32, "AKIAIOSFODNN7EXAMPLE".to_owned())].into();
        let sym: HashMap<u64, String> = [(0u64, "AKIAIOSFODNN7EXAMPLE".to_owned())].into();
        let findings = SecretPatterns::new().scan_with_symbol_table(&heap, &HashMap::new(), &sym);
        assert_eq!(
            findings.len(),
            1,
            "duplicate across sources must be deduplicated; got {findings:?}"
        );
    }

    #[test]
    fn symbol_table_email_literal_found_unless_pii_excluded() {
        let sym: HashMap<u64, String> = [(1u64, "admin@corp-shop.me".to_string())].into();
        let r =
            SecretPatterns::new().scan_with_symbol_table(&HashMap::new(), &HashMap::new(), &sym);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].category, "Email address");
        assert_eq!(
            r[0].locations,
            [("JVM symbol table".to_string(), "STRING_IN_UTF8".to_string())]
        );
        let none = SecretPatterns::with_personal_data(false).scan_with_symbol_table(
            &HashMap::new(),
            &HashMap::new(),
            &sym,
        );
        assert!(none.is_empty(), "{none:?}");
    }

    #[test]
    fn symbol_table_clean_class_names_not_flagged() {
        // Class and method names from a real dump — must not match any secret pattern.
        let r = scan_sym(&[
            ("", "java/lang/String"),
            ("", "()Ljava/util/List;"),
            (
                "",
                "org/springframework/boot/autoconfigure/SpringBootApplication",
            ),
            ("", "getOwners"),
        ]);
        assert!(
            r.is_empty(),
            "structural names must not produce findings; got {r:?}"
        );
    }

    #[test]
    fn symbol_table_pem_header_found() {
        let r = scan_sym(&[("", "-----BEGIN RSA PRIVATE KEY-----")]);
        assert!(!r.is_empty(), "PEM header in symbol table must be flagged");
    }

    // ── Integration: real Spring PetClinic fixture ────────────────────────────
    // Skipped automatically when the fixture is absent (CI before gen-spring-fixture.sh runs).

    #[test]
    fn spring_petclinic_fixture_contains_secrets() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("docs/samples/spring-petclinic-h2-ai.hprof.gz");
        if !fixture.exists() {
            eprintln!("SKIP: fixture not found at {}", fixture.display());
            return;
        }

        let source = crate::HprofSource::path(fixture.to_string_lossy().into_owned());
        let cache = crate::query::run::ReplCache::build(&source, true).expect("ReplCache::build");
        let string_values = cache.build_string_values().expect("build_string_values");

        let findings = SecretPatterns::new().scan_with_symbol_table(
            &string_values,
            &std::collections::HashMap::new(),
            &cache.p1.strings,
        );

        let categories: std::collections::HashSet<&str> =
            findings.iter().map(|f| f.category.as_str()).collect();

        assert!(
            categories.contains("JDBC URL with credentials"),
            "expected to find the JDBC URL with password; findings: {findings:?}"
        );
        // The fixture contains a sk-demo-... key; betterleaks has no generic sk- rule,
        // but our EXTRA_PATTERN_SPECS Password/JDBC patterns should still fire.
        // We only assert the JDBC finding here since we removed the generic sk- pattern.

        let jdbc = findings
            .iter()
            .find(|f| f.category == "JDBC URL with credentials")
            .unwrap();
        assert!(
            jdbc.value.contains("password=petclinic123"),
            "JDBC value unexpected: {}",
            jdbc.value
        );
    }
}

//! Access tokens in text a hook is about to send.
//!
//! Only shapes their issuers gave a mark of their own, with a body no
//! ordinary word has: a mark that stands in a sentence, a variable's name
//! (`npm_config_registry`) or a placeholder (`sk-your-key`) is left as it is.
//! A password or a key without a mark cannot be told from other text.
//!
//! One pass over the bytes, without regular expressions: hooks run on every
//! prompt and tool call, each in a new process that would compile them again.

pub(super) const MASK: &str = "[redacted-credential]";

/// What has to follow a token's mark.
#[derive(Clone, Copy)]
enum Body {
    /// At least this many letters and digits in one run.
    Run(usize),
    /// At least this many letters, digits, `-` and `_`, a digit among them.
    Mixed(usize),
    /// A run of 16 letters and digits with both in it, or 40 characters of
    /// all kinds: `sk-` also begins names of several short words.
    Secret,
    /// Exactly 16 capitals and digits.
    AwsId,
}

struct Shape {
    mark: &'static str,
    body: Body,
    /// The mark is long or odd enough to count in the middle of a word.
    anywhere: bool,
}

const fn shape(mark: &'static str, body: Body, anywhere: bool) -> Shape {
    Shape {
        mark,
        body,
        anywhere,
    }
}

/// The first shape that fits counts, so a longer mark stands before a
/// shorter one it begins with.
const SHAPES: &[Shape] = &[
    shape("sk-ant-", Body::Mixed(20), true),
    shape("sk-", Body::Secret, false),
    shape("sk_live_", Body::Run(10), true),
    shape("sk_test_", Body::Run(10), true),
    shape("rk_live_", Body::Run(10), true),
    shape("rk_test_", Body::Run(10), true),
    shape("whsec_", Body::Run(20), true),
    shape("ghp_", Body::Run(20), true),
    shape("gho_", Body::Run(20), true),
    shape("ghu_", Body::Run(20), true),
    shape("ghs_", Body::Run(20), true),
    shape("ghr_", Body::Run(20), true),
    shape("github_pat_", Body::Run(20), true),
    shape("glpat-", Body::Mixed(20), true),
    shape("npm_", Body::Run(30), true),
    shape("hf_", Body::Run(30), false),
    shape("AIza", Body::Mixed(30), false),
    shape("AKIA", Body::AwsId, false),
    shape("ASIA", Body::AwsId, false),
    shape("xoxa-", Body::Mixed(10), false),
    shape("xoxb-", Body::Mixed(10), false),
    shape("xoxe-", Body::Mixed(10), false),
    shape("xoxo-", Body::Mixed(10), false),
    shape("xoxp-", Body::Mixed(10), false),
    shape("xoxr-", Body::Mixed(10), false),
    shape("xoxs-", Body::Mixed(10), false),
    shape("xapp-", Body::Mixed(20), false),
];

/// `text` with its access tokens and private keys replaced by [`MASK`].
pub(super) fn mask_access_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut kept = 0;
    let mut at = 0;
    // The end of the word `at` is in, found once for each word: a long word
    // may hold many beginnings of tokens.
    let mut word_end = 0;
    while at < bytes.len() {
        if at >= word_end {
            word_end = at + run(&bytes[at..], is_word);
        }
        // Tokens are ASCII from end to end, so both ends are character
        // boundaries of `text`.
        match token_end(bytes, at, word_end) {
            Some(end) => {
                out.push_str(&text[kept..at]);
                out.push_str(MASK);
                kept = end;
                at = end;
            }
            None => at += 1,
        }
    }
    if kept == 0 {
        return text.to_string();
    }
    out.push_str(&text[kept..]);
    out
}

/// Where the token that begins at `at`, in a word up to `word_end`, ends.
fn token_end(bytes: &[u8], at: usize, word_end: usize) -> Option<usize> {
    let rest = &bytes[at..];
    match rest[0] {
        b'-' => return private_key(rest).map(|len| at + len),
        b'e' => {
            return (rest.starts_with(b"eyJ") && begins_word(bytes, at))
                .then(|| jwt(bytes, at, word_end))
                .flatten()
        }
        b's' | b'r' | b'w' | b'g' | b'n' | b'h' | b'A' | b'x' => {}
        _ => return None,
    }
    SHAPES
        .iter()
        .filter(|shape| rest.starts_with(shape.mark.as_bytes()))
        .filter(|shape| shape.anywhere || begins_word(bytes, at))
        .find_map(|shape| {
            let begin = at + shape.mark.len();
            body_len(&bytes[begin..word_end], shape.body).map(|len| begin + len)
        })
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn run(bytes: &[u8], of: impl Fn(u8) -> bool) -> usize {
    bytes
        .iter()
        .position(|byte| !of(*byte))
        .unwrap_or(bytes.len())
}

/// How far `word`, what follows a mark, is the token's.
fn body_len(word: &[u8], body: Body) -> Option<usize> {
    // What a token is known by stands near its beginning.
    let first = &word[..word.len().min(256)];
    let letters = run(first, |byte| byte.is_ascii_alphanumeric());
    let fits = match body {
        Body::Run(least) => letters >= least,
        Body::Mixed(least) => first.len() >= least && first.iter().any(u8::is_ascii_digit),
        Body::Secret => {
            let mixed = |part: &[u8]| {
                part.iter().any(u8::is_ascii_digit) && part.iter().any(u8::is_ascii_alphabetic)
            };
            first
                .split(|byte| matches!(byte, b'-' | b'_'))
                .any(|part| part.len() >= 16 && mixed(part))
                || (first.len() >= 40
                    && mixed(first)
                    && first.iter().any(u8::is_ascii_uppercase)
                    && first.iter().any(u8::is_ascii_lowercase))
        }
        Body::AwsId => {
            return (letters == 16
                && first[..16]
                    .iter()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()))
            .then_some(16);
        }
    };
    fits.then_some(word.len())
}

/// Whether a word can begin at `at`. In text that was written as JSON, as a
/// URL or for a terminal, the character before it may be the end of an
/// escape: `\n`, `%3D`, `ESC[31m`.
fn begins_word(bytes: &[u8], at: usize) -> bool {
    let before = &bytes[..at];
    match before {
        [] => true,
        [.., last] if !last.is_ascii_alphanumeric() => true,
        [.., b'\\', b'n' | b'r' | b't'] => true,
        [.., b'%', a, b] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => true,
        [codes @ .., b'm'] => {
            let digits = codes
                .iter()
                .rev()
                .take_while(|byte| byte.is_ascii_digit() || **byte == b';')
                .count();
            codes[..codes.len() - digits].ends_with(b"\x1b[")
        }
        _ => false,
    }
}

/// A JSON web token: a header that begins as `{"` does in base64url, and at
/// least one more part. The signature may be missing or cut off.
fn jwt(bytes: &[u8], at: usize, header_end: usize) -> Option<usize> {
    if header_end - at < 13 || bytes.get(header_end) != Some(&b'.') {
        return None;
    }
    let payload = &bytes[header_end + 1..];
    if run(&payload[..payload.len().min(10)], is_word) < 10 {
        return None;
    }
    let mut end = header_end + 1 + run(payload, is_word);
    while bytes.get(end) == Some(&b'.') {
        match run(&bytes[end + 1..], is_word) {
            0 => break,
            part => end += 1 + part,
        }
    }
    Some(end)
}

const BEGIN: &[u8] = b"-----BEGIN ";
const END: &[u8] = b"-----END ";
const DASHES: &[u8] = b"-----";

fn find(bytes: &[u8], what: &[u8]) -> Option<usize> {
    bytes.windows(what.len()).position(|part| part == what)
}

/// The length of a `-----BEGIN … PRIVATE KEY…-----` line's title and dashes.
fn key_line(bytes: &[u8], opening: &[u8]) -> Option<usize> {
    let title = bytes.strip_prefix(opening)?;
    let len = run(title, |byte| {
        byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b' '
    });
    find(&title[..len], b"PRIVATE KEY")?;
    title[len..]
        .starts_with(DASHES)
        .then_some(opening.len() + len + DASHES.len())
}

/// A private key block: up to its last line, or, where that is missing, as
/// far as key material goes. Its first and last line without a key between
/// them are words about keys.
fn private_key(bytes: &[u8]) -> Option<usize> {
    let opened = key_line(bytes, BEGIN)?;
    let body = &bytes[opened..];
    let closing =
        find(body, DASHES).and_then(|at| key_line(&body[at..], END).map(|len| (at, at + len)));
    if let Some((inner, end)) = closing {
        return has_key_material(&body[..inner]).then_some(opened + end);
    }
    let mut end = 0;
    let mut at = 0;
    while at < body.len() {
        let gap = gap_len(&body[at..]);
        let word = run(&body[at + gap..], is_base64);
        let line = &body[at + gap..at + gap + word];
        // Only the last line of a key is short, and it is no word.
        let last = word < 40;
        let ends_a_key = end > 0
            && gap > 0
            && line
                .iter()
                .any(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'/' | b'='));
        if last && !ends_a_key {
            // Before the first line of a key may stand what it is encrypted
            // with (`Proc-Type: 4,ENCRYPTED`).
            let header = header_line(&body[at + gap..]);
            if end > 0 || header == 0 {
                break;
            }
            at += gap + header;
            continue;
        }
        at += gap + word;
        end = at;
        if last {
            break;
        }
    }
    (end > 0).then_some(opened + end)
}

fn is_base64(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
}

fn has_key_material(bytes: &[u8]) -> bool {
    bytes
        .split(|byte| !is_base64(*byte))
        .any(|part| part.len() >= 32)
}

/// What may stand between two lines of a key: line breaks, also as they are
/// written in JSON, indents, quotes and the marks of a quoted or added line.
fn gap_len(bytes: &[u8]) -> usize {
    let mut len = 0;
    loop {
        match &bytes[len..] {
            [b'\\', b'n' | b'r' | b't', ..] => len += 2,
            [b' ' | b'\n' | b'\r' | b'\t' | b'"' | b'\'' | b'`' | b'>' | b',', ..] => len += 1,
            _ => return len,
        }
    }
}

fn header_line(bytes: &[u8]) -> usize {
    [&b"Proc-Type: "[..], b"DEK-Info: "]
        .iter()
        .find(|name| bytes.starts_with(name))
        .map_or(0, |name| {
            name.len()
                + run(&bytes[name.len()..], |byte| {
                    byte.is_ascii_graphic() && byte != b'\\'
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Letters and digits in the order no word has them; made here, no key.
    fn made(len: usize) -> String {
        "a7Kq2Zr9Xw4Tb6Lm3Vc8Nd5Hf1Jg0Ps"
            .chars()
            .cycle()
            .take(len)
            .collect()
    }

    fn tokens() -> Vec<String> {
        let caps = made(64).to_uppercase();
        vec![
            format!(
                "{}{}",
                "sk-ant-",
                format_args!("api03-{}-{}_AA", made(40), made(30))
            ),
            format!("{}{}", "sk-", made(48)),
            format!(
                "{}{}",
                "sk-",
                format_args!("proj-{}_{}-{}", made(30), made(9), made(40))
            ),
            format!(
                "{}{}",
                "sk-",
                format_args!("or-v1-{}", "0123456789abcdef".repeat(4))
            ),
            format!("{}{}", "sk_live_", made(24)),
            format!("{}{}", "rk_live_", made(24)),
            format!("{}{}", "sk_test_", made(24)),
            format!("{}{}", "whsec_", made(32)),
            format!("{}{}", "ghp_", made(36)),
            format!("{}{}", "gho_", made(36)),
            format!("{}{}", "ghu_", made(36)),
            format!("{}{}", "ghs_", made(36)),
            format!("{}{}", "ghr_", made(36)),
            format!(
                "{}{}",
                "github_pat_",
                format_args!("{}_{}", made(22), made(59))
            ),
            format!("{}{}", "glpat-", made(20)),
            format!("{}{}", "npm_", made(36)),
            format!("{}{}", "hf_", made(34)),
            format!("{}{}", "AIza", made(35)),
            format!("{}{}", "AKIA", &caps[..16]),
            format!("{}{}", "ASIA", &caps[..16]),
            format!("{}{}", "xoxb-", format_args!("123456789012-{}", made(24))),
            format!("{}{}", "xoxp-", format_args!("123456789012-{}", made(24))),
            format!("{}{}", "xapp-", format_args!("1-A0123-{}", made(24))),
            format!("eyJ{}.eyJ{}.{}", made(20), made(40), made(43)),
            format!("eyJ{}.eyJ{}", made(20), made(40)),
        ]
    }

    fn private_key_block(line_break: &str) -> String {
        let title = format!("{} {}", "RSA PRIVATE", "KEY");
        [
            format!("-----BEGIN {title}-----"),
            made(64),
            made(64),
            format!("{}==", made(22)),
            format!("-----END {title}-----"),
        ]
        .join(line_break)
    }

    #[test]
    fn each_token_is_masked_wherever_it_stands() {
        for token in tokens() {
            for (before, after) in [
                ("", ""),
                ("use ", " for this"),
                ("KEY=", "\nNEXT=1"),
                ("{\"key\":\"", "\"}"),
                ("Bearer ", "."),
                ("https://x:", "@example.invalid/a.git"),
                ("line\\n", "\\nline"),
                ("?token%3D", "&b=1"),
                ("\u{1b}[1;31m", "\u{1b}[0m"),
                ("Schlüssel „", "“ für später"),
                ("(", ")"),
                ("`", "`"),
            ] {
                assert_eq!(
                    mask_access_tokens(&format!("{before}{token}{after}")),
                    format!("{before}{MASK}{after}"),
                    "{token} after {before:?}"
                );
            }
        }
    }

    #[test]
    fn several_tokens_in_one_text_are_all_masked_and_masking_again_changes_nothing() {
        let tokens = tokens();
        let once = mask_access_tokens(&tokens.join(", "));
        assert_eq!(once, vec![MASK; tokens.len()].join(", "));
        assert_eq!(mask_access_tokens(&once), once);
    }

    #[test]
    fn a_private_key_is_masked_with_its_lines() {
        for line_break in ["\n", "\r\n", "\\n", " ", "\n    ", "\n> ", "\n+"] {
            let block = private_key_block(line_break);
            assert_eq!(
                mask_access_tokens(&format!("here: {block} thanks")),
                format!("here: {MASK} thanks"),
                "{line_break:?}"
            );
        }
        // The end of the block is missing: the key's lines go, the words stay.
        for line_break in ["\n", "\r\n", "\\n", " ", "\n    ", "\n> "] {
            let block = private_key_block(line_break);
            let cut = &block[..block.find("-----END").unwrap() - line_break.len()];
            assert_eq!(
                mask_access_tokens(&format!("{cut}\n\nPlease rotate it")),
                format!("{MASK}\n\nPlease rotate it"),
                "{line_break:?}"
            );
            let inside_a_line = &block[..block.len() / 2];
            assert_eq!(mask_access_tokens(inside_a_line), MASK, "{line_break:?}");
        }
        let encrypted = private_key_block("\n").replacen(
            "-----\n",
            "-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0011AA\n\n",
            1,
        );
        assert_eq!(mask_access_tokens(&encrypted), MASK);
        let cut = &encrypted[..encrypted.find("-----END").unwrap()];
        assert_eq!(mask_access_tokens(cut), format!("{MASK}\n"));
    }

    #[test]
    fn ordinary_writing_is_left_as_it_is() {
        let key = "PRIVATE KEY";
        for text in [
            "",
            "no secrets 123456",
            "Größe ändern – später",
            "the sk- prefix, sk-ant- and ghp_ are marks of keys",
            "sk-ant-your-key-here",
            "sk-your-api-key-goes-here-please",
            "sk-1234-fix-the-login-page-for-guests",
            "class=\"sk-fading-circle sk-circle12 sk-child\"",
            "task-1234567890abcdef and disk-1234567890abcdef",
            "npm_config_registry npm_package_version npm_lifecycle_event",
            "gho_some_function_name_that_is_long",
            "sk_live_key_goes_here and rk_live_",
            "AKIA and ASIAN markets, ASIA-PACIFIC, AKIAIOSFODNN",
            "xoxo-love and xoxb-your-token",
            "eyJhbGciOi is how a token begins. eyJhbGciOiJIUzI1NiJ9 too",
            "hf_hub_download and hf_transformers",
            "a1b2c3d4e5f60718293a4b5c6d7e8f9001122334",
            "550e8400-e29b-41d4-a716-446655440000",
            "--------------- BEGIN -----",
        ] {
            assert_eq!(mask_access_tokens(text), text);
        }
        for text in [
            format!("search for -----BEGIN {key}----- in the repository and list the files"),
            format!("-----BEGIN {key}-----\n...\n-----END {key}-----"),
            format!(
                "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----",
                made(64)
            ),
        ] {
            assert_eq!(mask_access_tokens(&text), text);
        }
    }

    /// The longest text a hook reads (a whole conversation) takes no time
    /// that is felt, also one made of beginnings of tokens.
    #[test]
    fn a_long_text_is_read_in_one_pass() {
        let started = std::time::Instant::now();
        for part in ["sk-ant-", "eyJ-", "-----BEGIN ", "ghp_ word ", "sk-a-b-"] {
            let text = part.repeat(400_000 / part.len());
            assert_eq!(mask_access_tokens(&text), text);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }
}

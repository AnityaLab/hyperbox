//! Merges adjacent RFC 2047 encoded-words of the same charset in the top-level header block
//! before `mail-parser` decodes them.
//!
//! `mail-parser` decodes each encoded-word into a `String` on its own. Some mailers (such as
//! `.NET`'s `System.Net.Mail`) wrap UTF-8 `Q`- or `B`-encoded headers at byte boundaries rather
//! than character boundaries, splitting a multi-byte UTF-8 character across two adjacent
//! encoded-words (`...=CF?= =?utf-8?Q?=84...`). Decoding each word separately turns the split
//! character into U+FFFD replacement characters. Joining the raw decoded bytes of adjacent
//! same-charset encoded-words into one `B`-encoded word preserves every multi-byte character
//! across the boundary while keeping non-adjacent words and differing charsets untouched.

use std::borrow::Cow;

/// Returns `raw` with adjacent same-charset RFC 2047 encoded-words in the top-level header block
/// merged into one `B`-encoded word. Borrows `raw` with no allocation when nothing needs merging.
pub(crate) fn merge_encoded_words(raw: &[u8]) -> Cow<'_, [u8]> {
    let header_end = header_block_end(raw);
    let header = &raw[..header_end];
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0;
    let mut i = 0;

    while let Some(rel) = find_encoded_start(&header[i..]) {
        let start = i + rel;
        let Some(first) = parse_word(&header[start..]) else {
            i = start + 2;
            continue;
        };
        let mut end = start + first.len;
        let mut combined = first.bytes;
        let mut merged = 1usize;

        loop {
            let ws = skip_fws(&header[end..]);
            let next_start = end + ws;
            let Some(next) = parse_word(&header[next_start..]) else {
                break;
            };
            if !next.base_charset.eq_ignore_ascii_case(first.base_charset) {
                break;
            }
            combined.extend_from_slice(&next.bytes);
            end = next_start + next.len;
            merged += 1;
        }

        if merged >= 2 {
            let buf = out.get_or_insert_with(|| Vec::with_capacity(raw.len()));
            buf.extend_from_slice(&raw[copied..start]);
            buf.extend_from_slice(b"=?");
            buf.extend_from_slice(first.charset);
            buf.extend_from_slice(b"?B?");
            encode_base64(&combined, buf);
            buf.extend_from_slice(b"?=");
            copied = end;
        }
        i = end;
    }

    match out {
        Some(mut buf) => {
            buf.extend_from_slice(&raw[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(raw),
    }
}

/// Byte offset where the top-level RFC 5322 header block ends (at the first blank line, or
/// `raw.len()` for header-only inputs).
fn header_block_end(raw: &[u8]) -> usize {
    let mut start = 0;
    while start < raw.len() {
        let end = raw[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(raw.len(), |n| start + n + 1);
        let line = &raw[start..end];
        if line == b"\r\n" || line == b"\n" {
            return start;
        }
        start = end;
    }
    raw.len()
}

fn find_encoded_start(slice: &[u8]) -> Option<usize> {
    slice.windows(2).position(|w| w == b"=?")
}

/// Advances across RFC 5322 linear whitespace (spaces, tabs, and folded continuations `\r\n ` /
/// `\r\n\t` / `\n ` / `\n\t`) without crossing a non-folded newline.
fn skip_fws(slice: &[u8]) -> usize {
    let mut i = 0;
    while i < slice.len() {
        match slice[i] {
            b' ' | b'\t' => i += 1,
            b'\r' if matches!(slice.get(i + 1..i + 3), Some([b'\n', b' ' | b'\t'])) => i += 3,
            b'\n' if matches!(slice.get(i + 1), Some(b' ' | b'\t')) => i += 2,
            _ => break,
        }
    }
    i
}

struct Word<'a> {
    charset: &'a [u8],
    base_charset: &'a [u8],
    bytes: Vec<u8>,
    len: usize,
}

fn parse_word(slice: &[u8]) -> Option<Word<'_>> {
    if !slice.starts_with(b"=?") {
        return None;
    }
    let after_open = &slice[2..];
    let q1 = after_open.iter().position(|&b| b == b'?')?;
    let charset = &after_open[..q1];
    if charset
        .iter()
        .any(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return None;
    }
    let base_charset = match charset.iter().position(|&b| b == b'*') {
        Some(star) => &charset[..star],
        None => charset,
    };
    if base_charset.len() < 2 {
        return None;
    }

    let enc_idx = 2 + q1 + 1;
    let enc = *slice.get(enc_idx)?;
    if *slice.get(enc_idx + 1)? != b'?' {
        return None;
    }
    let payload_start = enc_idx + 2;
    let rest = &slice[payload_start..];
    let close = rest.windows(2).position(|w| w == b"?=")?;
    let payload = &rest[..close];
    if payload.iter().any(|&b| b == b'\r' || b == b'\n') {
        return None;
    }

    let bytes = match enc {
        b'Q' | b'q' => decode_q(payload)?,
        b'B' | b'b' => decode_b(payload)?,
        _ => return None,
    };

    Some(Word {
        charset,
        base_charset,
        bytes,
        len: payload_start + close + 2,
    })
}

fn decode_q(payload: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(payload.len());
    let mut i = 0;
    while i < payload.len() {
        match payload[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' => {
                let hi = hex_val(*payload.get(i + 1)?)?;
                let lo = hex_val(*payload.get(i + 2)?)?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn decode_b(payload: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(payload.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u8 = 0;
    let mut padded = false;

    for &b in payload {
        match b {
            b' ' | b'\t' => continue,
            b'=' => {
                padded = true;
                continue;
            }
            _ if padded => return None,
            _ => {
                let v = b64_val(b)?;
                acc = (acc << 6) | u32::from(v);
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    out.push((acc >> bits) as u8);
                    acc &= (1 << bits) - 1;
                }
            }
        }
    }
    Some(out)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_base64(input: &[u8], out: &mut Vec<u8>) {
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize]);
        out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize]);
        out.push(B64_ALPHABET[((n >> 6) & 0x3f) as usize]);
        out.push(B64_ALPHABET[(n & 0x3f) as usize]);
    }
    match chunks.remainder() {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize]);
            out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize]);
            out.push(b'=');
            out.push(b'=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize]);
            out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize]);
            out.push(B64_ALPHABET[((n >> 6) & 0x3f) as usize]);
            out.push(b'=');
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrows_when_no_adjacent_words_need_merging() {
        let raw = b"From: Lina <lina@example.com>\r\nSubject: =?utf-8?Q?Caf=C3=A9?=\r\n\r\nBody";
        assert!(matches!(merge_encoded_words(raw), Cow::Borrowed(_)));
    }

    #[test]
    fn leaves_body_and_distinct_headers_or_charsets_alone() {
        let raw = concat!(
            "From: =?utf-8?Q?A?=\r\n",
            "Subject: =?utf-8?Q?B?= =?iso-8859-7?Q?=C1?=\r\n",
            "\r\n",
            "=?utf-8?Q?x?= =?utf-8?Q?y?=\r\n",
        )
        .as_bytes();
        assert!(matches!(merge_encoded_words(raw), Cow::Borrowed(_)));
    }

    #[test]
    fn survives_garbage_inputs() {
        let alphabet = b"=?utf-8QB09AFaf+/ \t\r\n*:_x\xcf\x84";
        let mut state: u64 = 0x517C_C1B7_2722_0A95;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..4_000 {
            let len = (next() % 180) as usize;
            let input: Vec<u8> = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let _ = merge_encoded_words(&input);
        }
    }
}

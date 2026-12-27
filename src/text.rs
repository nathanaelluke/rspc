//! Small conversions of text.

/// Remove accents from lowercase text: "björk" becomes "bjork". Letters such as "ø"
/// that Unicode does not split into a letter and an accent are replaced as well.
pub fn without_accents(text: &str) -> String {
    if text.is_ascii() {
        return text.to_owned();
    }
    let plain: String = icu_normalizer::DecomposingNormalizer::new_nfd()
        .normalize(text)
        .chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect();
    // Put other scripts back together, such as Korean.
    let whole = icu_normalizer::ComposingNormalizer::new_nfc().normalize(&plain);
    let mut result = String::with_capacity(whole.len());
    for c in whole.chars() {
        match c {
            'æ' => result.push_str("ae"),
            'œ' => result.push_str("oe"),
            'ß' => result.push_str("ss"),
            'đ' | 'ð' => result.push('d'),
            'ı' => result.push('i'),
            'ł' => result.push('l'),
            'ø' => result.push('o'),
            c => result.push(c),
        }
    }
    result
}

/// The text of one form-encoded part of a path or URI.
pub fn form_decoded(part: &str) -> Option<String> {
    if part.is_empty() {
        return None;
    }
    let bytes = part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push(((hi << 4) | lo) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}
pub fn form_encoded(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

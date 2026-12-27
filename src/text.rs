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
    let (text, _) = url::form_urlencoded::parse(part.as_bytes()).next()?;
    Some(text.into_owned())
}
pub fn form_encoded(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

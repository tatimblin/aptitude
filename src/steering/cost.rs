//! Token cost estimates.

/// Estimated tokens for `text`: `ceil(chars / chars_per_token)`. A non-positive or
/// non-finite `chars_per_token` falls back to 4.0.
pub fn tokens(text: &str, chars_per_token: f64) -> u32 {
    let cpt = if chars_per_token.is_finite() && chars_per_token > 0.0 {
        chars_per_token
    } else {
        4.0
    };
    let chars = text.chars().count() as f64;
    (chars / cpt).ceil() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceil_of_chars() {
        assert_eq!(tokens("", 4.0), 0);
        assert_eq!(tokens("abcd", 4.0), 1);
        assert_eq!(tokens("abcde", 4.0), 2);
        assert_eq!(tokens("é€😀", 1.0), 3);
        assert_eq!(tokens("abcdefg", 3.5), 2);
        assert_eq!(tokens("abcde", 0.0), 2);
    }
}

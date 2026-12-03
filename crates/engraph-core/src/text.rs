//! Shared text truncation, always on char boundaries.
//!
//! Byte- and char-based cuts live here together so a caller has to name the
//! unit it means: `truncate_bytes` for a size budget, `truncate_chars` for a
//! display width.

use std::borrow::Cow;

/// `s` cut to at most `max` bytes, with `marker` appended when it was cut.
/// The cut backs off to a char boundary; when `max` cannot hold both content
/// and marker, the marker alone is clipped to `max`.
pub fn truncate_bytes(s: &str, max: usize, marker: &str) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let marker_len = marker.len();
    if max <= marker_len {
        return marker.chars().take(max).collect();
    }
    let mut cut = max - marker_len;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = s[..cut].to_string();
    out.push_str(marker);
    out
}

/// At most `max` chars of `s`, with `…` appended when it was cut. Borrowed
/// when nothing was cut.
pub fn truncate_chars(s: &str, max: usize) -> Cow<'_, str> {
    if s.chars().count() <= max {
        return Cow::Borrowed(s);
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_back_off_to_a_char_boundary() {
        // "é" is two bytes: a cut at 3 would split it.
        assert_eq!(truncate_bytes("aébc", 3, ""), "aé");
        assert_eq!(truncate_bytes("abc", 10, "…"), "abc");
        assert_eq!(truncate_bytes("abcdef", 5, "…"), "ab…");
    }

    #[test]
    fn chars_count_display_units() {
        assert_eq!(truncate_chars("héllo", 3), "hél…");
        assert_eq!(truncate_chars("hi", 3), "hi");
    }
}

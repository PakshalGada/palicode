//! Text formatting helpers used when returning tool output to the model.

/// Truncate from the middle, keeping the head and tail (most useful for logs).
pub fn truncate_middle(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    if max_bytes < 64 {
        return truncate_tail(input, max_bytes);
    }

    let omitted = input.len().saturating_sub(max_bytes);
    let marker = format!("\n... [{omitted} bytes omitted] ...\n");
    let budget = max_bytes.saturating_sub(marker.len());
    let head_budget = budget / 2;
    let tail_budget = budget - head_budget;

    let head_end = floor_boundary(input, head_budget);
    let tail_start = ceil_boundary(input, input.len() - tail_budget);
    format!("{}{}{}", &input[..head_end], marker, &input[tail_start..])
}

/// Local wall-clock time as `HH:MM`, or an empty string when unavailable.
pub fn clock_hhmm() -> String {
    #[cfg(unix)]
    {
        // SAFETY: `localtime_r` writes into the supplied `tm` and does not
        // retain pointers; both pointers are valid for the call.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            if now < 0 {
                return String::new();
            }
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                return String::new();
            }
            format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
        }
    }
    #[cfg(not(unix))]
    {
        String::new()
    }
}

/// Local date as `YYYY-MM-DD`, or an empty string when unavailable.
pub fn date_iso() -> String {
    #[cfg(unix)]
    {
        // SAFETY: `localtime_r` writes into the supplied `tm` and does not
        // retain pointers; both pointers are valid for the call.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            if now < 0 {
                return String::new();
            }
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                return String::new();
            }
            format!(
                "{:04}-{:02}-{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday
            )
        }
    }
    #[cfg(not(unix))]
    {
        String::new()
    }
}

/// Truncate the end, keeping the beginning.
pub fn truncate_tail(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    if max_bytes < 32 {
        return input.chars().take(max_bytes).collect();
    }
    let omitted = input.len() - max_bytes;
    let end = floor_boundary(input, max_bytes);
    let kept = &input[..end];
    format!("{kept}\n... [{omitted} bytes omitted]")
}

/// Collapse a multi-line string into a short single line, for logs.
pub fn one_line(input: &str, max_chars: usize) -> String {
    let flat: String = input
        .chars()
        .map(|c| match c {
            '\n' => '\u{23ce}', // return symbol
            '\r' => ' ',
            '\t' => ' ',
            c => c,
        })
        .collect();
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let truncated: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{truncated}…")
}

fn floor_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while index < s.len() && !s.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Standard base64, used for OSC 52 clipboard writes.
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        output.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        output.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_unchanged() {
        assert_eq!(truncate_middle("hello", 100), "hello");
    }

    #[test]
    fn middle_truncation_is_bounded() {
        let text = "a".repeat(10_000);
        let out = truncate_middle(&text, 500);
        assert!(out.len() < 600, "got {} bytes", out.len());
        assert!(out.contains("bytes omitted"));
    }

    #[test]
    fn one_line_replaces_newlines() {
        assert_eq!(one_line("a\nb\tc", 100), "a⏎b c");
    }
}

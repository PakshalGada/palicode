//! Text decoding/encoding that preserves BOMs and CRLF line endings.

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

#[derive(Debug, Clone)]
pub struct DecodedText {
    pub text: String,
    pub encoding: TextEncoding,
}

impl DecodedText {
    pub fn uses_crlf(&self) -> bool {
        self.text.contains("\r\n")
    }

    pub fn encode(&self, text: &str) -> Vec<u8> {
        encode_text(text, self.encoding)
    }
}

pub fn decode(bytes: &[u8]) -> Result<DecodedText> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let text = std::str::from_utf8(&bytes[3..])
            .context("file has a UTF-8 BOM but invalid UTF-8 content")?;
        return Ok(DecodedText {
            text: text.to_string(),
            encoding: TextEncoding::Utf8Bom,
        });
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], true);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], false);
    }
    let text = std::str::from_utf8(bytes).context("file is not valid UTF-8")?;
    Ok(DecodedText {
        text: text.to_string(),
        encoding: TextEncoding::Utf8,
    })
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Result<DecodedText> {
    if !bytes.len().is_multiple_of(2) {
        bail!("UTF-16 file has an odd number of bytes");
    }
    let units: Vec<u16> = bytes
        .chunks(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    let text = String::from_utf16(&units).context("invalid UTF-16 content")?;
    Ok(DecodedText {
        text,
        encoding: if little_endian {
            TextEncoding::Utf16Le
        } else {
            TextEncoding::Utf16Be
        },
    })
}

pub fn encode_text(text: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf8Bom => {
            let mut bytes = vec![0xEF, 0xBB, 0xBF];
            bytes.extend_from_slice(text.as_bytes());
            bytes
        }
        TextEncoding::Utf16Le => {
            let mut bytes = vec![0xFF, 0xFE];
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes
        }
        TextEncoding::Utf16Be => {
            let mut bytes = vec![0xFE, 0xFF];
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_be_bytes());
            }
            bytes
        }
    }
}

/// Canonicalize line endings for matching/editing.
pub fn to_lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Restore CRLF when the original file used it.
pub fn with_line_endings(text: &str, crlf: bool) -> String {
    if crlf {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_utf8_bom_and_utf16() {
        for encoding in [
            TextEncoding::Utf8,
            TextEncoding::Utf8Bom,
            TextEncoding::Utf16Le,
            TextEncoding::Utf16Be,
        ] {
            let bytes = encode_text("hello\nworld", encoding);
            let decoded = decode(&bytes).unwrap();
            assert_eq!(decoded.text, "hello\nworld", "{encoding:?}");
            assert_eq!(decoded.encoding, encoding);
        }
    }

    #[test]
    fn crlf_helpers() {
        assert_eq!(to_lf("a\r\nb"), "a\nb");
        assert_eq!(with_line_endings("a\nb", true), "a\r\nb");
        assert_eq!(with_line_endings("a\nb", false), "a\nb");
    }

    #[test]
    fn preserves_crlf_through_decode_edit_encode() {
        let bytes = b"-- a\r\nold\r\n";
        let decoded = decode(bytes).unwrap();
        assert!(decoded.uses_crlf());
        let edited = to_lf(&decoded.text).replace("old", "new");
        let restored = with_line_endings(&edited, true);
        assert_eq!(restored, "-- a\r\nnew\r\n");
        assert_eq!(decoded.encode(&restored), b"-- a\r\nnew\r\n");
    }
}

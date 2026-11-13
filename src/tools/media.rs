//! Media reads: images (as model attachments), PDF page ranges, and notebook
//! cells.

use super::{
    ImageAttachment, Tool, ToolContext, ToolOutput, optional_str, required_str, schema_object,
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::Path;
use tokio::process::Command;

const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;

pub struct ReadMedia;

#[async_trait]
impl Tool for ReadMedia {
    fn name(&self) -> &'static str {
        "read_media"
    }

    fn description(&self) -> &'static str {
        "Read an image (returned as an attachment when the model supports vision), a PDF page \
         range (via pdftotext), or a Jupyter notebook's cells."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "Image, PDF, or .ipynb path."},
                "pages": {
                    "type": "string",
                    "description": "PDF pages, e.g. '1-3' or '2'. Defaults to the first 10 pages."
                },
                "cells": {
                    "type": "string",
                    "description": "Notebook cell indexes, e.g. '0,2-4'. Defaults to all cells."
                }
            }),
            &["path"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match extension.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" => image_attachment(&path, ctx).await,
            "pdf" => {
                let pages = optional_str(&args, "pages").map(str::to_string);
                pdf_text(&path, ctx, pages.as_deref()).await
            }
            "ipynb" => {
                let cells = optional_str(&args, "cells").map(str::to_string);
                notebook_text(&path, ctx, cells.as_deref()).await
            }
            _ => bail!(
                "{} is not a supported media type (png/jpeg/gif/webp/pdf/ipynb)",
                ctx.display(&path)
            ),
        }
    }
}

pub async fn image_attachment(path: &Path, ctx: &ToolContext) -> Result<ToolOutput> {
    let metadata = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("cannot stat {}", ctx.display(path)))?;
    if metadata.len() > MAX_IMAGE_BYTES {
        bail!(
            "{} is too large ({} bytes, limit {MAX_IMAGE_BYTES})",
            ctx.display(path),
            metadata.len()
        );
    }
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("cannot read {}", ctx.display(path)))?;
    let mime = image_mime(&bytes)
        .with_context(|| format!("{} is not a recognized image", ctx.display(path)))?;
    let name = ctx.display(path);
    Ok(ToolOutput::text(format!(
        "Image {name} ({mime}, {} bytes) attached for vision-capable models.",
        bytes.len()
    ))
    .with_image(ImageAttachment {
        mime: mime.to_string(),
        data_base64: base64_encode(&bytes),
    }))
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

async fn pdf_text(path: &Path, ctx: &ToolContext, pages: Option<&str>) -> Result<ToolOutput> {
    let metadata = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("cannot stat {}", ctx.display(path)))?;
    if metadata.len() > MAX_TEXT_BYTES {
        bail!("{} is too large for PDF extraction", ctx.display(path));
    }
    let (first, last) = parse_page_range(pages).unwrap_or((1, 10));
    let output = Command::new("pdftotext")
        .arg("-f")
        .arg(first.to_string())
        .arg("-l")
        .arg(last.to_string())
        .arg("-layout")
        .arg(path)
        .arg("-")
        .kill_on_drop(true)
        .output()
        .await
        .context("cannot run pdftotext (install poppler-utils to read PDFs)")?;
    if !output.status.success() {
        bail!(
            "pdftotext failed for {}: {}",
            ctx.display(path),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if text.trim().is_empty() {
        return Ok(ToolOutput::text(format!(
            "{} pages {first}-{last}: no extractable text (scanned PDF?)",
            ctx.display(path)
        )));
    }
    Ok(ToolOutput::text(format!(
        "{} pages {first}-{last}:\n\n{}",
        ctx.display(path),
        crate::util::text::truncate_middle(&text, ctx.max_output_bytes)
    )))
}

async fn notebook_text(path: &Path, ctx: &ToolContext, cells: Option<&str>) -> Result<ToolOutput> {
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("cannot read {}", ctx.display(path)))?;
    let json: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} is not valid notebook JSON", ctx.display(path)))?;
    let Some(cells_json) = json.get("cells").and_then(Value::as_array) else {
        bail!("{} has no 'cells' array", ctx.display(path));
    };
    let selected = parse_index_set(cells);
    let mut output = format!("{} ({} cells):\n", ctx.display(path), cells_json.len());
    for (index, cell) in cells_json.iter().enumerate() {
        if let Some(selected) = &selected
            && !selected.contains(&index)
        {
            continue;
        }
        let kind = cell
            .get("cell_type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let source = match cell.get("source") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(lines)) => lines
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        };
        output.push_str(&format!("\n--- cell {index} ({kind}) ---\n{source}\n"));
    }
    Ok(ToolOutput::text(crate::util::text::truncate_middle(
        &output,
        ctx.max_output_bytes,
    )))
}

fn parse_page_range(value: Option<&str>) -> Option<(u32, u32)> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    if let Some((left, right)) = value.split_once('-') {
        let first: u32 = left.trim().parse().ok()?;
        let last: u32 = right.trim().parse().ok()?;
        Some((first.min(last).max(1), last.max(first).max(1)))
    } else {
        let page: u32 = value.parse().ok()?;
        Some((page.max(1), page.max(1)))
    }
}

fn parse_index_set(value: Option<&str>) -> Option<Vec<usize>> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let mut indexes = Vec::new();
    for part in value.split(',') {
        if let Some((left, right)) = part.split_once('-') {
            let first: usize = left.trim().parse().ok()?;
            let last: usize = right.trim().parse().ok()?;
            indexes.extend(first.min(last)..=last.max(first));
        } else if let Ok(index) = part.trim().parse() {
            indexes.push(index);
        }
    }
    indexes.sort_unstable();
    indexes.dedup();
    Some(indexes)
}

fn base64_encode(bytes: &[u8]) -> String {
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
    use crate::config::ToolsConfig;
    use tempfile::tempdir;

    fn context(root: &Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    #[tokio::test]
    async fn reads_png_as_an_attachment() {
        let dir = tempdir().unwrap();
        // 1x1 transparent PNG.
        let png: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(dir.path().join("pixel.png"), png).unwrap();
        let output = ReadMedia
            .execute(json!({"path": "pixel.png"}), &context(dir.path()))
            .await
            .unwrap();
        assert_eq!(output.attachments.len(), 1);
        assert_eq!(output.attachments[0].mime, "image/png");
        assert!(!output.attachments[0].data_base64.is_empty());
    }

    #[tokio::test]
    async fn reads_notebook_cells() {
        let dir = tempdir().unwrap();
        let notebook = json!({
            "cells": [
                {"cell_type": "markdown", "source": ["# Title\n"]},
                {"cell_type": "code", "source": ["print(1)\n"]}
            ]
        });
        std::fs::write(
            dir.path().join("demo.ipynb"),
            serde_json::to_vec(&notebook).unwrap(),
        )
        .unwrap();
        let output = ReadMedia
            .execute(
                json!({"path": "demo.ipynb", "cells": "1"}),
                &context(dir.path()),
            )
            .await
            .unwrap();
        assert!(output.content.contains("print(1)"));
        assert!(!output.content.contains("# Title"));
    }

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_page_range(Some("2-4")), Some((2, 4)));
        assert_eq!(parse_page_range(Some("3")), Some((3, 3)));
        assert_eq!(parse_index_set(Some("0,2-3")), Some(vec![0, 2, 3]));
    }

    #[test]
    fn base64_matches_known_value() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }
}

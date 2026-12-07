//! `--save-dir` / `--save`: write binary content (images, audio, blob resources) to files and
//! replace the base64 data in the result with the file path.

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// File extension for a MIME type (without the dot).
pub fn extension(mime: &str) -> &'static str {
    let m = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match m.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "image/avif" => "avif",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "audio/aac" => "aac",
        "audio/webm" => "weba",
        "audio/mp4" | "audio/m4a" => "m4a",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" => "gz",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/csv" => "csv",
        "text/markdown" => "md",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        _ => "bin",
    }
}

/// A safe file name: only `[A-Za-z0-9._-]`, no leading dots, at most 80 characters.
pub fn sanitize(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    while s.starts_with(['.', '_']) {
        s.remove(0);
    }
    let s: String = s.chars().take(80).collect();
    let s = s.trim_end_matches('_').to_string();
    if s.is_empty() || s.chars().all(|c| c == '.') {
        "file".to_string()
    } else {
        s
    }
}

/// Base name (without extension) suggested by a resource URI: its last path segment.
fn name_from_uri(uri: &str) -> Option<String> {
    let path = uri.split(['?', '#']).next().unwrap_or("");
    let last = path.trim_end_matches('/').rsplit('/').next()?;
    let last = last.rsplit('\\').next()?;
    if last.is_empty() || last.contains(':') {
        return None;
    }
    let decoded = url::form_urlencoded::parse(format!("x={last}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| last.to_string());
    let clean = sanitize(&decoded);
    (clean != "file").then_some(clean)
}

pub struct Saver {
    pub dir: PathBuf,
    pub force: bool,
    /// Used for names when nothing better is known (tool name, prompt name, …).
    pub stem: String,
    pub saved: Vec<PathBuf>,
}

impl Saver {
    pub fn new(dir: &Path, force: bool, stem: &str) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("cannot create --save-dir {}", dir.display()))?;
        let dir = std::fs::canonicalize(dir)
            .map(strip_verbatim)
            .unwrap_or_else(|_| dir.to_path_buf());
        Ok(Saver {
            dir,
            force,
            stem: sanitize(stem),
            saved: Vec::new(),
        })
    }

    /// Choose a path inside `dir` for `base` + `ext`. Without `force`, existing files are
    /// never overwritten: `name-2.ext`, `name-3.ext`, … are tried instead.
    fn target(&self, base: &str, ext: &str) -> Result<PathBuf> {
        let base = sanitize(base);
        let has_ext = Path::new(&base).extension().is_some();
        let file = |n: usize| {
            let stem = if n == 1 {
                base.clone()
            } else if has_ext {
                let p = Path::new(&base);
                let st = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
                let ex = p.extension().and_then(|s| s.to_str()).unwrap_or("");
                return format!("{st}-{n}.{ex}");
            } else {
                format!("{base}-{n}")
            };
            if has_ext {
                stem
            } else {
                format!("{stem}.{ext}")
            }
        };
        for n in 1..10_000 {
            let p = self.dir.join(file(n));
            // Defence in depth: the name is sanitized, but never leave the directory.
            if p.parent() != Some(self.dir.as_path()) {
                bail!("refusing to write outside {}", self.dir.display());
            }
            if self.force && !self.saved.contains(&p) {
                return Ok(p);
            }
            if !p.exists() && !self.saved.contains(&p) {
                return Ok(p);
            }
        }
        bail!("too many files named {base} in {}", self.dir.display())
    }

    fn write(&mut self, base: &str, mime: &str, b64: &str) -> Result<(PathBuf, usize)> {
        let bytes = STANDARD
            .decode(b64.trim())
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(b64.trim()))
            .context("invalid base64 data")?;
        let path = self.target(base, extension(mime))?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true);
        if self.force {
            opts.create(true).truncate(true);
        } else {
            opts.create_new(true);
        }
        use std::io::Write;
        let mut f = opts
            .open(&path)
            .with_context(|| format!("cannot write {}", path.display()))?;
        f.write_all(&bytes)
            .with_context(|| format!("cannot write {}", path.display()))?;
        self.saved.push(path.clone());
        Ok((path, bytes.len()))
    }

    fn next_base(&self, kind: &str) -> String {
        format!("{}-{kind}", self.stem)
    }

    /// A content block (`image`, `audio`, embedded `resource` with a `blob`).
    fn content_block(&mut self, c: &mut Value) -> Result<()> {
        match c.get("type").and_then(Value::as_str) {
            Some(kind @ ("image" | "audio")) => {
                let Some(data) = c.get("data").and_then(Value::as_str).map(String::from) else {
                    return Ok(());
                };
                let mime = c
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let base = self.next_base(kind);
                let (path, size) = self.write(&base, &mime, &data)?;
                replace(c, "data", &path, size);
            }
            Some("resource") => {
                if let Some(r) = c.get_mut("resource") {
                    self.resource_contents(r)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Resource contents with a `blob` (embedded resource or `resources/read` item).
    fn resource_contents(&mut self, r: &mut Value) -> Result<()> {
        let Some(blob) = r.get("blob").and_then(Value::as_str).map(String::from) else {
            return Ok(());
        };
        let mime = r
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let base = r
            .get("uri")
            .and_then(Value::as_str)
            .and_then(name_from_uri)
            .unwrap_or_else(|| self.next_base("resource"));
        let (path, size) = self.write(&base, &mime, &blob)?;
        replace(r, "blob", &path, size);
        Ok(())
    }

    /// Save every binary part of a command result in place. `kind` is the command
    /// (`call`, `read`, `prompt`).
    pub fn save_result(&mut self, kind: &str, value: &mut Value) -> Result<()> {
        match kind {
            "call" => {
                if let Some(items) = value.get_mut("content").and_then(Value::as_array_mut) {
                    for c in items {
                        self.content_block(c)?;
                    }
                }
            }
            "read" => {
                if let Some(items) = value.get_mut("contents").and_then(Value::as_array_mut) {
                    for r in items {
                        self.resource_contents(r)?;
                    }
                }
            }
            "prompt" => {
                if let Some(msgs) = value.get_mut("messages").and_then(Value::as_array_mut) {
                    for m in msgs {
                        if let Some(c) = m.get_mut("content") {
                            self.content_block(c)?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn replace(v: &mut Value, field: &str, path: &Path, size: usize) {
    if let Some(m) = v.as_object_mut() {
        m.remove(field);
        m.insert("savedTo".into(), json!(path.display().to_string()));
        m.insert("size".into(), json!(size));
    }
}

/// Windows `canonicalize` returns `\\?\C:\...`; show plain drive paths without that prefix.
fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mcp2cli-save-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn verbatim_prefix_is_stripped() {
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\D:\a\out")),
            PathBuf::from(r"D:\a\out")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\UNC\srv\share")),
            PathBuf::from(r"\\?\UNC\srv\share")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from("/tmp/x")),
            PathBuf::from("/tmp/x")
        );
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(sanitize("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize("..."), "file");
        assert_eq!(sanitize("a b/c"), "a_b_c");
        assert_eq!(sanitize(""), "file");
        assert_eq!(
            name_from_uri("mock://x/../../evil.sh"),
            Some("evil.sh".into())
        );
        assert_eq!(
            name_from_uri("file:///tmp/report%20q1.pdf"),
            Some("report_q1.pdf".into())
        );
        assert_eq!(name_from_uri("mock://"), None);
        assert_eq!(extension("image/png"), "png");
        assert_eq!(extension("audio/wav; codecs=1"), "wav");
        assert_eq!(extension("application/x-unknown"), "bin");
    }

    #[test]
    fn saves_blocks_without_overwriting() {
        let dir = tmp("blocks");
        let mut s = Saver::new(&dir, false, "img tool").unwrap();
        let png = STANDARD.encode(b"\x89PNG fake");
        let mut v = json!({"content": [
            {"type": "text", "text": "hi"},
            {"type": "image", "mimeType": "image/png", "data": png},
            {"type": "image", "mimeType": "image/png", "data": png},
            {"type": "resource", "resource": {"uri": "mock://x/../../evil.sh", "mimeType": "text/x-sh", "blob": STANDARD.encode(b"rm -rf")}}
        ]});
        s.save_result("call", &mut v).unwrap();
        let c = v["content"].as_array().unwrap();
        assert!(c[1].get("data").is_none());
        let p1 = c[1]["savedTo"].as_str().unwrap();
        let p2 = c[2]["savedTo"].as_str().unwrap();
        assert!(p1.ends_with("img_tool-image.png"), "{p1}");
        assert!(p2.ends_with("img_tool-image-2.png"), "{p2}");
        assert_eq!(c[1]["size"], 9);
        let p3 = c[3]["resource"]["savedTo"].as_str().unwrap();
        assert!(p3.ends_with("evil.sh"));
        assert!(Path::new(p3).starts_with(strip_verbatim(std::fs::canonicalize(&dir).unwrap())));
        // A second run does not overwrite …
        let mut s2 = Saver::new(&dir, false, "img tool").unwrap();
        let mut v2 = json!({"content": [{"type": "image", "mimeType": "image/png", "data": png}]});
        s2.save_result("call", &mut v2).unwrap();
        assert!(
            v2["content"][0]["savedTo"]
                .as_str()
                .unwrap()
                .ends_with("img_tool-image-3.png")
        );
        // … unless forced.
        let mut s3 = Saver::new(&dir, true, "img tool").unwrap();
        let mut v3 = json!({"content": [{"type": "image", "mimeType": "image/png", "data": png}]});
        s3.save_result("call", &mut v3).unwrap();
        assert!(
            v3["content"][0]["savedTo"]
                .as_str()
                .unwrap()
                .ends_with("img_tool-image.png")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saves_read_blobs_and_rejects_bad_base64() {
        let dir = tmp("read");
        let mut s = Saver::new(&dir, false, "read").unwrap();
        let mut v = json!({"contents": [{"uri": "mock://files/data", "mimeType": "application/pdf", "blob": STANDARD.encode(b"%PDF")}, {"uri": "mock://t", "text": "x"}]});
        s.save_result("read", &mut v).unwrap();
        assert!(
            v["contents"][0]["savedTo"]
                .as_str()
                .unwrap()
                .ends_with("data.pdf")
        );
        assert_eq!(v["contents"][1]["text"], "x");
        let mut bad = json!({"contents": [{"uri": "mock://b", "blob": "!!!"}]});
        assert!(s.save_result("read", &mut bad).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

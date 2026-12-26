// bkmr/src/domain/blob.rs
//! Images stored in the database and referenced from bookmark content as `bkmr-blob:<sha256>`.
//!
//! The reference lives in the text, not in a column: a markdown note can hold any number of
//! images, and history keeps them alive by keeping the text. Only lower-case 64-hex after the
//! prefix is a reference, so collection can find it with a plain substring match.

use chrono::{DateTime, Utc};

/// Prefix of a blob reference in bookmark content
pub const REF_PREFIX: &str = "bkmr-blob:";

/// Length of a sha256 in hex
const SHA_LEN: usize = 64;

/// An image stored in the database
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub sha256: String,
    pub mime: String,
    pub data: Vec<u8>,
}

/// A stored image without its bytes, for `bkmr blob list`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobInfo {
    pub sha256: String,
    pub mime: String,
    /// Size of the image in bytes: what the file has on disk, and what `[blobs] max_size` limits
    pub size: u64,
    pub created_at: DateTime<Utc>,
}

/// Stored images of one MIME type, for `bkmr info`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeCount {
    pub mime: String,
    pub count: usize,
    pub bytes: u64,
}

/// What the `blobs` table holds and what keeps each image there, for `bkmr info`. The three
/// reference counts add up to the number of stored images.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlobStats {
    /// Most frequent type first
    pub per_mime: Vec<MimeCount>,
    /// Referenced by at least one bookmark
    pub in_bookmarks: usize,
    /// Referenced only by saved states, so that undo can bring the image back
    pub only_in_history: usize,
    /// Referenced by no row: stored with `blob put` and its note not written yet, or never
    /// written. Collection removes these a day after they were stored.
    pub unreferenced: usize,
}

impl Blob {
    /// The MIME type of an intact blob: its bytes are an accepted image and hash to its sha.
    /// `None` for anything else, so a blob from outside (a backup) is checked before it is stored.
    pub fn verified_mime(&self) -> Option<&'static str> {
        sniff_image_mime(&self.data).filter(|_| sha256_hex(&self.data) == self.sha256)
    }
}

/// sha256 of `data` as 64 lower-case hex: the key a blob is stored and referenced under. One
/// function for storing and for checking a blob restored from a backup.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}

fn is_sha_char(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

/// Whether `text` is exactly one sha: 64 lower-case hex characters
fn is_sha(text: &str) -> bool {
    text.len() == SHA_LEN && text.bytes().all(is_sha_char)
}

/// Byte ranges of the references in `text` (prefix included) with their sha. A longer hex run
/// after the prefix is no reference: it would be a different, unknown sha.
fn find_refs(text: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let bytes = text.as_bytes();
    text.match_indices(REF_PREFIX)
        .filter_map(|(start, _)| {
            let sha_start = start + REF_PREFIX.len();
            let sha_end = sha_start + SHA_LEN;
            let sha = text.get(sha_start..sha_end)?;
            let followed_by_hex = bytes.get(sha_end).is_some_and(u8::is_ascii_hexdigit);
            (is_sha(sha) && !followed_by_hex).then_some((start..sha_end, sha))
        })
        .collect()
}

/// Every blob reference in `text`, in order of first appearance, each sha once
pub fn blob_refs(text: &str) -> Vec<String> {
    let mut shas: Vec<String> = Vec::new();
    for (_, sha) in find_refs(text) {
        if !shas.iter().any(|known| known == sha) {
            shas.push(sha.to_string());
        }
    }
    shas
}

/// `text` without the blob references; everything around them stays
pub fn strip_blob_refs(text: &str) -> String {
    replace_blob_refs(text, |_| Some(String::new()))
}

/// `text` with each reference replaced by what `replacement` returns for its sha; a reference it
/// returns `None` for stays as it is
pub fn replace_blob_refs(
    text: &str,
    mut replacement: impl FnMut(&str) -> Option<String>,
) -> String {
    let mut replaced = String::with_capacity(text.len());
    let mut rest_start = 0;
    for (range, sha) in find_refs(text) {
        if let Some(new) = replacement(sha) {
            replaced.push_str(&text[rest_start..range.start]);
            replaced.push_str(&new);
            rest_start = range.end;
        }
    }
    replaced.push_str(&text[rest_start..]);
    replaced
}

/// The sha of a bare sha or of a full reference, `None` for anything else
pub fn parse_sha(arg: &str) -> Option<String> {
    let sha = arg.strip_prefix(REF_PREFIX).unwrap_or(arg);
    is_sha(sha).then(|| sha.to_string())
}

/// MIME type of a raster image recognized by its leading bytes. Anything else, SVG included,
/// is `None`: the bytes end up in a page the browser renders, and SVG can carry script.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SHA_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    #[test]
    fn given_two_references_and_a_repeat_when_blob_refs_then_returns_each_sha_once_in_order() {
        let text = format!(
            "## Before\n![](bkmr-blob:{SHA_A})\n## After\n![x](bkmr-blob:{SHA_B}) and again \
             ![](bkmr-blob:{SHA_A})"
        );

        assert_eq!(blob_refs(&text), vec![SHA_A.to_string(), SHA_B.to_string()]);
    }

    #[test]
    fn given_text_without_valid_references_when_blob_refs_then_returns_nothing() {
        let upper = format!("bkmr-blob:{}", SHA_A.to_uppercase());
        let short = format!("bkmr-blob:{}", &SHA_A[..63]);
        let long = format!("bkmr-blob:{SHA_A}0");
        let bare = SHA_A.to_string();

        for text in [
            upper,
            short,
            long,
            bare,
            "bkmr-blob:".to_string(),
            String::new(),
        ] {
            assert!(
                blob_refs(&text).is_empty(),
                "no reference expected in {text:?}"
            );
        }
    }

    #[test]
    fn given_reference_at_end_of_text_when_blob_refs_then_finds_it() {
        assert_eq!(
            blob_refs(&format!("see bkmr-blob:{SHA_A}")),
            vec![SHA_A.to_string()]
        );
    }

    #[test]
    fn given_markdown_with_references_when_strip_then_keeps_everything_but_the_references() {
        let text = format!("# ALB\n![screenshot](bkmr-blob:{SHA_A})\nprose ![](bkmr-blob:{SHA_B})");

        assert_eq!(
            strip_blob_refs(&text),
            "# ALB\n![screenshot]()\nprose ![]()"
        );
    }

    #[test]
    fn given_intact_image_when_verified_then_returns_its_mime() {
        let data = b"\x89PNG\r\n\x1a\n intact".to_vec();
        let blob = Blob {
            sha256: sha256_hex(&data),
            mime: "image/png".to_string(),
            data,
        };

        assert_eq!(blob.verified_mime(), Some("image/png"));
    }

    #[test]
    fn given_bytes_changed_after_hashing_when_verified_then_none() {
        let blob = Blob {
            sha256: sha256_hex(b"\x89PNG\r\n\x1a\n original"),
            mime: "image/png".to_string(),
            data: b"\x89PNG\r\n\x1a\n changed".to_vec(),
        };

        assert_eq!(blob.verified_mime(), None);
    }

    #[test]
    fn given_svg_with_matching_sha_when_verified_then_none() {
        // The sha only proves the bytes are unchanged, not that they are safe to render
        let data = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec();
        let blob = Blob {
            sha256: sha256_hex(&data),
            mime: "image/png".to_string(),
            data,
        };

        assert_eq!(blob.verified_mime(), None);
    }

    #[test]
    fn given_references_when_replace_then_rewrites_only_those_given_a_replacement() {
        let text = format!(
            "![a](bkmr-blob:{SHA_A}) ![b](bkmr-blob:{SHA_B}) ![a again](bkmr-blob:{SHA_A})"
        );

        let replaced = replace_blob_refs(&text, |sha| (sha == SHA_A).then(|| "a.webp".to_string()));

        assert_eq!(
            replaced,
            format!("![a](a.webp) ![b](bkmr-blob:{SHA_B}) ![a again](a.webp)")
        );
    }

    #[test]
    fn given_hex_run_longer_than_a_sha_when_replace_then_leaves_it() {
        // Not a reference to SHA_A: the extra hex digit makes it a different, unknown sha
        let text = format!("bkmr-blob:{SHA_A}0");

        let replaced = replace_blob_refs(&text, |_| Some("a.webp".to_string()));

        assert_eq!(replaced, text);
    }

    #[test]
    fn given_text_with_invalid_reference_when_strip_then_leaves_it() {
        let text = format!("bkmr-blob:{}", SHA_A.to_uppercase());

        assert_eq!(strip_blob_refs(&text), text);
    }

    #[test]
    fn given_bare_sha_or_reference_when_parse_sha_then_returns_sha() {
        assert_eq!(parse_sha(SHA_A), Some(SHA_A.to_string()));
        assert_eq!(
            parse_sha(&format!("bkmr-blob:{SHA_A}")),
            Some(SHA_A.to_string())
        );
    }

    #[test]
    fn given_anything_else_when_parse_sha_then_returns_none() {
        for arg in [
            SHA_A[..63].to_string(),
            format!("{SHA_A}0"),
            SHA_A.to_uppercase(),
            format!("blob:{SHA_A}"),
            format!(" {SHA_A}"),
            String::new(),
        ] {
            assert_eq!(parse_sha(&arg), None, "{arg:?} is not a sha");
        }
    }

    #[test]
    fn given_bytes_when_sha256_hex_then_returns_lower_case_hex_digest() {
        // sha256 of the empty input and of "abc", from FIPS 180-2
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn given_raster_image_headers_when_sniff_then_returns_their_mime() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        let jpeg = b"\xff\xd8\xff\xe0\0\x10JFIF";
        let gif87 = b"GIF87a\x01\0\x01\0";
        let gif89 = b"GIF89a\x01\0\x01\0";
        let webp = b"RIFF\x24\0\0\0WEBPVP8L";

        assert_eq!(sniff_image_mime(png), Some("image/png"));
        assert_eq!(sniff_image_mime(jpeg), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(gif87), Some("image/gif"));
        assert_eq!(sniff_image_mime(gif89), Some("image/gif"));
        assert_eq!(sniff_image_mime(webp), Some("image/webp"));
    }

    #[test]
    fn given_svg_text_or_empty_input_when_sniff_then_returns_none() {
        let inputs: [&[u8]; 6] = [
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
            b"<?xml version=\"1.0\"?><svg/>",
            b"hello world",
            b"RIFF\x24\0\0\0WAVEfmt ",
            b"\x89PN",
            b"",
        ];

        for input in inputs {
            assert_eq!(
                sniff_image_mime(input),
                None,
                "{input:?} is not a raster image"
            );
        }
    }
}

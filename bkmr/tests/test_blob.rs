//! `bkmr blob put|get`, run as the binary: stdout must carry nothing but the reference or the
//! bytes, so `ref=$(bkmr blob put …)` and `bkmr blob get … > x.webp` work.

use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// A minimal WebP: RIFF header, WEBP tag, then bytes that make it unique
fn webp(tag: &str) -> Vec<u8> {
    let mut bytes = b"RIFF\x24\0\0\0WEBPVP8L ".to_vec();
    bytes.extend_from_slice(tag.as_bytes());
    bytes
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn create_db(dir: &TempDir) -> PathBuf {
    let db = dir.path().join("blob.db");
    cargo_bin_cmd!("bkmr")
        .arg("create-db")
        .arg(&db)
        .assert()
        .success();
    db
}

fn write_file(dir: &TempDir, name: &str, data: &[u8]) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, data).unwrap();
    path
}

fn put_file(db: &Path, file: &Path) -> String {
    let output = cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", db)
        .args(["blob", "put"])
        .arg(file)
        .output()
        .unwrap();
    assert!(output.status.success(), "blob put failed: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn given_image_file_when_blob_put_then_prints_only_its_reference() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let image = webp("put file");
    let file = write_file(&dir, "shot.webp", &image);

    // Act
    let stdout = put_file(&db, &file);

    // Assert
    assert_eq!(stdout, format!("bkmr-blob:{}\n", sha256_hex(&image)));
}

#[test]
fn given_image_on_stdin_when_blob_put_dash_then_prints_only_its_reference() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let image = webp("put stdin");

    // Act + Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "put", "-"])
        .write_stdin(image.clone())
        .assert()
        .success()
        .stdout(format!("bkmr-blob:{}\n", sha256_hex(&image)));
}

#[test]
fn given_stored_image_when_blob_put_again_then_prints_the_same_reference() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let file = write_file(&dir, "shot.webp", &webp("put twice"));
    let first = put_file(&db, &file);

    // Act
    let second = put_file(&db, &file);

    // Assert
    assert_eq!(second, first);
}

#[test]
fn given_stored_image_when_blob_get_by_sha_then_writes_exactly_its_bytes() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let image = webp("get by sha");
    put_file(&db, &write_file(&dir, "shot.webp", &image));

    // Act + Assert: raw bytes, no trailing newline
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "get", &sha256_hex(&image)])
        .assert()
        .success()
        .stdout(image);
}

#[test]
fn given_stored_image_when_blob_get_by_reference_then_writes_exactly_its_bytes() {
    // Arrange: the reference as `blob put` printed it, newline trimmed by `$(…)`
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let image = webp("get by reference");
    let reference = put_file(&db, &write_file(&dir, "shot.webp", &image));

    // Act + Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "get", reference.trim_end()])
        .assert()
        .success()
        .stdout(image);
}

#[test]
fn given_sha_not_stored_when_blob_get_then_exits_1_naming_it() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let unknown = sha256_hex(b"never stored");

    // Act + Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "get", &unknown])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains(&unknown));
}

#[test]
fn given_svg_when_blob_put_then_exits_1_with_nothing_on_stdout() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let file = write_file(
        &dir,
        "drawing.svg",
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    );

    // Act + Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "put"])
        .arg(&file)
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("PNG, JPEG, GIF or WebP"));
}

#[test]
fn given_image_over_the_configured_limit_when_blob_put_then_exits_1_naming_size_and_limit() {
    // Arrange: a config of its own, so the test also proves the limit reaches the service
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let config = write_file(&dir, "config.toml", b"[blobs]\nmax_size = 100\n");
    let mut image = webp("over the limit");
    image.resize(101, b'x');
    let file = write_file(&dir, "big.webp", &image);

    // Act + Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .arg("--config")
        .arg(&config)
        .args(["blob", "put"])
        .arg(&file)
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("101").and(predicate::str::contains("100")));
}

#[test]
fn given_missing_file_when_blob_put_then_exits_1_naming_it() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let missing = dir.path().join("no-such.webp");

    // Act + Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "put"])
        .arg(&missing)
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("no-such.webp"));
}

fn add_note(db: &Path, content: &str, title: &str) {
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", db)
        .args([
            "add",
            content,
            "blob-test",
            "--title",
            title,
            "-t",
            "md",
            "--no-web",
            "--no-embed",
        ])
        .assert()
        .success();
}

fn search_json(db: &Path, extra: &[&str]) -> Vec<serde_json::Value> {
    let output = cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", db)
        .args(["search", "--np", "--json"])
        .args(extra)
        .arg("")
        .output()
        .unwrap();
    assert!(output.status.success(), "search failed: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn entry<'a>(entries: &'a [serde_json::Value], title: &str) -> &'a serde_json::Value {
    entries
        .iter()
        .find(|e| e["title"] == title)
        .unwrap_or_else(|| panic!("no entry titled {title}: {entries:?}"))
}

#[test]
fn given_note_with_image_when_search_json_blobs_then_its_entry_carries_the_image() {
    // Arrange: one note with an image, one without
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let image = webp("search blobs");
    let reference = put_file(&db, &write_file(&dir, "shot.webp", &image));
    add_note(
        &db,
        &format!("![s]({})", reference.trim_end()),
        "With Image",
    );
    add_note(&db, "# no image here", "Without Image");

    // Act
    let entries = search_json(&db, &["--blobs"]);

    // Assert
    use base64::Engine;
    let blobs = entry(&entries, "With Image")["blobs"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(blobs.len(), 1, "{blobs:?}");
    assert_eq!(blobs[0]["sha256"], sha256_hex(&image));
    assert_eq!(blobs[0]["mime"], "image/webp");
    let data = base64::engine::general_purpose::STANDARD
        .decode(blobs[0]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(data, image);
    assert_eq!(
        entry(&entries, "Without Image")["blobs"],
        serde_json::json!([])
    );
}

#[test]
fn given_note_with_image_when_search_json_without_blobs_then_output_has_no_blobs_key() {
    // Arrange: agents read search --json; image bytes must not land in their context
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let reference = put_file(&db, &write_file(&dir, "shot.webp", &webp("no blobs")));
    add_note(
        &db,
        &format!("![s]({})", reference.trim_end()),
        "With Image",
    );

    // Act
    let entries = search_json(&db, &[]);

    // Assert
    assert!(
        entry(&entries, "With Image").get("blobs").is_none(),
        "{entries:?}"
    );
}

#[test]
fn given_blobs_without_json_when_search_then_exits_64() {
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);

    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["search", "--np", "--blobs", ""])
        .assert()
        .code(64);
}

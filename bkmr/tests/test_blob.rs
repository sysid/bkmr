//! `bkmr blob put|get|list`, run as the binary: stdout must carry nothing but the reference, the
//! bytes or the list, so `ref=$(bkmr blob put …)` and `bkmr blob get … > x.webp` work.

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

#[test]
fn given_images_of_different_size_when_blob_list_then_prints_one_tab_separated_line_each_largest_first(
) {
    // Arrange: the small image is stored first, so the order cannot come from insertion
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let small = webp("small");
    let mut large = b"\x89PNG\r\n\x1a\n".to_vec();
    large.resize(5000, 7);
    put_file(&db, &write_file(&dir, "small.webp", &small));
    put_file(&db, &write_file(&dir, "large.png", &large));
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE blobs SET created_at = '2026-01-02 03:04:05'", [])
        .unwrap();

    // Act + Assert: bytes, MIME type, time stored, sha256
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "list"])
        .assert()
        .success()
        .stdout(format!(
            "5000\timage/png\t2026-01-02 03:04:05\t{}\n{}\timage/webp\t2026-01-02 03:04:05\t{}\n",
            sha256_hex(&large),
            small.len(),
            sha256_hex(&small),
        ));
}

#[test]
fn given_no_images_when_blob_list_then_prints_nothing_and_succeeds() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);

    // Act + Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "list"])
        .assert()
        .success()
        .stdout("");
}

#[test]
fn given_reader_that_stops_early_when_blob_list_then_ends_without_an_error() {
    // Arrange: `bkmr blob list | head -1` closes the pipe while lines are still to come
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    put_file(&db, &write_file(&dir, "shot.webp", &webp("piped")));
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    // Act
    let output = std::process::Command::new(assert_cmd::cargo::cargo_bin!("bkmr"))
        .env("BKMR_DB_URL", &db)
        .args(["blob", "list"])
        .stdout(writer)
        .output()
        .unwrap();

    // Assert
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

#[test]
fn given_note_referencing_unstored_image_when_adding_then_exits_1_naming_it_and_the_fix() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let unknown = sha256_hex(b"never stored");

    // Act + Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args([
            "add",
            &format!("![x](bkmr-blob:{unknown})"),
            "blob-test",
            "-t",
            "md",
            "--no-web",
            "--no-embed",
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(&unknown).and(predicate::str::contains("bkmr blob put")));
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

/// `search --json [--blobs]` written to a file, the way a backup is made
fn write_backup(dir: &TempDir, db: &Path, extra: &[&str]) -> PathBuf {
    let output = cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", db)
        .args(["search", "--np", "--json"])
        .args(extra)
        .arg("")
        .output()
        .unwrap();
    assert!(output.status.success(), "backup failed: {output:?}");
    write_file(dir, "backup.json", &output.stdout)
}

fn purge(db: &Path, id: &str) {
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", db)
        .args(["delete", "--force", id])
        .write_stdin("y\n")
        .assert()
        .success();
}

#[test]
fn given_backup_with_blobs_when_note_purged_and_restored_then_note_and_image_bytes_come_back() {
    // Arrange
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let image = webp("restore round trip");
    let reference = put_file(&db, &write_file(&dir, "shot.webp", &image));
    let content = format!("![s]({})", reference.trim_end());
    add_note(&db, &content, "Round Trip");
    let id = entry(&search_json(&db, &[]), "Round Trip")["id"].to_string();
    let backup = write_backup(&dir, &db, &["--blobs"]);
    purge(&db, &id);
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "get", &sha256_hex(&image)])
        .assert()
        .code(1);

    // Act
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["restore", "--from"])
        .arg(&backup)
        .arg("--yes")
        .assert()
        .success();

    // Assert
    assert_eq!(entry(&search_json(&db, &[]), "Round Trip")["url"], content);
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "get", &sha256_hex(&image)])
        .assert()
        .success()
        .stdout(image);
}

#[test]
fn given_image_larger_than_a_lowered_limit_when_restoring_from_backup_then_it_comes_back() {
    // Arrange: stored under the default limit, which was lowered before the restore (B2)
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let mut image = webp("lowered limit");
    image.resize(500, b'x');
    let reference = put_file(&db, &write_file(&dir, "shot.webp", &image));
    add_note(
        &db,
        &format!("![s]({})", reference.trim_end()),
        "Large Image",
    );
    let id = entry(&search_json(&db, &[]), "Large Image")["id"].to_string();
    let backup = write_backup(&dir, &db, &["--blobs"]);
    purge(&db, &id);
    let config = write_file(&dir, "config.toml", b"[blobs]\nmax_size = 100\n");

    // Act
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .arg("--config")
        .arg(&config)
        .args(["restore", "--from"])
        .arg(&backup)
        .arg("--yes")
        .assert()
        .success();

    // Assert
    cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["blob", "get", &sha256_hex(&image)])
        .assert()
        .success()
        .stdout(image);
}

#[test]
fn given_backup_without_blobs_when_planning_restore_of_purged_note_then_it_is_missing_images_with_a_hint(
) {
    // Arrange: plain --json, so the backup has no images
    let dir = TempDir::new().unwrap();
    let db = create_db(&dir);
    let image = webp("backup without blobs");
    let reference = put_file(&db, &write_file(&dir, "shot.webp", &image));
    add_note(
        &db,
        &format!("![s]({})", reference.trim_end()),
        "No Blobs Backup",
    );
    let id = entry(&search_json(&db, &[]), "No Blobs Backup")["id"].clone();
    let backup = write_backup(&dir, &db, &[]);
    purge(&db, &id.to_string());

    // Act
    let json = cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["restore", "--from"])
        .arg(&backup)
        .args(["--dry-run", "--json"])
        .output()
        .unwrap();
    let text = cargo_bin_cmd!("bkmr")
        .env("BKMR_DB_URL", &db)
        .args(["restore", "--from"])
        .arg(&backup)
        .arg("--dry-run")
        .output()
        .unwrap();

    // Assert
    let plan: Vec<serde_json::Value> = serde_json::from_slice(&json.stdout).unwrap();
    let item = plan.iter().find(|item| item["id"] == id).unwrap();
    assert_eq!(item["state"], "missing-images");
    assert_eq!(
        item["missing_images"],
        serde_json::json!([sha256_hex(&image)])
    );
    assert_eq!(item["damaged"], false);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("without --blobs"), "hint: {text}");
}

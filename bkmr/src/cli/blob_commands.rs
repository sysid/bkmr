// bkmr/src/cli/blob_commands.rs
//! `bkmr blob put|get|list`. stdout carries only the reference, the bytes or the list, so the
//! commands compose in shell pipelines; every message goes to stderr.

use crate::application::services::blob_service::BlobService;
use crate::cli::error::{CliError, CliResult};
use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;

/// Store the image in `source` (a path, or `-` for stdin) and print its reference
pub fn put(source: &str, blob_service: Arc<dyn BlobService>) -> CliResult<()> {
    // ponytail: reads the whole input before the size check; an oversized file costs memory once,
    // then is rejected. Upgrade path: read at most max_size + 1 bytes.
    let data = if source == "-" {
        let mut data = Vec::new();
        std::io::stdin()
            .read_to_end(&mut data)
            .map_err(|e| CliError::CommandFailed(format!("cannot read stdin: {e}")))?;
        data
    } else {
        std::fs::read(source)
            .map_err(|e| CliError::CommandFailed(format!("cannot read {source}: {e}")))?
    };
    let reference = blob_service.put(&data)?;
    writeln!(std::io::stdout().lock(), "{reference}")
        .map_err(|e| CliError::CommandFailed(format!("cannot write the reference: {e}")))
}

/// Write the bytes of the image under `sha` (bare or as a reference) to stdout
pub fn get(sha: &str, blob_service: Arc<dyn BlobService>) -> CliResult<()> {
    let blob = blob_service.get(sha)?;
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(&blob.data)
        .and_then(|()| stdout.flush())
        .map_err(|e| CliError::CommandFailed(format!("cannot write the image: {e}")))
}

/// Print one tab-separated line per stored image, largest first: bytes, MIME type, time stored
/// (UTC), sha256
pub fn list(blob_service: Arc<dyn BlobService>) -> CliResult<()> {
    let mut stdout = std::io::stdout().lock();
    for blob in blob_service.list()? {
        let line = writeln!(
            stdout,
            "{}\t{}\t{}\t{}",
            blob.size,
            blob.mime,
            blob.created_at.format("%Y-%m-%d %H:%M:%S"),
            blob.sha256
        );
        match line {
            Ok(()) => {}
            // The reader has what it wanted: `bkmr blob list | head`
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
            Err(e) => {
                return Err(CliError::CommandFailed(format!(
                    "cannot write the list: {e}"
                )))
            }
        }
    }
    Ok(())
}

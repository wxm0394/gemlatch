//! Byte budgets are enforced while reading, including files that grow during a read.
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};
pub const HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
pub const HTTP_WIRE_BYTES: usize = 20 * 1024 * 1024;
pub const TASK_INPUT_BYTES: usize = 1024 * 1024;
pub const TASK_STORE_BYTES: usize = 16 * 1024 * 1024;
pub const COMPACT_REPORT_BYTES: usize = 1024 * 1024;
pub const REPORT_BYTES: usize = 16 * 1024 * 1024;
pub const CDP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
pub const CDP_PENDING: usize = 32;
pub fn check_bytes(actual: usize, limit: usize, resource: &str) -> io::Result<()> {
    if actual > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("resource_limit: {resource} exceeds {limit} bytes"),
        ));
    }
    Ok(())
}
pub fn read_file(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "record must be a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    check_bytes(bytes.len(), limit, "record")?;
    Ok(bytes)
}
/// Serialize into a capped writer so an oversized value cannot allocate an
/// unbounded duplicate string before its size is checked.
pub fn encode_json(value: &impl serde::Serialize, limit: usize) -> io::Result<Vec<u8>> {
    struct Writer {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            check_bytes(
                self.bytes.len().saturating_add(bytes.len()),
                self.limit,
                "JSON output",
            )?;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut writer, value).map_err(io::Error::other)?;
    Ok(writer.bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_budget_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("data");
        std::fs::write(&path, [0; 9]).unwrap();
        assert_eq!(read_file(&path, 9).unwrap().len(), 9);
        assert_eq!(
            read_file(&path, 8).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

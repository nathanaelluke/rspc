//! Reads the few files rspc needs from a downloaded archive.
use anyhow::{Context, Result, bail, ensure};
use std::io::Read;

fn number(bytes: &[u8], at: usize, size: usize) -> Result<usize> {
    let bytes = at
        .checked_add(size)
        .and_then(|end| bytes.get(at..end))
        .context("the archive is damaged")?;
    Ok(bytes
        .iter()
        .rev()
        .fold(0, |value, byte| value << 8 | usize::from(*byte)))
}

/// The contents of all files whose name is wanted, at most `limit` bytes.
pub fn files(bytes: &[u8], wanted: impl Fn(&str) -> bool, limit: u64) -> Result<Vec<Vec<u8>>> {
    // The directory at the end is found through its closing record.
    let end = (0..=bytes.len().saturating_sub(22))
        .rev()
        .take(66_000)
        .find(|&at| bytes[at..].starts_with(b"PK\x05\x06"))
        .context("the archive has no directory")?;
    let count = number(bytes, end + 10, 2)?;
    let mut at = number(bytes, end + 16, 4)?;
    let mut left = limit;
    let mut found = Vec::new();
    for _ in 0..count {
        ensure!(
            bytes
                .get(at..)
                .is_some_and(|rest| rest.starts_with(b"PK\x01\x02")),
            "the archive is damaged"
        );
        let method = number(bytes, at + 10, 2)?;
        let packed = number(bytes, at + 20, 4)?;
        let unpacked = number(bytes, at + 24, 4)?;
        let name_length = number(bytes, at + 28, 2)?;
        let extra = number(bytes, at + 30, 2)? + number(bytes, at + 32, 2)?;
        let header = number(bytes, at + 42, 4)?;
        let name = bytes
            .get(at + 46..at + 46 + name_length)
            .context("the archive is damaged")?;
        at += 46 + name_length + extra;
        if !wanted(&String::from_utf8_lossy(name)) {
            continue;
        }
        ensure!(unpacked as u64 <= left, "the archive is too large");
        let local = bytes
            .get(header..)
            .filter(|record| record.starts_with(b"PK\x03\x04"))
            .context("the archive is damaged")?;
        let start = 30 + number(local, 26, 2)? + number(local, 28, 2)?;
        let data = start
            .checked_add(packed)
            .and_then(|end| local.get(start..end))
            .context("the archive is damaged")?;
        let mut contents = Vec::new();
        match method {
            0 => data.take(unpacked as u64 + 1).read_to_end(&mut contents)?,
            8 => flate2::read::DeflateDecoder::new(data)
                .take(unpacked as u64 + 1)
                .read_to_end(&mut contents)?,
            _ => bail!("the archive uses an unknown compression; unpack it first"),
        };
        ensure!(contents.len() == unpacked, "the archive is damaged");
        left -= unpacked as u64;
        found.push(contents);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn archive(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let (mut out, mut directory) = (Vec::new(), Vec::new());
        for (name, contents, deflate) in files {
            let data = if *deflate {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(contents).unwrap();
                encoder.finish().unwrap()
            } else {
                contents.to_vec()
            };
            let header = out.len() as u32;
            let method = if *deflate { 8_u16 } else { 0 };
            let mut common = Vec::new();
            common.extend([20, 0, 0, 0]);
            common.extend(method.to_le_bytes());
            common.extend([0; 8]);
            common.extend((data.len() as u32).to_le_bytes());
            common.extend((contents.len() as u32).to_le_bytes());
            common.extend((name.len() as u16).to_le_bytes());
            common.extend([0, 0]);
            out.extend(b"PK\x03\x04");
            out.extend(&common);
            out.extend(name.as_bytes());
            out.extend(&data);
            directory.extend(b"PK\x01\x02\x14\x00");
            directory.extend(&common);
            directory.extend([0; 10]);
            directory.extend(header.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let start = out.len() as u32;
        let count = files.len() as u16;
        out.extend(&directory);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend((directory.len() as u32).to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    #[test]
    fn wanted_files_are_read_and_damage_is_reported() {
        let zip = archive(&[
            ("folder/a.json", b"stored", false),
            ("folder/readme.pdf", b"ignored", false),
            ("b.json", "deflated ".repeat(50).as_bytes(), true),
        ]);
        let json = |name: &str| name.ends_with(".json");
        let read = files(&zip, json, 1000).unwrap();
        assert_eq!(
            read,
            [b"stored".to_vec(), "deflated ".repeat(50).into_bytes()]
        );
        assert!(files(&zip, json, 100).is_err());
        let mut bad_header = zip.clone();
        bad_header[0] = 0;
        assert!(files(&bad_header, json, 1000).is_err());
        let mut bad_length = zip.clone();
        let directory = number(&zip, zip.len() - 6, 4).unwrap();
        bad_length[directory + 24] += 1;
        assert!(files(&bad_length, json, 1000).is_err());
        for length in 0..zip.len() {
            let _ = files(&zip[..length], json, 1000);
        }
        for at in 0..zip.len() {
            let mut damaged = zip.clone();
            damaged[at] ^= 0xff;
            let _ = files(&damaged, json, 1000);
        }
    }
}

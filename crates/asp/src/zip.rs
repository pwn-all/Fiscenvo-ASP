//! The files of a ZIP archive, stored or deflated: the archives of the official rules (`rules`) and what the Peppol
//! Testbed hands out (`testbed`). No encryption, no ZIP64.

use std::io::Read;

pub struct File<'a> {
    pub name: String,
    method: usize,
    crc: usize,
    packed: &'a [u8],
}

/// The files that the archive's directory names, in its order; None when it is cut short.
pub fn files(zip: &[u8]) -> Option<Vec<File<'_>>> {
    let at = |o: usize, n: usize| -> Option<usize> {
        let b = zip.get(o..o.checked_add(n)?)?;
        Some(b.iter().rev().fold(0, |v, x| v << 8 | usize::from(*x)))
    };
    let end = zip.windows(4).rposition(|w| w == b"PK\x05\x06")?;
    let mut o = at(end + 16, 4)?;
    let mut out = Vec::new();
    for _ in 0..at(end + 10, 2)? {
        let (len, extra, comment) = (at(o + 28, 2)?, at(o + 30, 2)?, at(o + 32, 2)?);
        let local = at(o + 42, 4)?;
        let data = local + 30 + at(local + 26, 2)? + at(local + 28, 2)?;
        out.push(File {
            name: String::from_utf8_lossy(zip.get(o + 46..o + 46 + len)?).into_owned(),
            method: at(o + 10, 2)?,
            crc: at(o + 16, 4)?,
            packed: zip.get(data..data + at(o + 20, 4)?)?,
        });
        o += 46 + len + extra + comment;
    }
    Some(out)
}

/// What is in an archive: name and content of each file, of `max` bytes at most all together. (Folders are left out.)
pub fn unpack(zip: &[u8], mut max: u64) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut out = Vec::new();
    for f in files(zip).ok_or("the archive is cut short")? {
        if !f.name.ends_with('/') {
            let content = f.read(max).map_err(|e| format!("{}: {e}", f.name))?;
            max -= content.len() as u64;
            out.push((f.name, content));
        }
    }
    Ok(out)
}

impl File<'_> {
    /// Its content, of `max` bytes at most, byte for byte as it was packed.
    pub fn read(&self, max: u64) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        match self.method {
            0 => self.packed.take(max + 1).read_to_end(&mut out),
            8 => flate2::read::DeflateDecoder::new(self.packed).take(max + 1).read_to_end(&mut out),
            m => return Err(format!("compression method {m}")),
        }
        .map_err(|e| e.to_string())?;
        if out.len() as u64 > max {
            return Err(format!("larger than {max} bytes"));
        }
        let mut crc = flate2::Crc::new();
        crc.update(&out);
        if crc.sum() as usize != self.crc {
            return Err("damaged: its checksum is another".into());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_read_as_they_were_packed_or_not_at_all() {
        // Two files, one stored and one deflated, as `zip` writes them.
        let zip = include_bytes!("../tests/fixtures/two-files.zip");
        let read = |zip: &[u8]| -> Vec<(String, Result<Vec<u8>, String>)> {
            files(zip).unwrap().iter().map(|f| (f.name.clone(), f.read(180))).collect()
        };
        let whole = [("a.txt".into(), Ok(b"stored".to_vec())), ("b.txt".into(), Ok(b"deflated ".repeat(20)))];
        assert_eq!(read(zip), whole);
        assert_eq!(files(zip).unwrap()[1].read(179).unwrap_err(), "larger than 179 bytes");
        // Both together.
        assert_eq!(unpack(zip, 186).unwrap(), whole.map(|(name, content)| (name, content.unwrap())));
        assert_eq!(unpack(zip, 185).unwrap_err(), "b.txt: larger than 179 bytes");
        assert!(files(b"PK").is_none() && files(&zip[..zip.len() - 30]).is_none());
        // One byte of the stored file.
        let mut other = zip.to_vec();
        other[zip.windows(6).position(|w| w == b"stored").unwrap()] ^= 1;
        assert!(read(&other)[0].1.as_ref().unwrap_err().starts_with("damaged"));
    }
}

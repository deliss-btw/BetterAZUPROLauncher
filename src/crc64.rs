use std::io::{self, Read};

const fn table() -> [u64; 256] {
    let mut values = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut value = i as u64;
        let mut bit = 0;
        while bit < 8 {
            value = (value >> 1)
                ^ if value & 1 != 0 {
                    0xc96c5795d7870f42
                } else {
                    0
                };
            bit += 1;
        }
        values[i] = value;
        i += 1;
    }
    values
}

const TABLE: [u64; 256] = table();

#[derive(Clone)]
pub struct Crc64(u64);

impl Crc64 {
    pub fn new() -> Self {
        Self(u64::MAX)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = TABLE[(self.0 as u8 ^ byte) as usize] ^ (self.0 >> 8);
        }
    }

    pub fn finish(self) -> u64 {
        !self.0
    }
}

pub fn read(
    mut reader: impl Read,
    mut progress: impl FnMut(usize) -> io::Result<()>,
) -> io::Result<u64> {
    let mut crc = Crc64::new();
    let mut buffer = [0; 256 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(crc.finish());
        }
        crc.update(&buffer[..count]);
        progress(count)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xz_vectors_and_streaming() {
        assert_eq!(read(&b""[..], |_| Ok(())).unwrap(), 0);
        assert_eq!(
            read(&b"123456789"[..], |_| Ok(())).unwrap(),
            0x995dc9bbdf1939fa
        );
        let mut crc = Crc64::new();
        crc.update(b"1234");
        crc.update(b"56789");
        assert_eq!(crc.finish(), 0x995dc9bbdf1939fa);
    }
}

#[cfg(test)]
mod installed_tests {
    use super::*;

    #[test]
    #[ignore = "requires AZUPRO_TEST_ROOT pointing at an installed game"]
    fn matches_official_manifest() {
        let root = std::path::PathBuf::from(
            std::env::var_os("AZUPRO_TEST_ROOT").expect("AZUPRO_TEST_ROOT"),
        );
        let manifest = crate::manifest::Manifest::load(&root).unwrap();
        let samples: Vec<_> = manifest
            .files
            .iter()
            .filter(|entry| {
                let size = entry.size().unwrap();
                size > 0 && size < 64 * 1024
            })
            .take(12)
            .collect();
        assert_eq!(samples.len(), 12);
        for entry in samples {
            let file =
                std::fs::File::open(crate::manifest::checked_path(&root, &entry.path).unwrap())
                    .unwrap();
            assert_eq!(
                read(file, |_| Ok(())).unwrap(),
                entry.hash().unwrap(),
                "{}",
                entry.path
            );
        }
    }
}

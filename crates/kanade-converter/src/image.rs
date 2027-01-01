//! A self-contained dictionary for local builds. The digest detects damage
//! during storage or copying. It does not authenticate an external publisher.
use crate::{Dictionary, DictionaryError};
use sha2::{Digest, Sha256};

impl Dictionary {
    pub const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024 + 32;

    pub fn image(&self) -> Result<Vec<u8>, DictionaryError> {
        let mut bytes = self.pack()?;
        let digest = Sha256::digest(&bytes);
        bytes.extend_from_slice(&digest);
        Ok(bytes)
    }

    pub fn from_image(image: &[u8]) -> Result<Self, DictionaryError> {
        if !(32..=Self::MAX_IMAGE_BYTES).contains(&image.len()) {
            return Err(DictionaryError::Packed);
        }
        let (bytes, digest) = image.split_at(image.len() - 32);
        if &Sha256::digest(bytes)[..] != digest {
            return Err(DictionaryError::Packed);
        }
        let dictionary = Self::unpack(bytes)?;
        if dictionary.is_empty() {
            return Err(DictionaryError::Packed);
        }
        Ok(dictionary)
    }
}

use std::{
    env,
    fs::File,
    io::{self, Read},
    path::Path,
};

const DISTRIBUTION_HASH: &str = include_str!("../../../data/kanade.knd.sha256");

fn read_image(reader: impl Read, pinned: bool) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(Dictionary::MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > Dictionary::MAX_IMAGE_BYTES
        || (pinned
            && Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
                != DISTRIBUTION_HASH.trim())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

fn regular(path: &Path) -> io::Result<File> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() || metadata.len() > Dictionary::MAX_IMAGE_BYTES as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    File::open(path)
}

impl Dictionary {
    fn decode_image(bytes: &[u8]) -> io::Result<Self> {
        Self::from_image(bytes).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    /// Check both the release digest and the internal structure before publishing a file.
    pub fn unpack_distribution(archive: &Path) -> io::Result<Vec<u8>> {
        let bytes = read_image(flate2::read::MultiGzDecoder::new(regular(archive)?), true)?;
        Self::decode_image(&bytes)?;
        Ok(bytes)
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        Self::decode_image(&read_image(regular(path)?, false)?)
    }

    /// Installed engines use their own release's dictionary even if started from a checkout.
    pub fn open_default() -> io::Result<Self> {
        let exe = env::current_exe()?;
        let dir = exe.parent().ok_or(io::ErrorKind::NotFound)?;
        let bundled = if dir.ends_with("Contents/MacOS") {
            dir.with_file_name("Resources").join("dict/kanade.knd")
        } else {
            dir.join("dict/kanade.knd")
        };
        if !dir.ends_with("Contents/MacOS") && !bundled.try_exists()? {
            if let Some(file) = env::var_os("KANADE_RUST_DICTIONARY") {
                return Self::open(Path::new(&file));
            }
            if let Some(root) = env::var_os("KANADE_WORKSPACE_ROOT") {
                let root = Path::new(&root);
                let built = root.join("artifacts/dict/kanade.knd");
                if built.try_exists()? {
                    return Self::decode_image(&read_image(regular(&built)?, true)?);
                }
                let archive = regular(&root.join("data/kanade.knd.gz"))?;
                return Self::decode_image(&read_image(
                    flate2::read::MultiGzDecoder::new(archive),
                    true,
                )?);
            }
        }
        Self::decode_image(&read_image(regular(&bundled)?, true)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_changed_cost_and_an_incomplete_footer_are_rejected() {
        let dict = Dictionary::parse("1\n0\n", &["あ\t0\t0\t1\t亜\n"]).unwrap();
        let mut image = dict.image().unwrap();
        assert_eq!(Dictionary::from_image(&image).unwrap().len(), 1);
        assert!(Dictionary::from_image(&image[..image.len() - 1]).is_err());
        image[24] ^= 1;
        assert!(Dictionary::from_image(&image).is_err());
        assert!(Dictionary::from_image(&[]).is_err());
    }
}

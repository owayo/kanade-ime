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

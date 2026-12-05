//! Distinct types for mapblob and chkblob hashes, raw chks and encoded chks, so
//! one can never be passed where another is expected. An [`EncodedChkblob`]
//! carries the hash it was stored under; only decoding it checks that.
//!
//! Everything is synchronous because encoding, decoding and hashing are
//! CPU-bound; async callers use `spawn_blocking`.

mod hash;

use std::fmt;
use std::io;

pub use hash::{ChkblobHash, InvalidHash, MapblobHash};

const LEVEL: i32 = 15;

/// Bounds what a corrupt frame header can make us allocate. Real chks reach
/// almost 256 MiB, so a tighter limit would make those maps unreadable.
pub const MAX_CHK_SIZE: usize = 512 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("{0}")]
    Corrupt(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Clone, PartialEq, Eq)]
pub struct Chkblob {
    bytes: Vec<u8>,
    hash: ChkblobHash,
}

impl Chkblob {
    pub fn new(bytes: Vec<u8>) -> Self {
        let hash = ChkblobHash::of(&bytes);
        Self { bytes, hash }
    }

    pub fn hash(&self) -> ChkblobHash {
        self.hash
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn expect_hash(self, expected: ChkblobHash) -> Result<Self, BlobError> {
        if self.hash == expected {
            Ok(self)
        } else {
            Err(BlobError::Corrupt(format!(
                "chk hashes to {}, expected {expected}",
                self.hash
            )))
        }
    }

    /// Decodes its own output, so nothing unreadable is ever stored. Older
    /// Postgres rows encode the same chk to different bytes, so compare
    /// chkblobs by hash, never by encoded bytes.
    pub fn encode(&self) -> Result<EncodedChkblob, BlobError> {
        let bytes = zstd::bulk::compress(&self.bytes, LEVEL)?;
        let encoded = EncodedChkblob {
            bytes,
            hash: self.hash,
        };
        encoded.decode()?;
        Ok(encoded)
    }
}

impl fmt::Debug for Chkblob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chkblob")
            .field("hash", &self.hash)
            .field("len", &self.bytes.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct EncodedChkblob {
    bytes: Vec<u8>,
    hash: ChkblobHash,
}

impl EncodedChkblob {
    /// Unchecked until [`EncodedChkblob::decode`].
    pub fn from_stored(bytes: Vec<u8>, hash: ChkblobHash) -> Self {
        Self { bytes, hash }
    }

    pub fn hash(&self) -> ChkblobHash {
        self.hash
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Sizes the output from the frame header rather than taking a length,
    /// so readers need nothing but the stored bytes.
    pub fn decode(&self) -> Result<Chkblob, BlobError> {
        let corrupt = |why: String| BlobError::Corrupt(format!("chkblob {}: {why}", self.hash));

        let size = match zstd::zstd_safe::get_frame_content_size(&self.bytes) {
            Ok(Some(size)) => size,
            Ok(None) => return Err(corrupt("zstd frame does not record its size".into())),
            Err(_) => return Err(corrupt("not a zstd frame".into())),
        };
        if size > MAX_CHK_SIZE as u64 {
            return Err(corrupt(format!(
                "claims {size} bytes, over the {MAX_CHK_SIZE} limit"
            )));
        }
        let size = size as usize;

        let bytes =
            zstd::bulk::decompress(&self.bytes, size).map_err(|e| corrupt(e.to_string()))?;
        if bytes.len() != size {
            return Err(corrupt(format!(
                "decodes to {} bytes, frame says {size}",
                bytes.len()
            )));
        }
        let chk = Chkblob::new(bytes);
        if chk.hash != self.hash {
            return Err(corrupt(format!("decodes to a chk hashing to {}", chk.hash)));
        }
        Ok(chk)
    }
}

impl fmt::Debug for EncodedChkblob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncodedChkblob")
            .field("hash", &self.hash)
            .field("len", &self.bytes.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chk() -> Chkblob {
        Chkblob::new(b"VER \x02\x00\x00\x00\xcd\x00".repeat(100))
    }

    #[test]
    fn a_chkblob_is_addressed_by_the_hash_of_its_bytes() {
        let chk = chk();
        assert_eq!(chk.hash(), ChkblobHash::of(chk.as_bytes()));
        assert_eq!(chk.clone().expect_hash(chk.hash()).unwrap(), chk);
        let other = ChkblobHash::of(b"another chk");
        let err = chk.expect_hash(other).unwrap_err().to_string();
        assert!(err.contains(&other.to_string()), "{err}");
    }

    #[test]
    fn encoding_matches_postgres_and_round_trips() {
        let chk = chk();
        let encoded = chk.encode().unwrap();

        assert_eq!(encoded.hash(), chk.hash());
        assert_eq!(
            encoded.as_bytes(),
            zstd::bulk::compress(chk.as_bytes(), 15).unwrap()
        );
        assert_eq!(
            zstd::bulk::decompress(encoded.as_bytes(), chk.len()).unwrap(),
            chk.as_bytes()
        );
        assert_eq!(encoded.decode().unwrap(), chk);

        let stored = EncodedChkblob::from_stored(encoded.clone().into_bytes(), chk.hash());
        assert_eq!(stored.decode().unwrap(), chk);
    }

    #[test]
    fn decode_rejects_other_chks_garbage_and_size_bombs() {
        let chk = Chkblob::new(b"the real chk".to_vec());
        let other = Chkblob::new(b"not the chk!".to_vec()).encode().unwrap();

        let stored = EncodedChkblob::from_stored(other.into_bytes(), chk.hash());
        assert!(matches!(stored.decode(), Err(BlobError::Corrupt(_))));

        let raw = EncodedChkblob::from_stored(chk.as_bytes().to_vec(), chk.hash());
        assert!(matches!(raw.decode(), Err(BlobError::Corrupt(_))));

        // Magic, a single-segment header with an 8-byte content size, and one
        // empty last block: a frame that claims a size it doesn't contain.
        let mut bomb = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
        bomb.extend_from_slice(&(MAX_CHK_SIZE as u64 + 1).to_le_bytes());
        bomb.extend_from_slice(&[0x01, 0x00, 0x00]);
        assert_eq!(
            zstd::zstd_safe::get_frame_content_size(&bomb).ok(),
            Some(Some(MAX_CHK_SIZE as u64 + 1))
        );
        let bomb = EncodedChkblob::from_stored(bomb, ChkblobHash::from_bytes([0; 32]));
        let err = bomb.decode().unwrap_err().to_string();
        assert!(err.contains("limit"), "{err}");
    }

    #[test]
    fn the_largest_real_chks_decode() {
        let chk = Chkblob::new(vec![0u8; 268_418_363]);
        let stored = EncodedChkblob::from_stored(
            zstd::bulk::compress(chk.as_bytes(), 1).unwrap(),
            chk.hash(),
        );
        assert_eq!(stored.decode().unwrap().len(), chk.len());
    }
}

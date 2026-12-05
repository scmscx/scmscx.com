use std::fmt;
use std::str::FromStr;

use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
#[error("not a lowercase sha256 hex digest: {0:?}")]
pub struct InvalidHash(String);

/// Parses only lowercase hex, the one form keys are stored under, so a key
/// that round-trips through a string is always the same key.
fn parse_hex(s: &str) -> Result<[u8; 32], InvalidHash> {
    let invalid = || InvalidHash(s.to_string());
    let digit = |c: u8| match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        _ => Err(invalid()),
    };
    let s_bytes = s.as_bytes();
    if s_bytes.len() != 64 {
        return Err(invalid());
    }
    let mut out = [0u8; 32];
    for (byte, [hi, lo]) in out.iter_mut().zip(s_bytes.as_chunks::<2>().0) {
        *byte = digit(*hi)? << 4 | digit(*lo)?;
    }
    Ok(out)
}

fn write_hex(bytes: &[u8; 32], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for b in bytes {
        write!(f, "{b:02x}")?;
    }
    Ok(())
}

macro_rules! sha256_key {
    ($name:ident) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name([u8; 32]);

        impl $name {
            pub const fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            pub const fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }
        }

        impl FromStr for $name {
            type Err = InvalidHash;

            fn from_str(s: &str) -> Result<Self, InvalidHash> {
                parse_hex(s).map(Self)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(&self.0, f)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($name))
            }
        }
    };
}

sha256_key!(MapblobHash);
sha256_key!(ChkblobHash);

impl ChkblobHash {
    pub(crate) fn of(chk: &[u8]) -> Self {
        Self(Sha256::digest(chk).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "c3a34f4c516ba58e51575b3765337d5b000433bb1943ec0e42f516c1c3bb6eab";

    #[test]
    fn round_trips_through_its_string_form() {
        let hash: ChkblobHash = HEX.parse().unwrap();
        assert_eq!(hash.to_string(), HEX);
        assert_eq!(hash.as_bytes()[0], 0xc3);
        assert_eq!(format!("{hash:?}"), format!("ChkblobHash({HEX})"));
        assert_eq!(MapblobHash::from_bytes(*hash.as_bytes()).to_string(), HEX);
    }

    #[test]
    fn matches_the_usual_hex_digest() {
        assert_eq!(
            ChkblobHash::of(b"abc").to_string(),
            format!("{:x}", Sha256::digest(b"abc"))
        );
    }

    #[test]
    fn refuses_anything_but_64_lowercase_hex_digits() {
        for bad in [
            "",
            &HEX[1..],
            &format!("{HEX}0"),
            &HEX.to_uppercase(),
            &HEX.replace('c', "g"),
            "../../etc/passwd",
            &"é".repeat(32),
        ] {
            assert!(bad.parse::<ChkblobHash>().is_err(), "{bad:?}");
            assert!(bad.parse::<MapblobHash>().is_err(), "{bad:?}");
        }
    }
}

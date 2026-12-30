use aws_lc_rs::digest;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::fmt::Write as _;
use std::io::{self, Read};
use std::str::FromStr;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Algorithm {
    Sha256,
    Sha384,
    Sha512,
}

impl Algorithm {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "sha256" => Some(Self::Sha256),
            "sha384" => Some(Self::Sha384),
            "sha512" => Some(Self::Sha512),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha384 => "sha384",
            Self::Sha512 => "sha512",
        }
    }

    pub fn output_len(&self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Digest {
    algorithm: Algorithm,
    bytes: Vec<u8>,
}

impl Digest {
    pub fn parse(s: &str) -> Result<Self, DigestError> {
        let (algorithm_name, hex) = s
            .split_once(':')
            .ok_or_else(|| DigestError::InvalidFormat(s.to_string()))?;

        let algorithm = Algorithm::parse(algorithm_name)
            .ok_or_else(|| DigestError::UnsupportedAlgorithm(algorithm_name.to_string()))?;

        let bytes = decode_hex(hex).map_err(|reason| DigestError::InvalidHex {
            digest: s.to_string(),
            reason,
        })?;

        if bytes.len() != algorithm.output_len() {
            return Err(DigestError::InvalidHex {
                digest: s.to_string(),
                reason: format!(
                    "expected {} bytes for {}, got {}",
                    algorithm.output_len(),
                    algorithm.as_str(),
                    bytes.len()
                ),
            });
        }

        Ok(Self { algorithm, bytes })
    }
}

impl FromStr for Digest {
    type Err = DigestError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}",
            self.algorithm.as_str(),
            encode_hex(&self.bytes)
        )
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Digest::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Error)]
pub enum DigestError {
    #[error("digest `{0}` must use <algorithm>:<hex> format")]
    InvalidFormat(String),
    #[error("unsupported digest algorithm `{0}`")]
    UnsupportedAlgorithm(String),
    #[error("invalid digest `{}`: {}", .digest, .reason)]
    InvalidHex { digest: String, reason: String },
    #[error("failed to hash bytes: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    VerificationFailed(#[from] VerificationFailed),
}

#[derive(Debug, Error)]
#[error(
    "digest verification failed: expected {}:{}, got {}:{}",
    .algorithm.as_str(),
    encode_hex(.expected),
    .algorithm.as_str(),
    encode_hex(.actual)
)]
pub struct VerificationFailed {
    expected: Vec<u8>,
    actual: Vec<u8>,
    algorithm: Algorithm,
}

pub struct DigestVerifier<R> {
    reader: R,
    expected: Vec<u8>,
    algorithm: Algorithm,
    context: digest::Context,
}

impl<R: Read> DigestVerifier<R> {
    pub fn new(reader: R, expected: &Digest) -> Self {
        // The only place our Algorithm is mapped to aws-lc-rs, kept inside the
        // verifier so the Digest type stays independent of the crypto backend.
        let aws_lc_algorithm = match expected.algorithm {
            Algorithm::Sha256 => &digest::SHA256,
            Algorithm::Sha384 => &digest::SHA384,
            Algorithm::Sha512 => &digest::SHA512,
        };
        Self {
            reader,
            expected: expected.bytes.clone(),
            algorithm: expected.algorithm,
            context: digest::Context::new(aws_lc_algorithm),
        }
    }

    pub fn verify(self) -> Result<(), VerificationFailed> {
        let actual = self.context.finish();
        if actual.as_ref() == self.expected {
            Ok(())
        } else {
            Err(VerificationFailed {
                expected: self.expected,
                actual: actual.as_ref().to_vec(),
                algorithm: self.algorithm,
            })
        }
    }
}

impl<R: Read> Read for DigestVerifier<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.read(buffer)?;
        if read > 0 {
            self.context.update(&buffer[..read]);
        }
        Ok(read)
    }
}

pub fn verify_bytes(bytes: &[u8], expected: &Digest) -> Result<(), DigestError> {
    let mut verifier = DigestVerifier::new(bytes, expected);
    io::copy(&mut verifier, &mut io::sink()).map_err(DigestError::Io)?;
    verifier.verify().map_err(DigestError::VerificationFailed)
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("hex digest has an odd number of characters".to_string());
    }

    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let hex_byte = std::str::from_utf8(pair)
                .map_err(|error| format!("hex digest is not valid UTF-8: {}", error))?;
            u8::from_str_radix(hex_byte, 16)
                .map_err(|error| format!("invalid hex byte `{}`: {}", hex_byte, error))
        })
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            write!(hex, "{:02x}", byte).expect("writing to String cannot fail");
            hex
        })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn test_digest(tag: &str) -> Digest {
        let hash = digest::digest(&digest::SHA256, tag.as_bytes());
        Digest::parse(&format!("sha256:{}", encode_hex(hash.as_ref()))).unwrap()
    }

    #[test]
    fn parses_valid_digests() {
        for algorithm in [Algorithm::Sha256, Algorithm::Sha384, Algorithm::Sha512] {
            let hex = "ab".repeat(algorithm.output_len());
            let digest = Digest::parse(&format!("{}:{}", algorithm.as_str(), hex)).unwrap();
            assert_eq!(digest.algorithm, algorithm);
            assert_eq!(digest.bytes.len(), algorithm.output_len());
        }
    }

    #[test]
    fn rejects_invalid_digests() {
        for invalid in [
            "",
            "sha256",
            "sha256:",
            "md5:abcd",
            "sha256:xyz",
            "sha256:abc",
            "sha256:abcd",
            "../../../etc",
            "/etc/passwd",
            "sha256:../../../etc",
            "sha256:/etc",
            "sha256:..",
        ] {
            assert!(
                Digest::parse(invalid).is_err(),
                "should reject `{}`",
                invalid
            );
        }
    }

    #[test]
    fn display_is_canonical_lowercase() {
        let uppercase = format!("sha256:{}", "AB".repeat(32));
        let digest = Digest::parse(&uppercase).unwrap();
        assert_eq!(digest.to_string(), format!("sha256:{}", "ab".repeat(32)));
    }

    #[test]
    fn display_round_trips_through_parse() {
        let digest = test_digest("round-trip");
        assert_eq!(Digest::parse(&digest.to_string()).unwrap(), digest);
    }

    #[test]
    fn serde_round_trip() {
        let digest = test_digest("serde");
        let json = serde_json::to_string(&digest).unwrap();
        assert_eq!(json, format!("\"{}\"", digest));
        let parsed: Digest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, digest);
    }
}

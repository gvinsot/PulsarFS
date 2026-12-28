//! The key of an instance. Its fingerprint is the identity that operators and
//! ballots use, so nobody can use the name of another machine without its
//! private directory.
use crate::rpc::{encode, invalid};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read};

pub type Nonce = [u8; 32];

pub fn nonce() -> io::Result<Nonce> {
    let mut bytes = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn fingerprint(key: &[u8; 32]) -> u128 {
    let digest = blake3::derive_key("PulsarFS instance identity 1", key);
    u128::from_be_bytes(digest[..16].try_into().expect("16 bytes"))
}

/// Never print or send this value.
#[derive(Clone, Serialize, Deserialize)]
pub struct Secret([u8; 32]);

impl Secret {
    pub fn create() -> io::Result<Self> {
        nonce().map(Self)
    }

    pub fn id(&self) -> u128 {
        fingerprint(SigningKey::from_bytes(&self.0).verifying_key().as_bytes())
    }

    /// Each purpose has its own label, so that a signature has one meaning.
    pub fn sign(&self, purpose: &str, value: &impl Serialize) -> io::Result<Seal> {
        let key = SigningKey::from_bytes(&self.0);
        Ok(Seal {
            key: key.verifying_key().to_bytes(),
            signature: key.sign(&encode(&(purpose, value))?).to_bytes().to_vec(),
        })
    }
}

/// A signature and the public key for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seal {
    key: [u8; 32],
    signature: Vec<u8>,
}

impl Seal {
    /// Return the identity that signed this value.
    pub fn signer(&self, purpose: &str, value: &impl Serialize) -> io::Result<u128> {
        let bytes = encode(&(purpose, value))?;
        let signature = Signature::from_slice(&self.signature).map_err(invalid)?;
        VerifyingKey::from_bytes(&self.key)
            .and_then(|key| key.verify_strict(&bytes, &signature))
            .map_err(|_| invalid("invalid signature"))?;
        Ok(fingerprint(&self.key))
    }
}

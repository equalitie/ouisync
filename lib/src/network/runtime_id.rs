//! These structures are used to generate ephemeral id that uniquely identifies a replica. Changes
//! every time the replica is restarted. The cryptography involved is to ensure one replica can't
//! claim to be another one.

use crate::crypto::{
    Digest, Hashable,
    sign::{Keypair, PublicKey, Signature},
};
use ouisync_macros::api;
use ouisync_redact::{RedactDebug, write_redacted_display};
use rand::{CryptoRng, Rng};
use serde::{Deserialize, Serialize};
use std::{fmt, io};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub struct SecretRuntimeId {
    keypair: Keypair,
}

impl SecretRuntimeId {
    pub fn generate<R: Rng + CryptoRng>(rng: &mut R) -> Self {
        Self {
            keypair: Keypair::generate(rng),
        }
    }

    pub fn random() -> Self {
        Self {
            keypair: Keypair::random(),
        }
    }

    pub fn public(&self) -> PublicRuntimeId {
        PublicRuntimeId {
            public: self.keypair.public_key(),
        }
    }
}

impl From<Keypair> for SecretRuntimeId {
    fn from(keypair: Keypair) -> Self {
        Self { keypair }
    }
}

#[derive(PartialEq, Eq, Ord, PartialOrd, Hash, Clone, Copy, Deserialize, Serialize)]
#[serde(transparent)]
#[api(repr(Bytes))]
pub struct PublicRuntimeId {
    public: PublicKey,
}

impl PublicRuntimeId {
    async fn read_from<R>(io: &mut R) -> io::Result<Self>
    where
        R: AsyncRead + Unpin,
    {
        let bytes = read_bytes::<{ PublicKey::SIZE }, R>(io).await?;
        Ok(Self {
            public: bytes
                .as_slice()
                .try_into()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        })
    }

    async fn write_into<W>(&self, io: &mut W) -> io::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        io.write_all(self.public.as_ref()).await
    }

    pub fn as_public_key(&self) -> &PublicKey {
        &self.public
    }
}

impl fmt::Debug for PublicRuntimeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.public, f)
    }
}

// Runtime ids are redacted because they identify peers (including us) across connections and
// repositories. The token is derived from the whole id (not from its truncated `Debug` form) so
// different ids get different tokens.
impl RedactDebug for PublicRuntimeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted_display(&self.public, f)
    }
}

impl AsRef<[u8]> for PublicRuntimeId {
    fn as_ref(&self) -> &[u8] {
        self.public.as_ref()
    }
}

impl Hashable for PublicRuntimeId {
    fn update_hash<S: Digest>(&self, state: &mut S) {
        self.public.update_hash(state)
    }
}

pub async fn exchange<W, R>(
    our_runtime_id: &SecretRuntimeId,
    writer: &mut W,
    reader: &mut R,
) -> io::Result<PublicRuntimeId>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let our_challenge: [u8; 32] = rand::random();

    writer.write_all(&our_challenge).await?;
    our_runtime_id.public().write_into(writer).await?;

    let their_challenge: [_; 32] = read_bytes(reader).await?;
    let their_runtime_id = PublicRuntimeId::read_from(reader).await?;

    let our_signature = our_runtime_id.keypair.sign(&to_sign(&their_challenge));

    writer.write_all(&our_signature.to_bytes()).await?;

    let their_signature: [_; Signature::SIZE] = read_bytes(reader).await?;
    let their_signature = Signature::from(&their_signature);

    if !their_runtime_id
        .public
        .verify(&to_sign(&our_challenge), &their_signature)
    {
        return Err(io::Error::other("Failed to verify runtime ID"));
    }

    Ok(their_runtime_id)
}

const TO_SIGN_PREFIX: &[u8; 10] = b"runtime-id";

fn to_sign(buf: &[u8; 32]) -> [u8; 32 + TO_SIGN_PREFIX.len()] {
    let mut out = [0u8; 32 + TO_SIGN_PREFIX.len()];
    out[..TO_SIGN_PREFIX.len()].clone_from_slice(TO_SIGN_PREFIX);
    out[TO_SIGN_PREFIX.len()..].clone_from_slice(buf);
    out
}

async fn read_bytes<const N: usize, R>(io: &mut R) -> io::Result<[u8; N]>
where
    R: AsyncRead + Unpin,
{
    let mut out = [0u8; N];
    io.read_exact(&mut out).await?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouisync_redact::{Redacted, with_redaction};

    #[test]
    fn redact() {
        let id0 = SecretRuntimeId::random().public();
        let id1 = SecretRuntimeId::random().public();

        let token0 = format!("{:?}", Redacted::new(id0));
        assert!(!token0.contains(&format!("{:?}", id0)));
        assert_eq!(format!("{:?}", Redacted::new(id0)), token0);
        assert_ne!(format!("{:?}", Redacted::new(id1)), token0);

        assert_eq!(
            with_redaction(false, || format!("{:?}", Redacted::new(id0))),
            format!("{:?}", id0.as_public_key())
        );
    }
}

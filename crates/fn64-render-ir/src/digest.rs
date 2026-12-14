use core::fmt;

use sha2::{Digest, Sha256};
use xxhash_rust::xxh3::Xxh3;

/// One fast 128-bit content identity for runtime-only comparisons.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FastContentDigest(u128);

impl FastContentDigest {
    pub fn hash(domain: &[u8], fields: &[&[u8]]) -> Self {
        let mut hash = Xxh3::new();
        hash.update(domain);
        for field in fields {
            hash.update(&(field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        Self(hash.digest128())
    }

    pub const fn as_bytes(self) -> [u8; 16] {
        self.0.to_be_bytes()
    }
}

impl fmt::Debug for FastContentDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "xxh3-128:{:032x}", self.0)
    }
}

/// Domain-separated identity for a GPU-resident color-target write whose host
/// bytes were deferred under `DpcReadbackMode::DeferredGpuResident`.
///
/// Distinct from [`ContentDigest`] and [`FastContentDigest`]: it never
/// masquerades as a hash of host bytes and is rejected by conformance paths
/// requiring [`WriteContentDigest::as_sha256`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeferredGpuWriteToken(u128);

impl DeferredGpuWriteToken {
    pub fn derive(domain: &[u8], fields: &[&[u8]]) -> Self {
        let mut hash = Xxh3::new();
        hash.update(domain);
        for field in fields {
            hash.update(&(field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        Self(hash.digest128())
    }

    pub const fn as_bytes(self) -> [u8; 16] {
        self.0.to_be_bytes()
    }
}

impl fmt::Debug for DeferredGpuWriteToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "gpu-deferred:{:032x}", self.0)
    }
}

/// Content identity carried by one [`crate::CompletedWrite`].
///
/// Cryptographic SHA-256 [`ContentDigest`] is kept at wire/conformance and
/// frozen-TMEM boundaries; runtime renderer-to-guest transport equality uses
/// [`FastContentDigest`] (XXH3-128), matching [`crate::CapturedGuestRead`].
/// Play-mode zero-readback GPU writes carry [`DeferredGpuWriteToken`], making
/// deferred GPU residency explicit at the type level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WriteContentDigest {
    Sha256(ContentDigest),
    FastXxh3(FastContentDigest),
    DeferredGpuResident(DeferredGpuWriteToken),
}

impl WriteContentDigest {
    /// Returns the underlying SHA-256 digest when this identity is SHA-256.
    pub const fn as_sha256(self) -> Option<ContentDigest> {
        match self {
            Self::Sha256(digest) => Some(digest),
            Self::FastXxh3(_) | Self::DeferredGpuResident(_) => None,
        }
    }

    /// Returns `true` when this write stayed GPU-resident without host-byte
    /// materialization.
    pub const fn is_deferred_gpu_resident(self) -> bool {
        matches!(self, Self::DeferredGpuResident(_))
    }

    /// Appends canonical, domain-separated bytes for this digest into `out`.
    /// SHA-256 variants append their raw 32 bytes (preserving existing wire
    /// encodings); XXH3-128 and deferred GPU-resident variants append distinct
    /// 4-byte domain prefixes + 16 bytes.
    pub fn extend_canonical_bytes(self, out: &mut Vec<u8>) {
        match self {
            Self::Sha256(digest) => out.extend_from_slice(digest.as_ref()),
            Self::FastXxh3(digest) => {
                out.extend_from_slice(b"xxh3");
                out.extend_from_slice(&digest.as_bytes());
            }
            Self::DeferredGpuResident(token) => {
                out.extend_from_slice(b"gpud");
                out.extend_from_slice(&token.as_bytes());
            }
        }
    }
}

impl From<ContentDigest> for WriteContentDigest {
    fn from(digest: ContentDigest) -> Self {
        Self::Sha256(digest)
    }
}

impl From<FastContentDigest> for WriteContentDigest {
    fn from(digest: FastContentDigest) -> Self {
        Self::FastXxh3(digest)
    }
}

impl From<DeferredGpuWriteToken> for WriteContentDigest {
    fn from(token: DeferredGpuWriteToken) -> Self {
        Self::DeferredGpuResident(token)
    }
}

impl PartialEq<ContentDigest> for WriteContentDigest {
    fn eq(&self, other: &ContentDigest) -> bool {
        matches!(self, Self::Sha256(digest) if digest == other)
    }
}

impl PartialEq<WriteContentDigest> for ContentDigest {
    fn eq(&self, other: &WriteContentDigest) -> bool {
        matches!(other, WriteContentDigest::Sha256(digest) if digest == self)
    }
}

impl PartialEq<FastContentDigest> for WriteContentDigest {
    fn eq(&self, other: &FastContentDigest) -> bool {
        matches!(self, Self::FastXxh3(digest) if digest == other)
    }
}

impl PartialEq<WriteContentDigest> for FastContentDigest {
    fn eq(&self, other: &WriteContentDigest) -> bool {
        matches!(other, WriteContentDigest::FastXxh3(digest) if digest == self)
    }
}

impl PartialEq<DeferredGpuWriteToken> for WriteContentDigest {
    fn eq(&self, other: &DeferredGpuWriteToken) -> bool {
        matches!(self, Self::DeferredGpuResident(token) if token == other)
    }
}

impl PartialEq<WriteContentDigest> for DeferredGpuWriteToken {
    fn eq(&self, other: &WriteContentDigest) -> bool {
        matches!(other, WriteContentDigest::DeferredGpuResident(token) if token == self)
    }
}

/// One SHA-256 content digest at a semantic boundary.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContentDigest([u8; 32]);

impl ContentDigest {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn hash(domain: &[u8], fields: &[&[u8]]) -> Self {
        let mut hash = Sha256::new();
        hash.update(domain);
        for field in fields {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        Self(hash.finalize().into())
    }

    pub const fn as_bytes(self) -> [u8; 32] {
        self.0
    }

    pub const fn as_ref(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ContentDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for ContentDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "sha256:{self}")
    }
}

macro_rules! identity {
    ($name:ident) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(ContentDigest);

        impl $name {
            pub(crate) const fn new(digest: ContentDigest) -> Self {
                Self(digest)
            }

            pub const fn digest(self) -> ContentDigest {
                self.0
            }

            pub const fn as_bytes(self) -> [u8; 32] {
                self.0.as_bytes()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, concat!(stringify!($name), "({})"), self.0)
            }
        }
    };
}

identity!(RawStreamIdentity);
identity!(JournalIdentity);
identity!(WorkloadIdentity);
identity!(RecordIdentity);
identity!(EffectIdentity);
identity!(GuestReadPlanIdentity);
identity!(GuestReadSetIdentity);

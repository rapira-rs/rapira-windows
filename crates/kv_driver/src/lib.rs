//! Key-value storage driver contract for Rapira.
//!
//! Memory operations complete inline. Redis operations run on the server IO runtime. Drivers have no PHP dependencies.

use std::borrow::Borrow;
use std::fmt;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::runtime::Handle;
use tokio::sync::watch;

/// Maximum byte length stored inline in `KvKey` without heap allocation (fits 36-byte UUIDs in 40 B).
pub const KV_KEY_INLINE_CAP: usize = 38;

/// Maximum byte length stored inline in `KvBytes` without heap allocation or atomic refcounting.
pub const KV_BYTES_INLINE_CAP: usize = 64;

/// Store copies up to `N` bytes inline. Share larger buffers with `Bytes`.
#[derive(Clone)]
pub struct InlineBytes<const N: usize>(InlineBytesRepr<N>);

/// Owned KV key buffer (inline up to 38 bytes).
pub type KvKey = InlineBytes<KV_KEY_INLINE_CAP>;

/// Owned KV value buffer (inline up to 64 bytes).
pub type KvBytes = InlineBytes<KV_BYTES_INLINE_CAP>;

#[derive(Clone)]
enum InlineBytesRepr<const N: usize> {
    Inline { len: u8, buf: [MaybeUninit<u8>; N] },
    Shared(Bytes),
}

impl<const N: usize> InlineBytes<N> {
    /// Copies `src` inline when `src.len() <= N`, or into a shared `Bytes` buffer.
    #[inline]
    pub fn copy_from_slice(src: &[u8]) -> Self {
        const {
            assert!(N <= u8::MAX as usize, "InlineBytes capacity must fit in u8");
        }
        if src.len() <= N {
            let mut buf = [MaybeUninit::uninit(); N];
            buf[..src.len()].write_copy_of_slice(src);
            Self(InlineBytesRepr::Inline {
                len: src.len() as u8,
                buf,
            })
        } else {
            Self(InlineBytesRepr::Shared(Bytes::copy_from_slice(src)))
        }
    }

    /// Returns true when the bytes live inline without a heap allocation.
    #[inline]
    pub fn is_inline(&self) -> bool {
        matches!(self.0, InlineBytesRepr::Inline { .. })
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            InlineBytesRepr::Inline { len, buf } => {
                // SAFETY: `copy_from_slice` initializes `buf[..len]` with `len <= N`.
                unsafe { buf[..usize::from(*len)].assume_init_ref() }
            }
            InlineBytesRepr::Shared(bytes) => bytes.as_ref(),
        }
    }
}

impl<const N: usize> AsRef<[u8]> for InlineBytes<N> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const N: usize> Deref for InlineBytes<N> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const N: usize> Borrow<[u8]> for InlineBytes<N> {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const N: usize> PartialEq for InlineBytes<N> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> Eq for InlineBytes<N> {}

impl<const N: usize> Hash for InlineBytes<N> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl<const N: usize> fmt::Debug for InlineBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl<const N: usize> From<Vec<u8>> for InlineBytes<N> {
    #[inline]
    fn from(vec: Vec<u8>) -> Self {
        Self(InlineBytesRepr::Shared(Bytes::from(vec)))
    }
}

/// Key and value byte-length limits enforced synchronously before calling a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageLimits {
    pub max_key_len: usize,
    pub max_value_len: usize,
}

/// One key-value pair passed to or returned by batch KV operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvEntry {
    pub key: KvKey,
    pub value: KvBytes,
}

/// Immediate result or background future returned by a `KvDriver` operation.
pub enum KvStep<T> {
    Ready(Result<T, KvError>),
    Pending(Pin<Box<dyn Future<Output = Result<T, KvError>> + Send + 'static>>),
}

/// Backend failure mapped to `Rapira\Kv\Exception\StorageException` on `Future::await()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvError {
    Timeout(String),
    Backend(String),
}

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout(msg) | Self::Backend(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for KvError {}

/// The host starts the operation before it copies PHP keys and values.
pub struct KvTimeout {
    pub started_at: tokio::time::Instant,
    pub duration: Option<Duration>,
}

impl KvTimeout {
    pub fn start(duration: Option<Duration>) -> Self {
        Self {
            started_at: tokio::time::Instant::now(),
            duration,
        }
    }
}

/// One configured key-value storage backend.
///
/// A timeout replaces the configured duration for one operation. A pending operation
/// includes argument and command preparation, connection setup, retries and the reply.
/// An inline operation can ignore the timeout. A failed write can still take effect.
pub trait KvDriver: Send + Sync + 'static {
    /// Maximum key and value byte lengths accepted by this storage.
    fn limits(&self) -> StorageLimits;

    fn get(&self, timeout: KvTimeout, key: &[u8]) -> KvStep<Option<KvBytes>>;
    fn get_many(&self, timeout: KvTimeout, keys: Vec<KvKey>) -> KvStep<Vec<KvEntry>>;
    fn has(&self, timeout: KvTimeout, key: &[u8]) -> KvStep<bool>;
    fn set(
        &self,
        timeout: KvTimeout,
        key: &[u8],
        value: &[u8],
        ttl: Option<Duration>,
    ) -> KvStep<()>;
    fn set_many(
        &self,
        timeout: KvTimeout,
        entries: Vec<KvEntry>,
        ttl: Option<Duration>,
    ) -> KvStep<()>;
    fn delete(&self, timeout: KvTimeout, key: &[u8]) -> KvStep<()>;
    fn delete_many(&self, timeout: KvTimeout, keys: Vec<KvKey>) -> KvStep<()>;
    fn set_ttl(&self, timeout: KvTimeout, key: &[u8], ttl: Option<Duration>) -> KvStep<bool>;
    fn clear(&self, timeout: KvTimeout) -> KvStep<()>;

    /// Optional graceful shutdown hook (for example flushing local disk storage or closing pools).
    fn shutdown(&self) -> KvStep<()> {
        KvStep::Ready(Ok(()))
    }
}

/// Validated storage configuration ready to start once the Tokio IO runtime is built.
pub trait PreparedStorage: Send + 'static {
    /// Starts the backend on `io` before PHP workers spawn.
    fn start(
        self: Box<Self>,
        io: &Handle,
        stop: watch::Receiver<bool>,
    ) -> anyhow::Result<Arc<dyn KvDriver>>;
}

/// Factory for one KV driver registered with `rapira_kv` (bundled or supplied by an embedding binary).
pub trait KvDriverFactory: Send + Sync + 'static {
    /// Value of `driver = "..."` in `rapira.toml`.
    fn driver_name(&self) -> &'static str;

    /// Returns true if this driver needs the multithreaded IO runtime.
    fn needs_io_runtime(&self) -> bool;

    /// Parses and validates driver-specific keys from `[kv.<storage_name>]`.
    fn resolve(
        &self,
        storage_name: &str,
        table: toml::Table,
        config_dir: &Path,
    ) -> anyhow::Result<Box<dyn PreparedStorage>>;
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;

    use super::*;

    fn hash_one<T: Hash + ?Sized>(val: &T) -> u64 {
        let mut h = DefaultHasher::new();
        val.hash(&mut h);
        h.finish()
    }

    #[test]
    fn kv_bytes_inline_and_shared_match_slice_eq_and_hash() {
        let empty = KvBytes::copy_from_slice(b"");
        assert!(empty.is_empty());

        let short_key = KvKey::copy_from_slice(b"short-key");
        assert_eq!(short_key.clone().as_slice(), b"short-key");

        let exact_key_slice = vec![b'k'; KV_KEY_INLINE_CAP];
        let exact_key = KvKey::copy_from_slice(&exact_key_slice);
        assert_eq!(exact_key.as_slice(), exact_key_slice.as_slice());

        let long_key_slice = vec![b'k'; KV_KEY_INLINE_CAP + 1];
        let long_key = KvKey::copy_from_slice(&long_key_slice);
        assert_eq!(long_key.as_slice(), long_key_slice.as_slice());

        let small_slice = vec![b'a'; KV_BYTES_INLINE_CAP];
        let inline = KvBytes::copy_from_slice(&small_slice);
        let shared = KvBytes::from(small_slice.clone());
        assert_eq!(inline, shared);
        assert_eq!(inline.clone(), shared);
        assert_eq!(hash_one(&inline), hash_one(&shared));
        assert_eq!(hash_one(&inline), hash_one(small_slice.as_slice()));

        let large_slice = vec![b'z'; KV_BYTES_INLINE_CAP + 1];
        let large = KvBytes::copy_from_slice(&large_slice);
        assert_eq!(large.clone().as_slice(), large_slice.as_slice());
        assert_eq!(hash_one(&large), hash_one(large_slice.as_slice()));
    }
}

//! Bounded conditional JSON objects. Callers own their key domains and state
//! machines; this module only performs storage I/O and exact acknowledgement.
use anda_core::BoxError;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, UpdateVersion, path::Path};
use serde::{Serialize, de::DeserializeOwned};

pub(crate) struct Versioned<T> {
    pub value: T,
    pub version: UpdateVersion,
}

pub(crate) async fn read<T: DeserializeOwned>(
    store: &dyn ObjectStore,
    path: &Path,
    maximum: u64,
    context: &str,
) -> Result<Option<Versioned<T>>, BoxError> {
    let result = match store.get(path).await {
        Ok(result) => result,
        Err(object_store::Error::NotFound { .. }) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if result.meta.size > maximum {
        return Err(format!("{context} object exceeds bound").into());
    }
    let version = UpdateVersion {
        e_tag: result.meta.e_tag.clone(),
        version: result.meta.version.clone(),
    };
    if version.e_tag.is_none() && version.version.is_none() {
        return Err(format!("{context} requires conditional-update storage").into());
    }
    let bytes = result.bytes().await?;
    Ok(Some(Versioned {
        value: serde_json::from_slice(&bytes)?,
        version,
    }))
}

pub(crate) async fn put<T: Serialize>(
    store: &dyn ObjectStore,
    path: &Path,
    value: &T,
    mode: PutMode,
    maximum: u64,
    context: &str,
) -> Result<(), BoxError> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() as u64 > maximum {
        return Err(format!("{context} object exceeds bound").into());
    }
    let payload = object_store::PutPayload::from(bytes);
    // Only read back when the PUT returns an error (e.g. lost ACK or
    // conditional conflict): an acknowledged PUT already proved durability,
    // so unconditionally downloading the whole object doubled storage I/O.
    // Never cancel this write inside the helper: the caller's durable owner
    // drains it.
    match store.put_opts(path, payload.clone(), mode.into()).await {
        Ok(_) => Ok(()),
        Err(error) => {
            let stored = match store.get(path).await {
                Ok(stored) => stored,
                Err(_) => return Err(error.into()),
            };
            if stored.meta.size > maximum {
                return Err(format!("{context} readback exceeds bound").into());
            }
            let stored_bytes = stored.bytes().await?;
            let expected = bytes_of_payload(&payload);
            if stored_bytes.as_ref() != expected.as_slice() {
                return Err(error.into());
            }
            Ok(())
        }
    }
}

#[cfg(feature = "autonomous")]
pub(crate) async fn upsert<T: Serialize + DeserializeOwned>(
    store: &dyn ObjectStore,
    path: &Path,
    value: &T,
    maximum: u64,
    context: &str,
) -> Result<(), BoxError> {
    let old = read::<T>(store, path, maximum, context).await?;
    put(
        store,
        path,
        value,
        old.map_or(PutMode::Create, |v| PutMode::Update(v.version)),
        maximum,
        context,
    )
    .await
}

fn bytes_of_payload(payload: &object_store::PutPayload) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.content_length());
    for chunk in payload.as_ref() {
        out.extend_from_slice(chunk.as_ref());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream::BoxStream;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
        PutMultipartOptions, PutOptions, PutPayload, PutResult, Result as StoreResult,
        memory::InMemory,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct CountingStore {
        inner: InMemory,
        gets: AtomicUsize,
        drop_next_ack: AtomicBool,
    }

    impl std::fmt::Display for CountingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("CountingStore")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for CountingStore {
        async fn put_opts(
            &self,
            path: &Path,
            payload: PutPayload,
            options: PutOptions,
        ) -> StoreResult<PutResult> {
            let res = self.inner.put_opts(path, payload, options).await?;
            if self.drop_next_ack.swap(false, Ordering::SeqCst) {
                return Err(object_store::Error::Generic {
                    store: "counting",
                    source: std::io::Error::other("simulated lost ACK").into(),
                });
            }
            Ok(res)
        }
        async fn put_multipart_opts(
            &self,
            path: &Path,
            options: PutMultipartOptions,
        ) -> StoreResult<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(path, options).await
        }
        async fn get_opts(&self, path: &Path, options: GetOptions) -> StoreResult<GetResult> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            self.inner.get_opts(path, options).await
        }
        fn delete_stream(
            &self,
            paths: BoxStream<'static, StoreResult<Path>>,
        ) -> BoxStream<'static, StoreResult<Path>> {
            self.inner.delete_stream(paths)
        }
        fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, StoreResult<ObjectMeta>> {
            self.inner.list(prefix)
        }
        async fn list_with_delimiter(&self, prefix: Option<&Path>) -> StoreResult<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }
        async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> StoreResult<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn acknowledged_put_skips_readback_and_lost_ack_recovers() {
        let store = CountingStore::default();
        let path = Path::from("state.json");
        put(
            &store,
            &path,
            &serde_json::json!({"v": 1}),
            PutMode::Create,
            1024,
            "test",
        )
        .await
        .unwrap();
        assert_eq!(store.gets.load(Ordering::SeqCst), 0);

        let cur = read::<serde_json::Value>(&store, &path, 1024, "test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store.gets.load(Ordering::SeqCst), 1);

        store.drop_next_ack.store(true, Ordering::SeqCst);
        put(
            &store,
            &path,
            &serde_json::json!({"v": 2}),
            PutMode::Update(cur.version),
            1024,
            "test",
        )
        .await
        .unwrap();
        // Exactly one recovery readback on the lost ACK.
        assert_eq!(store.gets.load(Ordering::SeqCst), 2);
    }
}

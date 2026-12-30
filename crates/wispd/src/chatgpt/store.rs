//! One Secret Service item; no access tokens or filesystem fallback.
use anyhow::{Result, bail};
use secret_service::{EncryptionType, SecretService};
use std::{collections::HashMap, pin::Pin, time::Duration};

pub(super) type Operation<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

pub(super) trait Store: Send + Sync {
    fn load(&self, prompt: bool) -> Operation<'_, Option<Vec<u8>>>;
    fn save<'a>(&'a self, bytes: &'a [u8]) -> Operation<'a, ()>;
    fn delete(&self, prompt: bool) -> Operation<'_, ()>;
}

pub(super) struct Keyring;

fn attributes() -> HashMap<&'static str, &'static str> {
    HashMap::from([("application", "wisp"), ("session", "chatgpt")])
}

// A remote service may echo its input. Never retain its errors, even as sources.
fn unavailable(_: secret_service::Error) -> anyhow::Error {
    anyhow::anyhow!("Cannot access the ChatGPT system keyring")
}

async fn bounded<T>(prompt: bool, operation: impl Future<Output = Result<T>>) -> Result<T> {
    // Unit tests must never read or delete the developer's own sign-in.
    if cfg!(test) {
        bail!("The system keyring is not used in tests");
    }
    tokio::time::timeout(Duration::from_secs(if prompt { 30 } else { 5 }), operation)
        .await
        .map_err(|_| anyhow::anyhow!("ChatGPT system keyring timed out"))?
}

impl Store for Keyring {
    fn load(&self, prompt: bool) -> Operation<'_, Option<Vec<u8>>> {
        Box::pin(bounded(prompt, async move {
            let service = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(unavailable)?;
            let items = service
                .search_items(attributes())
                .await
                .map_err(unavailable)?;
            let item = if let Some(item) = items.unlocked.first() {
                item
            } else if let Some(item) = items.locked.first() {
                if !prompt {
                    bail!("ChatGPT system keyring is locked");
                }
                item.unlock().await.map_err(unavailable)?;
                item
            } else {
                return Ok(None);
            };
            Ok(Some(item.get_secret().await.map_err(unavailable)?))
        }))
    }

    fn save<'a>(&'a self, bytes: &'a [u8]) -> Operation<'a, ()> {
        Box::pin(bounded(true, async move {
            let service = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(unavailable)?;
            let collection = service
                .get_default_collection()
                .await
                .map_err(unavailable)?;
            if collection.is_locked().await.map_err(unavailable)? {
                collection.unlock().await.map_err(unavailable)?;
            }
            collection
                .create_item(
                    "Wisp ChatGPT sign-in",
                    attributes(),
                    bytes,
                    true,
                    "application/json",
                )
                .await
                .map_err(unavailable)?;
            Ok(())
        }))
    }

    fn delete(&self, prompt: bool) -> Operation<'_, ()> {
        Box::pin(bounded(prompt, async move {
            let service = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(unavailable)?;
            let items = service
                .search_items(attributes())
                .await
                .map_err(unavailable)?;
            if !prompt && !items.locked.is_empty() {
                bail!("ChatGPT system keyring is locked");
            }
            for item in items.unlocked.iter().chain(&items.locked) {
                if item.is_locked().await.map_err(unavailable)? {
                    if !prompt {
                        bail!("ChatGPT system keyring is locked");
                    }
                    item.unlock().await.map_err(unavailable)?;
                }
                item.delete().await.map_err(unavailable)?;
            }
            Ok(())
        }))
    }
}

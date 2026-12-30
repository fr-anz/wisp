//! Secret Service storage for provider keys. Use the async functions inside
//! Tokio and the blocking wrappers on the settings app's worker threads.
use anyhow::{Context, Result, ensure};
use secret_service::{Collection, EncryptionType, SecretService};
use std::{collections::HashMap, time::Duration};

use wisp_protocol::safe_message::SafeMessage;

const MISSING: SafeMessage = SafeMessage::KEYRING_PROMPT;

fn attributes(url: &str) -> HashMap<&str, &str> {
    HashMap::from([("application", "wisp"), ("endpoint", url)])
}

pub fn validate_api_key(key: &str) -> Result<()> {
    ensure!(
        (1..=4096).contains(&key.len()) && key.bytes().all(|c| c.is_ascii_graphic()),
        SafeMessage::INVALID_API_KEY
    );
    Ok(())
}

// Discard remote errors entirely so a service cannot echo credentials into
// the UI or into an anyhow error chain.
fn unavailable(_: secret_service::Error) -> anyhow::Error {
    anyhow::anyhow!(MISSING)
}

async fn collection<'a>(service: &'a SecretService<'_>) -> Result<Collection<'a>> {
    let collection = service
        .get_default_collection()
        .await
        .map_err(unavailable)?;
    if collection.is_locked().await.map_err(unavailable)? {
        collection.unlock().await.map_err(unavailable)?;
    }
    Ok(collection)
}

fn decode(bytes: &[u8]) -> Result<String> {
    let key = std::str::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!(MISSING))?
        .trim();
    ensure!(!key.is_empty(), MISSING);
    Ok(key.to_owned())
}

pub async fn lookup_secret_async(url: &str) -> Result<String> {
    let service = SecretService::connect(EncryptionType::Dh)
        .await
        .map_err(unavailable)?;
    let collection = collection(&service).await?;
    let items = collection
        .search_items(attributes(url))
        .await
        .map_err(unavailable)?;
    let item = items.first().context(MISSING)?;
    decode(&item.get_secret().await.map_err(unavailable)?)
}

pub async fn has_secret_async(url: &str) -> bool {
    lookup_secret_async(url).await.is_ok()
}

pub async fn store_secret_async(url: &str, key: &str) -> Result<()> {
    validate_api_key(key)?;
    let service = SecretService::connect(EncryptionType::Dh)
        .await
        .map_err(unavailable)?;
    collection(&service)
        .await?
        .create_item(
            "Wisp model provider",
            attributes(url),
            key.as_bytes(),
            true,
            "text/plain",
        )
        .await
        .map_err(|_| anyhow::anyhow!("Could not save key. Unlock the system keyring."))?;
    Ok(())
}

pub async fn clear_secret_async(url: &str) -> Result<()> {
    let service = SecretService::connect(EncryptionType::Dh)
        .await
        .map_err(unavailable)?;
    let collection = collection(&service).await?;
    for item in collection
        .search_items(attributes(url))
        .await
        .map_err(unavailable)?
    {
        item.delete()
            .await
            .map_err(|_| anyhow::anyhow!("Could not clear the saved key"))?;
    }
    Ok(())
}

fn blocking<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            // Bound the entire worker operation, including interactive unlock prompts.
            tokio::time::timeout(Duration::from_secs(30), operation)
                .await
                .context("System keyring timed out")?
        })
}

pub fn has_secret(url: &str) -> bool {
    lookup_secret(url).is_ok()
}

pub fn lookup_secret(url: &str) -> Result<String> {
    blocking(lookup_secret_async(url))
}

pub fn store_secret(url: &str, key: &str) -> Result<()> {
    blocking(store_secret_async(url, key))
}

pub fn clear_secret(url: &str) -> Result<()> {
    blocking(clear_secret_async(url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_match_existing_provider_items() {
        let url = "https://example.org/v1/chat/completions";
        assert_eq!(
            attributes(url),
            HashMap::from([("application", "wisp"), ("endpoint", url)])
        );
        assert_ne!(
            attributes(url),
            attributes("https://example.org/v2/chat/completions")
        );
    }

    #[test]
    fn keys_require_one_to_4096_graphic_ascii_bytes() {
        for key in ["!", "~", "test+/=._-", &"x".repeat(4096)] {
            validate_api_key(key).unwrap();
        }
        for key in [
            "",
            "private key",
            "private\n",
            "private\0",
            "private\x7f",
            "é",
            &"x".repeat(4097),
        ] {
            assert_eq!(
                format!("{:#}", validate_api_key(key).unwrap_err()),
                SafeMessage::INVALID_API_KEY.to_string()
            );
        }
    }

    #[test]
    fn decode_trims_and_never_exposes_invalid_secret_bytes() {
        assert_eq!(decode(b"  token\r\n").unwrap(), "token");
        for bytes in [b"private\xff".as_slice(), b" \n", b""] {
            assert_eq!(
                format!("{:#}", decode(bytes).unwrap_err()),
                MISSING.to_string()
            );
        }
    }

    #[test]
    fn invalid_store_fails_before_contacting_the_keyring() {
        assert_eq!(
            store_secret("unused", "bad key").unwrap_err().to_string(),
            SafeMessage::INVALID_API_KEY.to_string()
        );
    }
}

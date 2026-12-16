//! Refresh token and client secret storage. Never written to plain files.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Context, Result};
use async_trait::async_trait;
use secret_service::{EncryptionType, SecretService};

#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn get(&self, key: &str) -> Result<Option<String>>;
    async fn set(&self, key: &str, value: &str) -> Result<()>;
    async fn delete(&self, key: &str) -> Result<()>;
}

/// The desktop keyring (gnome-keyring, KWallet, KeePassXC) over D-Bus.
pub struct KeyringStore;

const SERVICE: &str = gds_core::APP_ID;
const NO_KEYRING: &str = "no desktop keyring is available; install gnome-keyring or KeePassXC";

fn attributes(key: &str) -> HashMap<&str, &str> {
    HashMap::from([("service", SERVICE), ("key", key)])
}

#[async_trait]
impl SecretStore for KeyringStore {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        let service = SecretService::connect(EncryptionType::Dh).await.context(NO_KEYRING)?;
        let collection = service.get_default_collection().await.context(NO_KEYRING)?;
        if collection.is_locked().await? {
            collection.unlock().await.context("the keyring is locked")?;
        }
        let items = collection.search_items(attributes(key)).await?;
        match items.first() {
            Some(item) => Ok(Some(String::from_utf8(item.get_secret().await?)?)),
            None => Ok(None),
        }
    }

    async fn set(&self, key: &str, value: &str) -> Result<()> {
        let service = SecretService::connect(EncryptionType::Dh).await.context(NO_KEYRING)?;
        let collection = service.get_default_collection().await.context(NO_KEYRING)?;
        if collection.is_locked().await? {
            collection.unlock().await.context("the keyring is locked")?;
        }
        collection
            .create_item(&format!("gdrive: {key}"), attributes(key), value.as_bytes(), true, "text/plain")
            .await?;
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let service = SecretService::connect(EncryptionType::Dh).await.context(NO_KEYRING)?;
        let collection = service.get_default_collection().await.context(NO_KEYRING)?;
        for item in collection.search_items(attributes(key)).await? {
            item.delete().await?;
        }
        Ok(())
    }
}

/// For tests.
#[derive(Default)]
pub struct MemoryStore(Mutex<HashMap<String, String>>);

#[async_trait]
impl SecretStore for MemoryStore {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }

    async fn set(&self, key: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

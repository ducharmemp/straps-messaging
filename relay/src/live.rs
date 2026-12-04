use std::{
    sync::{Arc, RwLock},
    time::Instant,
};

use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::config::{Config, parse_pair};
use crate::store::{Registry, Store};

#[derive(Clone)]
pub struct Live(Arc<Inner>);

struct Inner {
    base: Config,
    current: RwLock<Arc<Config>>,
    store: Store,
    writer: Mutex<()>,
}

const INVALID: &str = "invalid relay registry";

#[derive(Debug, PartialEq)]
pub enum WriteError {
    Unavailable(String),
    Conflict,
    Denied,
}

impl From<String> for WriteError {
    fn from(message: String) -> Self {
        Self::Unavailable(message)
    }
}

fn checksum(fields: &Registry) -> String {
    let mut digest = Sha256::new();
    for (key, value) in fields.iter().filter(|(k, _)| *k != "checksum") {
        for text in [key, value] {
            digest.update((text.len() as u64).to_be_bytes());
            digest.update(text.as_bytes());
        }
    }
    hex::encode(digest.finalize())
}

fn reconstruct(
    base: &Config,
    fields: &Registry,
    opening: bool,
) -> Result<(Config, Registry), String> {
    let mut updated = fields.clone();
    let legacy = match fields.get("schema").map(String::as_str) {
        Some("2")
            if fields.get("checksum") == Some(&checksum(fields))
                && fields.contains_key("approver")
                && fields
                    .get("version")
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some() =>
        {
            false
        }
        Some("1") if opening => true,
        _ => return Err(INVALID.into()),
    };
    let mut config = base.clone();
    for (key, value) in fields {
        if let Some(id) = key.strip_prefix("pair:")
            && !legacy
        {
            let (pair, routes) = parse_pair(value)?;
            if pair != id
                || routes
                    .registry()
                    .iter()
                    .any(|(id, mapping)| fields.get(&format!("route:{id}")) != Some(mapping))
            {
                return Err(INVALID.into());
            }
            config.add_pair(&routes)?;
        } else if !(key.starts_with("route:")
            || key == "schema"
            || (!legacy && matches!(key.as_str(), "checksum" | "version" | "approver")))
        {
            return Err(INVALID.into());
        }
    }
    let mappings = config.registry();
    for (key, value) in fields {
        if let Some(route) = key.strip_prefix("route:")
            && mappings.get(route) != Some(value)
        {
            return Err("relay registry would omit or remap a route".into());
        }
    }
    let mut counts = std::collections::BTreeMap::new();
    for (id, mapping) in mappings {
        let key = format!("route:{id}");
        if !fields.contains_key(&key) {
            if legacy || !opening {
                return Err(INVALID.into());
            }
            updated.insert(key, mapping);
        } else {
            *counts
                .entry(mapping.split_once(':').unwrap().0.to_owned())
                .or_insert(0) += 1;
        }
    }
    if counts.is_empty() || counts.values().any(|count| *count != 2) {
        return Err(INVALID.into());
    }
    if legacy {
        updated.insert("schema".into(), "2".into());
        updated.insert("version".into(), "0".into());
        updated.insert("approver".into(), String::new());
    }
    Ok((config, updated))
}

impl Live {
    pub async fn open(config: Config, store: Store) -> Result<Self, String> {
        let live = Self(Arc::new(Inner {
            current: RwLock::new(Arc::new(config.clone())),
            base: config,
            store,
            writer: Mutex::new(()),
        }));
        live.update(true, None, |_, _| Ok(()))
            .await
            .map_err(|e| match e {
                WriteError::Unavailable(message) => message,
                _ => INVALID.to_owned(),
            })?;
        Ok(live)
    }

    pub fn snapshot(&self) -> Arc<Config> {
        self.0.current.read().unwrap().clone()
    }

    async fn update<F>(
        &self,
        opening: bool,
        expires: Option<Instant>,
        change: F,
    ) -> Result<(), WriteError>
    where
        F: Fn(&mut Config, &mut Registry) -> Result<(), WriteError>,
    {
        let _guard = self.0.writer.lock().await;
        for _ in 0..8 {
            let old = self.0.store.registry().await?;
            let (mut config, mut new) = reconstruct(&self.0.base, &old, opening)?;
            change(&mut config, &mut new)?;
            let changed = new != old;
            if changed {
                let version = new["version"]
                    .parse::<u64>()
                    .ok()
                    .and_then(|v| v.checked_add(1))
                    .ok_or_else(|| INVALID.to_owned())?;
                new.insert("version".into(), version.to_string());
                new.insert("checksum".into(), checksum(&new));
            }
            if expires.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(WriteError::Denied);
            }
            if changed && !self.0.store.commit(&old, &new).await? {
                continue;
            }
            *self.0.current.write().unwrap() = Arc::new(config);
            return Ok(());
        }
        Err(WriteError::Unavailable(
            "relay registry changed concurrently".into(),
        ))
    }

    pub async fn approve(
        &self,
        routes: &str,
        expected: &str,
        updated: &str,
        expires: Instant,
    ) -> Result<(), WriteError> {
        if expected.is_empty() || updated.is_empty() || updated.len() > 65536 {
            return Err(WriteError::Denied);
        }
        let (pair, candidate) = parse_pair(routes)?;
        let key = format!("pair:{pair}");
        self.update(false, Some(expires), |config, fields| {
            if fields["approver"] != expected {
                return Err(WriteError::Denied);
            }
            fields.insert("approver".into(), updated.to_owned());
            if let Some(existing) = fields.get(&key) {
                if parse_pair(existing)?.1.routes == candidate.routes {
                    return Ok(());
                }
                return Err(WriteError::Conflict);
            }
            config
                .add_pair(&candidate)
                .map_err(|_| WriteError::Conflict)?;
            for (id, mapping) in candidate.registry() {
                fields.insert(format!("route:{id}"), mapping);
            }
            fields.insert(key.clone(), routes.to_owned());
            Ok(())
        })
        .await
    }

    pub async fn approver(&self) -> Result<Option<String>, String> {
        let fields = self.0.store.registry().await?;
        reconstruct(&self.0.base, &fields, false)?;
        Ok(fields.get("approver").filter(|s| !s.is_empty()).cloned())
    }

    pub async fn replace_approver(
        &self,
        old: Option<&str>,
        new: Option<&str>,
        expires: Option<Instant>,
    ) -> Result<(), WriteError> {
        if [old, new]
            .into_iter()
            .flatten()
            .any(|s| s.is_empty() || s.len() > 65536)
        {
            return Err(WriteError::Unavailable(
                "invalid serialized approver".into(),
            ));
        }
        self.update(false, expires, |_, fields| {
            if fields["approver"] != old.unwrap_or_default() {
                return Err(WriteError::Conflict);
            }
            fields.insert("approver".into(), new.unwrap_or_default().to_owned());
            Ok(())
        })
        .await
    }
}

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Cache {
    directory: PathBuf,
}

pub struct Response<T> {
    pub data: T,
    pub note: Option<String>,
    pub offline: bool,
}

#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub offline: bool,
}

impl Failure {
    pub fn timeout() -> Self {
        Self {
            message: "Request timed out".into(),
            offline: true,
        }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            offline: false,
        }
    }
}

impl From<uk_police_api::Error> for Failure {
    fn from(error: uk_police_api::Error) -> Self {
        let offline = match &error {
            uk_police_api::Error::Http(error) => error.is_connect() || error.is_timeout(),
            _ => false,
        };
        Self {
            message: error.to_string(),
            offline,
        }
    }
}

impl Cache {
    pub fn new() -> Self {
        Self {
            directory: gtk4::glib::user_cache_dir().join("the-old-bill"),
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        let mut hash = DefaultHasher::new();
        key.hash(&mut hash);
        self.directory.join(format!("{:016x}.json", hash.finish()))
    }

    fn read<T: DeserializeOwned>(&self, key: &str) -> Result<T, String> {
        let bytes = fs::read(self.path(key)).map_err(|error| error.to_string())?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if value.get("key").and_then(Value::as_str) != Some(key) {
            return Err("Cache key does not match".into());
        }
        serde_json::from_value(
            value
                .get("data")
                .cloned()
                .ok_or("Cache entry has no data")?,
        )
        .map_err(|error| error.to_string())
    }

    fn write<T: Serialize>(&self, key: &str, data: &T) -> Result<(), String> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(&self.directory)
            .map_err(|error| error.to_string())?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_secs();
        let bytes = serde_json::to_vec(&json!({"key": key, "saved": timestamp, "data": data}))
            .map_err(|error| error.to_string())?;
        let temporary = self
            .directory
            .join(format!(".{}.tmp", gtk4::glib::uuid_string_random()));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|error| error.to_string())?;
            file.write_all(&bytes).map_err(|error| error.to_string())?;
            fs::rename(&temporary, self.path(key)).map_err(|error| error.to_string())
        })();
        if result.is_err()
            && temporary.exists()
            && let Err(error) = fs::remove_file(&temporary)
        {
            eprintln!("Could not remove temporary cache file: {error}");
        }
        result
    }

    pub async fn fetch<T, F>(&self, key: &str, request: F) -> Result<Response<T>, Failure>
    where
        T: Serialize + DeserializeOwned,
        F: Future<Output = Result<T, Failure>>,
    {
        match request.await {
            Ok(data) => {
                let note = self
                    .write(key, &data)
                    .err()
                    .map(|error| format!("Could not save offline cache: {error}"));
                Ok(Response {
                    data,
                    note,
                    offline: false,
                })
            }
            Err(error) => match self.read(key) {
                Ok(data) => Ok(Response {
                    data,
                    note: Some(format!("Using cached data ({})", error.message)),
                    offline: error.offline,
                }),
                Err(_) if !self.path(key).exists() => Err(error),
                Err(cache_error) => Err(Failure {
                    message: format!(
                        "{}; could not read cached data: {cache_error}",
                        error.message
                    ),
                    offline: error.offline,
                }),
            },
        }
    }

    pub fn cached<T: DeserializeOwned>(&self, key: &str) -> Result<T, String> {
        self.read(key)
    }

    #[cfg(test)]
    fn at(directory: &std::path::Path) -> Self {
        Self {
            directory: directory.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_success_and_falls_back_without_crossing_keys() {
        let directory = std::env::temp_dir().join(format!(
            "old-bill-cache-{}",
            gtk4::glib::uuid_string_random()
        ));
        let cache = Cache::at(&directory);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let result = cache
                .fetch("forces", async { Ok(vec!["Leicester".to_string()]) })
                .await
                .unwrap();
            assert!(result.note.is_none());
            let result: Response<Vec<String>> = cache
                .fetch("forces", async { Err(Failure::timeout()) })
                .await
                .unwrap();
            assert_eq!(result.data, ["Leicester"]);
            assert!(result.note.unwrap().contains("cached"));
            assert!(result.offline);
            let result: Response<Vec<String>> = cache
                .fetch("forces", async { Err(Failure::other("API error")) })
                .await
                .unwrap();
            assert!(!result.offline);
            let missing: Result<Response<Vec<String>>, _> = cache
                .fetch("other", async { Err(Failure::timeout()) })
                .await;
            assert!(missing.is_err());
        });
        fs::remove_file(cache.path("forces")).unwrap();
        fs::remove_dir(directory).unwrap();
    }
}

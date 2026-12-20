use super::*;
use axum::{extract::FromRequestParts, http::request::Parts};

#[derive(Clone)]
pub struct ConfigStore {
    path: PathBuf,
    lock: Arc<std::sync::Mutex<()>>,
}
impl ConfigStore {
    pub fn load<T: DeserializeOwned + Default>(&self) -> Result<T> {
        let raw = match std::fs::read_to_string(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
            other => other.with_context(|| format!("read {:?}", self.path))?,
        };
        if raw.trim().is_empty() {
            return Ok(T::default());
        }
        serde_json::from_str(&raw).with_context(|| format!("parse {:?}", self.path))
    }
    pub fn save<T: Serialize>(&self, value: &T) -> Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?
        }
        let tmp = self
            .path
            .with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let data = serde_json::to_vec_pretty(value)?;
        if let Err(e) = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, &self.path)) {
            let _ = std::fs::remove_file(tmp);
            return Err(e.into());
        }
        Ok(())
    }
}
pub struct Config<T>(pub T);
impl<T> std::ops::Deref for Config<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
#[derive(Clone)]
pub struct Triggers(CoreClient);
impl Triggers {
    pub async fn update(&self, triggers: &CoreDynamicTriggersRequest) -> Result<()> {
        self.0.update_dynamic_triggers(triggers).await
    }
}
#[derive(Clone)]
pub struct Devices(CoreClient);
impl Devices {
    pub async fn list(&self) -> Result<Vec<CoreDeviceSummary>> {
        self.0.list_devices().await
    }
}
#[derive(Clone)]
pub struct Skills(CoreClient);
impl Skills {
    pub async fn list(&self) -> Result<Vec<CoreSkillSummary>> {
        self.0.list_skills().await
    }
}
#[derive(Clone)]
pub struct Executor(CoreClient);
impl Executor {
    pub async fn execute(&self, device_id: &str, actions: Vec<Action>) -> Result<ExecutionResult> {
        anyhow::ensure!(!device_id.trim().is_empty(), "missing device_id");
        let actions = wire(actions)?;
        VoiceAction::validate_non_voice(&actions).map_err(anyhow::Error::msg)?;
        self.0.submit(device_id, actions).await
    }
}
pub struct MediaSession(pub Option<String>);
pub struct HttpClient(pub reqwest::Client);
pub struct DataDir(pub PathBuf);

#[derive(Clone)]
#[doc(hidden)]
pub struct Host {
    pub(crate) core: CoreClient,
    pub(crate) audio: AudioStore,
    config: ConfigStore,
    data_dir: PathBuf,
    http: reqwest::Client,
}
impl Host {
    pub(crate) fn new(env: &SkillEnv) -> Result<Self> {
        Ok(Self {
            audio: AudioStore::new()?,
            core: CoreClient::new(&env.core_api_url, &env.skill_secret)?,
            config: ConfigStore {
                path: env.config_path.clone(),
                lock: Default::default(),
            },
            data_dir: env.data_dir.clone(),
            http: reqwest::Client::builder().build()?,
        })
    }
    pub fn provide<T: Inject>(&self) -> Result<T> {
        T::get(self)
    }
    pub fn executor(&self) -> Executor {
        Executor(self.core.clone())
    }
}
#[doc(hidden)]
pub trait Inject: Sized {
    fn get(host: &Host) -> Result<Self>;
}
impl<T: DeserializeOwned + Default> Inject for Config<T> {
    fn get(host: &Host) -> Result<Self> {
        Ok(Self(host.config.load()?))
    }
}
macro_rules! capability {
    ($ty:ident,$host:ident,$value:expr) => {
        impl Inject for $ty {
            fn get($host: &Host) -> Result<Self> {
                Ok($value)
            }
        }
        impl<S: Send + Sync> FromRequestParts<S> for $ty {
            type Rejection = StatusCode;
            async fn from_request_parts(
                parts: &mut Parts,
                _: &S,
            ) -> std::result::Result<Self, StatusCode> {
                let host = parts
                    .extensions
                    .get::<Host>()
                    .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
                host.provide()
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    };
}
capability!(ConfigStore, h, h.config.clone());
capability!(AudioStore, h, h.audio.clone());
capability!(Devices, h, Devices(h.core.clone()));
capability!(Skills, h, Skills(h.core.clone()));
capability!(Triggers, h, Triggers(h.core.clone()));
capability!(HttpClient, h, HttpClient(h.http.clone()));
capability!(DataDir, h, DataDir(h.data_dir.clone()));
impl<S: Send + Sync> FromRequestParts<S> for Executor {
    type Rejection = StatusCode;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> std::result::Result<Self, StatusCode> {
        parts
            .extensions
            .get::<Host>()
            .map(Host::executor)
            .ok_or(StatusCode::FORBIDDEN)
    }
}

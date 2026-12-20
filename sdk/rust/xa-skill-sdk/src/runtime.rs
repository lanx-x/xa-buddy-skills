use super::*;

#[async_trait]
pub trait Definition: Send + Sync + Sized + 'static {
    async fn initialize(host: &Host) -> Result<Self>;
    async fn voice(&self, _: &Host, _: Voice, _: MediaSession) -> Result<VoiceInvokeResponse> {
        Ok(Default::default())
    }
    async fn event(&self, _: &Host, _: Event, _: MediaSession) -> Result<Vec<Action>> {
        Ok(vec![])
    }
    async fn media(&self, _: &Host, _: MediaEvent) -> Result<Option<Action>> {
        Ok(None)
    }
    async fn cron(
        &self,
        host: &Host,
        req: Cron,
        reservation: MediaSession,
    ) -> Result<CronInvokeResponse>;
    async fn configure(&self, _: &Host) -> Result<()> {
        Ok(())
    }
    async fn shutdown(&self, _: &Host) -> Result<()> {
        Ok(())
    }
    async fn background(&self, _: &Host) -> Result<()> {
        std::future::pending().await
    }
    /// Handle a server-initiated bidirectional audio session (`GET /invoke/audio`).
    /// Skills normally implement this through `#[on_audio_session]`.
    async fn audio_session(&self, _: &Host, _: AudioSession) -> Result<()> {
        bail!("skill does not implement #[on_audio_session]")
    }
    fn triggers(&self, _: &Host) -> Result<Option<CoreDynamicTriggersRequest>> {
        Ok(None)
    }
    fn routes(self: Arc<Self>) -> (Router, Router);
}
pub fn unknown_cron(id: &str) -> Result<CronInvokeResponse> {
    bail!("unknown cron id {id}")
}
pub fn response(value: impl IntoResponse) -> Response {
    value.into_response()
}
pub fn api_result<T: IntoResponse, E: Into<anyhow::Error>>(
    result: std::result::Result<T, E>,
) -> Response {
    match result {
        Ok(value) => value.into_response(),
        Err(err) => {
            let e = err.into();
            warn!(error=%format!("{e:#}"),"skill handler failed");
            let status = if e.is::<DndActive>() {
                StatusCode::CONFLICT
            } else {
                e.downcast_ref::<ActionRejected>()
                    .map_or(StatusCode::INTERNAL_SERVER_ERROR, |err| err.status)
            };
            (status, Json(serde_json::json!({"error":e.to_string()}))).into_response()
        }
    }
}

struct App<H> {
    skill: Arc<H>,
    host: Host,
    id: String,
}
type Runtime<H> = State<Arc<App<H>>>;
fn reservation(headers: &HeaderMap) -> MediaSession {
    MediaSession(
        headers
            .get("x-xa-media-session")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
    )
}
async fn health<H: Definition>(State(app): Runtime<H>) -> Response {
    let mut body = serde_json::json!({"status":"ok","skill_id":app.id});
    match app.skill.triggers(&app.host) {
        Ok(Some(t)) => body["dynamic_triggers"] = serde_json::json!(t),
        Ok(None) => (),
        Err(e) => return api_result::<(), _>(Err(e)),
    }
    Json(body).into_response()
}
async fn voice<H: Definition>(
    State(app): Runtime<H>,
    headers: HeaderMap,
    Json(req): Json<Voice>,
) -> Response {
    let mut ids = xa_log::Fields::new();
    if let Some(backend) = &req.backend {
        ids.insert("backend".into(), backend.as_str().into());
    }
    ids.insert("device_id".into(), req.device_id.clone().into());
    ids.insert("session_id".into(), req.session_id.clone().into());
    ids.insert("dialog_id".into(), req.dialog_id.clone().into());
    xa_log::scope(ids, async move {
        let start = std::time::Instant::now();
        tracing::debug!(event_name = "skill.voice.received", "收到语音请求");
        let result = app.skill.voice(&app.host, req, reservation(&headers)).await;
        tracing::debug!(
            event_name = "skill.voice.returned",
            handled = result.as_ref().is_ok_and(|r| r.handled),
            elapsed_ms = start.elapsed().as_millis() as u64,
            "语音请求处理结束"
        );
        api_result(result.map(Json))
    })
    .await
}
async fn event<H: Definition>(
    State(app): Runtime<H>,
    headers: HeaderMap,
    Json(req): Json<Event>,
) -> Response {
    let mut ids = xa_log::Fields::new();
    ids.insert("device_id".into(), req.device_id.clone().into());
    xa_log::scope(ids, async move {
        let result = app
            .skill
            .event(&app.host, req, reservation(&headers))
            .await
            .and_then(|steps| {
                let actions = wire(steps)?;
                if !actions.is_empty() {
                    VoiceAction::validate_non_voice(&actions).map_err(anyhow::Error::msg)?
                }
                Ok(Json(EventInvokeResponse { actions }))
            });
        api_result(result)
    })
    .await
}
async fn media<H: Definition>(State(app): Runtime<H>, Json(req): Json<MediaEvent>) -> Response {
    let mut ids = xa_log::Fields::new();
    ids.insert("device_id".into(), req.device_id.clone().into());
    ids.insert("media_session_id".into(), req.session_id.clone().into());
    xa_log::scope(ids, async move {
        let lost = matches!(req.kind, MediaEventKind::FocusLost { .. });
        api_result(app.skill.media(&app.host, req).await.and_then(|action| {
            let actions = wire(action.into_iter().collect())?;
            anyhow::ensure!(
                actions.is_empty()
                    || (!lost && matches!(actions[0], VoiceAction::PlayMedia { .. })),
                "invalid media callback response"
            );
            Ok(Json(MediaResponse { actions }))
        }))
    })
    .await
}
async fn cron<H: Definition>(
    State(app): Runtime<H>,
    headers: HeaderMap,
    Json(req): Json<Cron>,
) -> Response {
    let mut ids = xa_log::Fields::new();
    ids.insert("cron_id".into(), req.cron_id.clone().into());
    xa_log::scope(ids, async move {
        api_result(
            app.skill
                .cron(&app.host, req, reservation(&headers))
                .await
                .map(Json),
        )
    })
    .await
}
async fn audio_socket<H: Definition>(
    State(app): Runtime<H>,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| async move {
        let session = match AudioSession::accept(socket).await {
            Ok(session) => session,
            Err(err) => {
                warn!(error = %err, "audio session handshake failed");
                return;
            }
        };
        if let Err(err) = app.skill.audio_session(&app.host, session).await {
            warn!(error = %err, "skill audio session failed");
        }
    })
}

async fn reload<H: Definition>(State(app): Runtime<H>) -> Response {
    let result: Result<_> = async {
        app.skill.configure(&app.host).await?;
        if let Some(t) = app.skill.triggers(&app.host)? {
            app.host.core.update_dynamic_triggers(&t).await?
        }
        Ok(Json(serde_json::json!({"ok":true})))
    }
    .await;
    api_result(result)
}

async fn application<H: Definition>(env: &SkillEnv) -> Result<(Router, Arc<App<H>>)> {
    let host = Host::new(env)?;
    let skill = Arc::new(H::initialize(&host).await?);
    skill
        .configure(&host)
        .await
        .context("initial config load")?;
    let (api, audio) = skill.clone().routes();
    let app = Arc::new(App {
        skill,
        host,
        id: env.skill_id.clone(),
    });
    let secret = env.skill_secret.clone();
    let mut protected = Router::new()
        .route("/invoke/voice", post(voice::<H>))
        .route("/invoke/media", post(media::<H>))
        .route("/invoke/cron", post(cron::<H>))
        .route("/invoke/event", post(event::<H>))
        .route("/invoke/audio", get(audio_socket::<H>))
        .route("/config/reload", post(reload::<H>))
        .with_state(app.clone());
    if api.has_routes() {
        protected = protected.nest("/api", api.layer(axum::Extension(app.host.clone())))
    }
    let store = app.host.audio.clone();
    let audio =
        audio
            .fallback(|| async { StatusCode::NOT_FOUND })
            .layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let store = store.clone();
                    async move {
                        let token = req.uri().path().trim_start_matches('/');
                        if token.starts_with("sdk_") {
                            if !matches!(
                                *req.method(),
                                axum::http::Method::GET | axum::http::Method::HEAD
                            ) {
                                return StatusCode::METHOD_NOT_ALLOWED.into_response();
                            }
                            return store
                                .serve(req.method().clone(), token, req.headers())
                                .await;
                        }
                        next.run(req).await
                    }
                },
            ));
    protected = protected.nest("/audio", audio);
    let router = protected
        .layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| {
                let authorized = check_core_auth(req.headers(), &secret);
                req.headers_mut().remove("authorization");
                async move {
                    if !authorized {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    next.run(req).await
                }
            },
        ))
        .merge(
            Router::new()
                .route("/health", get(health::<H>))
                .with_state(app.clone()),
        );
    Ok((router, app))
}

pub fn start<H: Definition>() -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(run::<H>())
}
async fn run<H: Definition>() -> Result<()> {
    use tracing_subscriber::prelude::*;
    let _ = tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(xa_log::LogLayer(|record: xa_log::Record| record.print()))
        .try_init();
    let env = SkillEnv::from_env()?;
    std::fs::create_dir_all(&env.data_dir)?;
    let (router, app) = application::<H>(&env).await?;
    let listener = TcpListener::bind(&env.listen_addr)
        .await
        .with_context(|| format!("bind {}", env.listen_addr))?;
    info!(skill_id=%env.skill_id,addr=%env.listen_addr,"skill subprocess started");
    let worker = app.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = worker.skill.background(&worker.host).await {
            warn!(error=%e,"skill background failed")
        }
    });
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    task.abort();
    let _ = task.await;
    app.skill.shutdown(&app.host).await?;
    result.context("skill HTTP server exited with error")
}

/// In-process HTTP harness. Uses the same initialization, auth and routing as the binary.
/// Does not start background work or open a listening socket.
pub struct SkillTest {
    router: Router,
    secret: String,
}
impl SkillTest {
    pub async fn new<H: Definition>(data_dir: impl Into<PathBuf>) -> Result<Self> {
        let data_dir = data_dir.into();
        std::fs::create_dir_all(&data_dir)?;
        let env = SkillEnv {
            skill_id: "test".into(),
            listen_addr: String::new(),
            core_api_url: "http://127.0.0.1:0".into(),
            skill_secret: uuid::Uuid::new_v4().to_string(),
            config_path: data_dir.join("config.json"),
            data_dir,
        };
        let (router, _) = application::<H>(&env).await?;
        Ok(Self {
            router,
            secret: env.skill_secret,
        })
    }
    pub async fn request(&self, req: axum::extract::Request) -> Response {
        use tower::ServiceExt;
        self.router.clone().oneshot(req).await.unwrap()
    }
    pub async fn post(&self, path: &str, body: impl Serialize) -> Result<serde_json::Value> {
        use axum::body::{to_bytes, Body};
        let req = axum::http::Request::post(path)
            .header("authorization", format!("Bearer {}", self.secret))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body)?))?;
        let resp = self.request(req).await;
        let status = resp.status();
        let data = to_bytes(resp.into_body(), 8 * 1024 * 1024).await?;
        anyhow::ensure!(
            status.is_success(),
            "{status}: {}",
            String::from_utf8_lossy(&data)
        );
        Ok(serde_json::from_slice(&data)?)
    }
}

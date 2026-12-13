mod admin;
mod config;
mod control;
mod live;
mod pairing;
#[cfg(test)]
mod storage_tests;
mod store;

use axum::{
    Router,
    body::{Bytes, to_bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put as put_route},
};
use config::{Config, is_hex};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{
    env,
    path::Path as FilePath,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use store::{Operation, Outcome, Store};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    time::{self, MissedTickBehavior},
};

const MAX_ENVELOPE: usize = 65_536;
const MAX_REQUESTS: usize = 32;
const MAX_PAIRING_REQUESTS: usize = 8;
const MAX_CONNECTIONS: usize = 128;
const MESSAGE_ID: &str = "message-id";
const ACK_TOKEN: &str = "ack-token";
const SLOT_EXPIRES_IN: &str = "slot-expires-in";

#[derive(Clone)]
struct App {
    live: live::Live,
    store: Store,
    requests: Arc<Semaphore>,
    pairing_requests: Arc<Semaphore>,
    pairing: Option<pairing::Slots>,
}

#[tokio::main]
async fn main() {
    if let Err(message) = run().await {
        eprintln!("straps-relay: {message}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [command] = args.as_slice()
        && let Some(command @ ("start-pair" | "revoke-approver")) = command.to_str()
    {
        return control::client(command).await;
    }
    let [command, path] = args.as_slice() else {
        return Err(
            "usage: straps-relay <init|serve> CONFIG.json | start-pair | revoke-approver".into(),
        );
    };
    let init = match command.to_str() {
        Some("init") => true,
        Some("serve") => false,
        _ => return Err("usage: straps-relay <init|serve> CONFIG.json".into()),
    };
    let pairing = match env::var("STRAPS_RELAY_PAIRING").as_deref() {
        Ok("1") => Some(pairing::Slots::default()),
        Ok(_) | Err(env::VarError::NotUnicode(_)) => {
            return Err("STRAPS_RELAY_PAIRING must be 1 or unset".into());
        }
        Err(env::VarError::NotPresent) => None,
    };
    let config = Config::load(FilePath::new(path))?;
    let listener = if init {
        None
    } else {
        Some(
            TcpListener::bind(config.listen)
                .await
                .map_err(|e| format!("listen failed: {e}"))?,
        )
    };
    let url = env::var("STRAPS_RELAY_KVROCKS_URL").map_err(|_| "set STRAPS_RELAY_KVROCKS_URL")?;
    let store = Store::connect(&url)
        .await
        .map_err(|_| "Kvrocks connection failed")?;
    let Some(listener) = listener else {
        return store
            .register(&config.registry(), true)
            .await
            .map_err(|_| "Kvrocks initialization failed; use a dedicated empty instance".into());
    };
    let live = live::Live::open(config, store.clone()).await.map_err(|_| {
        "Kvrocks registration failed; check backend availability, initialization and existing route mappings"
    })?;
    let admin = match env::var("STRAPS_RELAY_ADMIN_ORIGIN") {
        Ok(origin) => Some(admin::Admin::new(&origin, live.clone())?),
        Err(env::VarError::NotPresent) => None,
        Err(_) => return Err("invalid admin origin".into()),
    };
    let app = App {
        live,
        store,
        requests: Arc::new(Semaphore::new(MAX_REQUESTS)),
        pairing_requests: Arc::new(Semaphore::new(MAX_PAIRING_REQUESTS)),
        pairing,
    };
    tokio::spawn(prune(app.clone()));
    let router = Router::new()
        .route("/v1/mailboxes/{route}", get(peek).delete(ack))
        .route("/v1/mailboxes/{route}/{id}", post(put));
    let router = if app.pairing.is_some() {
        router.route(
            "/v1/pairing/{slot}/{index}",
            put_route(slot_put).get(slot_get),
        )
    } else {
        router
    };
    let router = router.with_state(app);
    let router = if let Some(admin) = admin {
        control::listen(admin.clone())?;
        router.merge(admin.router())
            .route("/admin", get(|| async { axum::response::Redirect::temporary("/admin/") }))
            .route("/admin/", get(|| async {
                ([(header::CONTENT_SECURITY_POLICY, "default-src 'none'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
                  (header::REFERRER_POLICY, "no-referrer"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                  (header::HeaderName::from_static("cross-origin-opener-policy"), "same-origin")],
                 axum::response::Html(include_str!("admin.html")))
            }))
            .route("/admin/admin.js", get(|| async {
                ([(header::CONTENT_TYPE, "text/javascript"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], include_str!("admin.js"))
            }))
    } else {
        router
    }
    .layer(middleware::from_fn(no_store));
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = connections
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "connection limit closed")?;
        let (socket, _) = listener
            .accept()
            .await
            .map_err(|e| format!("accept failed: {e}"))?;
        let service = TowerToHyperService::new(router.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let mut http = http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(5))
                .keep_alive(false);
            let _ = time::timeout(
                Duration::from_secs(15),
                http.serve_connection(TokioIo::new(socket), service),
            )
            .await;
        });
    }
}

async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn authorized(app: &App, route: &str, headers: &HeaderMap, send: bool) -> bool {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next().and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let Some((scheme, bearer)) = value.split_once(' ') else {
        return false;
    };
    values.next().is_none()
        && scheme.eq_ignore_ascii_case("bearer")
        && app
            .live
            .snapshot()
            .routes
            .get(route)
            .is_some_and(|route| route.authorize(bearer, send))
}

fn now_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

async fn apply(app: &App, route: &str, operation: Operation<'_>) -> Result<Outcome, StatusCode> {
    let now = now_ms().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    app.store
        .apply(route, operation, now)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn prune(app: App) {
    let mut interval = time::interval(Duration::from_secs(60));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        for route in app.live.snapshot().routes.keys() {
            let _ = apply(&app, route, Operation::Prune).await;
        }
        if let Some(slots) = &app.pairing {
            slots.prune(Instant::now());
        }
    }
}

fn slot_index(index: &str) -> Option<u8> {
    match index.as_bytes() {
        [digit @ b'1'..=b'5'] => Some(digit - b'0'),
        _ => None,
    }
}

fn expires(seconds: u64) -> [(&'static str, String); 1] {
    [(SLOT_EXPIRES_IN, seconds.to_string())]
}

async fn slot_put(
    State(app): State<App>,
    Path((slot, index)): Path<(String, String)>,
    request: Request,
) -> Result<Response, StatusCode> {
    let slots = app.pairing.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let index = slot_index(&index).ok_or(StatusCode::NOT_FOUND)?;
    if !pairing::valid_slot(&slot) {
        return Err(StatusCode::NOT_FOUND);
    }
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .is_none_or(|value| value != "application/octet-stream")
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let _permit = app
        .pairing_requests
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let body = time::timeout(
        Duration::from_secs(5),
        to_bytes(request.into_body(), pairing::PREFIX + pairing::MAX_MESSAGE),
    )
    .await
    .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
    .map_err(|error| {
        if std::error::Error::source(&error)
            .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
        {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        }
    })?;
    match slots.write(&slot, index, &body, Instant::now()) {
        pairing::Write::Created(left) => Ok((StatusCode::CREATED, expires(left)).into_response()),
        pairing::Write::Duplicate(left) => {
            Ok((StatusCode::NO_CONTENT, expires(left)).into_response())
        }
        pairing::Write::Conflict => Err(StatusCode::CONFLICT),
        pairing::Write::Forbidden => Err(StatusCode::FORBIDDEN),
        pairing::Write::Missing => Err(StatusCode::NOT_FOUND),
        pairing::Write::TooLarge => Err(StatusCode::PAYLOAD_TOO_LARGE),
        pairing::Write::Full => Err(StatusCode::TOO_MANY_REQUESTS),
        pairing::Write::Invalid => Err(StatusCode::BAD_REQUEST),
    }
}

async fn slot_get(
    State(app): State<App>,
    Path((slot, index)): Path<(String, String)>,
) -> Result<Response, StatusCode> {
    let slots = app.pairing.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let index = slot_index(&index).ok_or(StatusCode::NOT_FOUND)?;
    let _permit = app
        .pairing_requests
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    match slots.read(&slot, index, Instant::now()) {
        pairing::Read::Message(body, left) => Ok((
            [(
                header::CONTENT_TYPE.as_str(),
                "application/octet-stream".to_owned(),
            )],
            expires(left),
            body,
        )
            .into_response()),
        pairing::Read::Empty(left) => Ok((StatusCode::NO_CONTENT, expires(left)).into_response()),
        pairing::Read::Missing => Err(StatusCode::NOT_FOUND),
    }
}

async fn put(
    State(app): State<App>,
    Path((route, id)): Path<(String, String)>,
    request: Request,
) -> Result<StatusCode, StatusCode> {
    if !authorized(&app, &route, request.headers(), true) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if !is_hex(&id, 32) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .is_none_or(|value| value != "application/octet-stream")
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let _permit = app
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let payload = time::timeout(
        Duration::from_secs(5),
        to_bytes(request.into_body(), MAX_ENVELOPE),
    )
    .await
    .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
    .map_err(|error| {
        if std::error::Error::source(&error)
            .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
        {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        }
    })?;
    if payload.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut token = [0; 16];
    getrandom::fill(&mut token).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let token = hex::encode(token);
    match apply(
        &app,
        &route,
        Operation::Put {
            id: &id,
            token: &token,
            payload: &payload,
        },
    )
    .await?
    {
        Outcome::Created => Ok(StatusCode::CREATED),
        Outcome::Duplicate => Ok(StatusCode::NO_CONTENT),
        Outcome::Conflict => Err(StatusCode::CONFLICT),
        Outcome::Full => Err(StatusCode::TOO_MANY_REQUESTS),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn peek(
    State(app): State<App>,
    Path(route): Path<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    if !authorized(&app, &route, &headers, false) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let _permit = app
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    match apply(&app, &route, Operation::Peek).await? {
        Outcome::Empty => Ok(StatusCode::NO_CONTENT.into_response()),
        Outcome::Message { id, token, payload } => Ok((
            [
                (
                    header::CONTENT_TYPE.as_str(),
                    "application/octet-stream".to_owned(),
                ),
                (MESSAGE_ID, id),
                (ACK_TOKEN, token),
            ],
            Bytes::from(payload),
        )
            .into_response()),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn ack(
    State(app): State<App>,
    Path(route): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    if !authorized(&app, &route, &headers, false) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut tokens = headers.get_all(ACK_TOKEN).iter();
    let token = tokens
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|token| is_hex(token, 32))
        .ok_or(StatusCode::BAD_REQUEST)?;
    if tokens.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let _permit = app
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    match apply(&app, &route, Operation::Ack(token)).await? {
        Outcome::Acknowledged => Ok(StatusCode::NO_CONTENT),
        Outcome::Missing => Err(StatusCode::NOT_FOUND),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

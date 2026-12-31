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
    extract::{Path, RawQuery, Request, State},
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
    collections::HashMap,
    env,
    path::Path as FilePath,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use store::{Operation, Outcome, Store};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore},
    time::{self, MissedTickBehavior},
};

const MAX_ENVELOPE: usize = 65_536;
const MAX_REQUESTS: usize = 32;
const MAX_PAIRING_REQUESTS: usize = 8;
const MAX_CONNECTIONS: usize = 128;
const MAX_WAIT_SECONDS: u8 = 8;
const MAX_BATCH: u8 = 32;
const MAX_WAITERS: usize = 64;
const MAX_ROUTE_WAITERS: usize = 8;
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
    waiter_permits: Arc<Semaphore>,
    route_waiters: Arc<Mutex<HashMap<String, Arc<RouteWaiters>>>>,
}

struct RouteWaiters {
    notify: Notify,
    permits: Semaphore,
}

impl App {
    fn new(live: live::Live, store: Store, pairing: Option<pairing::Slots>) -> Self {
        Self {
            live,
            store,
            requests: Arc::new(Semaphore::new(MAX_REQUESTS)),
            pairing_requests: Arc::new(Semaphore::new(MAX_PAIRING_REQUESTS)),
            pairing,
            waiter_permits: Arc::new(Semaphore::new(MAX_WAITERS)),
            route_waiters: Arc::default(),
        }
    }

    fn waiter_map(&self) -> MutexGuard<'_, HashMap<String, Arc<RouteWaiters>>> {
        self.route_waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn waiters_for(&self, route: &str) -> Arc<RouteWaiters> {
        self.waiter_map()
            .entry(route.to_owned())
            .or_insert_with(|| {
                Arc::new(RouteWaiters {
                    notify: Notify::new(),
                    permits: Semaphore::new(MAX_ROUTE_WAITERS),
                })
            })
            .clone()
    }

    async fn submit(&self, route: &str, operation: Operation<'_>) -> Result<Outcome, StatusCode> {
        let outcome = apply(self, route, operation).await?;
        if matches!(outcome, Outcome::Created | Outcome::Duplicate)
            && let Some(waiters) = self.waiter_map().get(route)
        {
            waiters.notify.notify_waiters();
        }
        Ok(outcome)
    }

    async fn peek_or_empty(
        &self,
        route: &str,
        operation: Operation<'_>,
    ) -> Result<Outcome, StatusCode> {
        let Ok(_permit) = self.requests.try_acquire() else {
            return Ok(Outcome::Empty);
        };
        apply(self, route, operation).await
    }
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
    let app = App::new(live, store, pairing);
    tokio::spawn(prune(app.clone()));
    let router = Router::new()
        .route("/v1/mailboxes/{route}", get(peek).delete(ack))
        .route("/v1/mailboxes/{route}/slots", get(list_slots))
        .route(
            "/v1/mailboxes/{route}/slots/{n}",
            put_route(put_slot).get(get_slot),
        )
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
    octet_stream(request.headers())?;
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
    octet_stream(request.headers())?;
    let _permit = app
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let payload = envelope(request).await?;
    let mut token = [0; 16];
    getrandom::fill(&mut token).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let token = hex::encode(token);
    match app
        .submit(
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

async fn envelope(request: Request) -> Result<Bytes, StatusCode> {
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
    Ok(payload)
}

fn mailbox_slot(n: &str) -> Result<u8, StatusCode> {
    n.parse()
        .ok()
        .filter(|slot: &u8| *slot < store::SLOTS && slot.to_string() == n)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn put_slot(
    State(app): State<App>,
    Path((route, n)): Path<(String, String)>,
    request: Request,
) -> Result<StatusCode, StatusCode> {
    let n = mailbox_slot(&n)?;
    if !authorized(&app, &route, request.headers(), true) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let id = single_hex_header(request.headers(), MESSAGE_ID)?.to_owned();
    octet_stream(request.headers())?;
    let _permit = app
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let payload = envelope(request).await?;
    let now = now_ms().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    app.store
        .put_slot(&route, n, &id, &payload, now)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_slots(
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
    let now = now_ms().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let entries = app
        .store
        .list_slots(&route, now)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let slots: Vec<String> = entries
        .iter()
        .map(|entry| {
            format!(
                r#"{{"n":{},"id":"{}","age":{}}}"#,
                entry.n, entry.id, entry.age
            )
        })
        .collect();
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        format!(r#"{{"slots":[{}]}}"#, slots.join(",")),
    )
        .into_response())
}

async fn get_slot(
    State(app): State<App>,
    Path((route, n)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let n = mailbox_slot(&n)?;
    if !authorized(&app, &route, &headers, false) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let _permit = app
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let now = now_ms().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    match app.store.get_slot(&route, n, now).await {
        Ok(Some((id, payload))) => Ok((
            [
                (
                    header::CONTENT_TYPE.as_str(),
                    "application/octet-stream".to_owned(),
                ),
                (MESSAGE_ID, id),
            ],
            Bytes::from(payload),
        )
            .into_response()),
        Ok(None) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

fn read_query(query: Option<&str>) -> Result<(Option<u8>, Option<u8>), StatusCode> {
    let Some(query) = query else {
        return Ok((None, None));
    };
    let Some(rest) = query.strip_prefix("max=") else {
        return Ok((None, Some(wait_seconds(query)?)));
    };
    let (max, wait) = match rest.split_once('&') {
        Some((max, wait)) => (max, Some(wait_seconds(wait)?)),
        None => (rest, None),
    };
    let max = max
        .parse()
        .ok()
        .filter(|count: &u8| (1..=MAX_BATCH).contains(count) && count.to_string() == max)
        .ok_or(StatusCode::BAD_REQUEST)?;
    Ok((Some(max), wait))
}

fn wait_seconds(query: &str) -> Result<u8, StatusCode> {
    match query.strip_prefix("wait=").map(str::as_bytes) {
        Some([digit @ b'1'..=b'9']) => Some(digit - b'0')
            .filter(|seconds| *seconds <= MAX_WAIT_SECONDS)
            .ok_or(StatusCode::BAD_REQUEST),
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

async fn peek(
    State(app): State<App>,
    Path(route): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    if !authorized(&app, &route, &headers, false) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let (max, wait) = read_query(query.as_deref())?;
    let operation = || max.map_or(Operation::Peek, Operation::PeekMany);
    let Some(wait) = wait else {
        let _permit = app
            .requests
            .try_acquire()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return peek_response(apply(&app, &route, operation()).await?);
    };
    let deadline = time::Instant::now() + Duration::from_secs(wait.into());
    let waiters = app.waiters_for(&route);
    let _route_permit = waiters
        .permits
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let _waiter = app
        .waiter_permits
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let notified = waiters.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let outcome = app.peek_or_empty(&route, operation()).await?;
    if outcome != Outcome::Empty || time::Instant::now() >= deadline {
        return peek_response(outcome);
    }
    tokio::select! {
        _ = &mut notified => {}
        _ = time::sleep_until(deadline) => {}
    }
    peek_response(app.peek_or_empty(&route, operation()).await?)
}

fn octet_stream(headers: &HeaderMap) -> Result<(), StatusCode> {
    if headers
        .get(header::CONTENT_TYPE)
        .is_none_or(|value| value != "application/octet-stream")
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    Ok(())
}

fn single_hex_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, StatusCode> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_hex(value, 32))
        .ok_or(StatusCode::BAD_REQUEST)?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(value)
}

fn peek_response(outcome: Outcome) -> Result<Response, StatusCode> {
    match outcome {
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
        Outcome::Messages(frames) => {
            let mut body = Vec::new();
            for frame in frames {
                let length = u32::try_from(frame.payload.len())
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                body.extend_from_slice(frame.id.as_bytes());
                body.extend_from_slice(frame.token.as_bytes());
                body.extend_from_slice(&length.to_be_bytes());
                body.extend_from_slice(&frame.payload);
            }
            Ok((
                [(header::CONTENT_TYPE, "application/octet-stream")],
                Bytes::from(body),
            )
                .into_response())
        }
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
    let token = single_hex_header(&headers, ACK_TOKEN)?;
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

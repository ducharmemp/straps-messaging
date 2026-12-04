use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header::ORIGIN},
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use webauthn_rs::prelude::*;

use crate::{
    config::validate_pair,
    live::{Live, WriteError},
};

const TTL: Duration = Duration::from_secs(120);
const MAX_ASSERTIONS: usize = 16;
const DENIED: StatusCode = StatusCode::FORBIDDEN;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
type Reply = Result<Json<Value>, StatusCode>;

pub(super) fn write_status(error: WriteError) -> StatusCode {
    match error {
        WriteError::Denied => DENIED,
        WriteError::Conflict => StatusCode::CONFLICT,
        WriteError::Unavailable(_) => UNAVAILABLE,
    }
}

#[derive(Clone)]
pub struct Admin(Arc<Inner>);

struct Inner {
    origin: String,
    webauthn: Webauthn,
    live: Live,
    state: Arc<Mutex<Ceremonies>>,
}

#[derive(Default)]
struct Ceremonies {
    window: Option<Window>,
    registration: Option<(String, Instant, PasskeyRegistration)>,
    approvals: HashMap<String, Approval>,
    uncertain: bool,
}

struct Window {
    code: String,
    expires: Instant,
    remaining: u8,
}

struct Approval {
    expires: Instant,
    routes: String,
    pair: String,
    credential: String,
    ceremony: PasskeyAuthentication,
}

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| "system randomness unavailable".to_string())?;
    Ok(bytes)
}

fn code_value(n: u32) -> Option<String> {
    (n < 4_000_000_000).then(|| format!("{:09}", n % 1_000_000_000))
}

fn code() -> Result<String, String> {
    loop {
        if let Some(code) = code_value(u32::from_le_bytes(random()?)) {
            return Ok(code);
        }
    }
}

impl Ceremonies {
    fn prune(&mut self, now: Instant) {
        self.window.take_if(|w| now >= w.expires);
        self.registration.take_if(|(_, expires, _)| now >= *expires);
        self.approvals.retain(|_, a| now < a.expires);
    }

    fn guess(&mut self, code: &str, now: Instant) -> Result<Instant, StatusCode> {
        self.prune(now);
        let w = self.window.as_mut().ok_or(DENIED)?;
        w.remaining -= 1;
        let expires = w.expires;
        let correct = bool::from(w.code.as_bytes().ct_eq(code.as_bytes()));
        if correct || w.remaining == 0 {
            self.window = None;
        }
        if correct { Ok(expires) } else { Err(DENIED) }
    }
}

fn exact_origin(origin: &str) -> Result<Url, String> {
    let invalid = "admin origin must be a canonical HTTPS origin with a domain name";
    let url = Url::parse(origin).map_err(|_| invalid)?;
    if url.scheme() != "https"
        || url.domain().is_none()
        || url.origin().ascii_serialization() != origin
    {
        return Err(invalid.into());
    }
    Ok(url)
}

fn check_origin(headers: &HeaderMap, origin: &str) -> Result<(), StatusCode> {
    let mut values = headers.get_all(ORIGIN).iter();
    if values.next().map(|v| v.as_bytes()) != Some(origin.as_bytes()) || values.next().is_some() {
        return Err(DENIED);
    }
    Ok(())
}

async fn require_origin(
    State(admin): State<Admin>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    check_origin(req.headers(), &admin.0.origin)?;
    Ok(next.run(req).await)
}

fn unexpired(expires: Instant, now: Instant) -> Result<(), StatusCode> {
    if now < expires { Ok(()) } else { Err(DENIED) }
}

fn verify<T, E>(
    expires: Instant,
    now: impl Fn() -> Instant,
    ceremony: impl FnOnce() -> Result<T, E>,
) -> Result<T, StatusCode> {
    unexpired(expires, now())?;
    let value = ceremony().map_err(|_| DENIED)?;
    unexpired(expires, now())?;
    Ok(value)
}

impl Admin {
    pub fn new(origin: &str, live: Live) -> Result<Self, String> {
        let url = exact_origin(origin)?;
        let webauthn = WebauthnBuilder::new(url.domain().unwrap(), &url)
            .and_then(|b| b.rp_name("Straps relay").timeout(TTL).build())
            .map_err(|_| "invalid WebAuthn configuration")?;
        Ok(Self(Arc::new(Inner {
            origin: origin.into(),
            live,
            webauthn,
            state: Arc::default(),
        })))
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/admin/pair/start", post(pair_start))
            .route("/admin/pair/finish", post(pair_finish))
            .route("/admin/approve/start", post(approve_start))
            .route("/admin/approve/finish", post(approve_finish))
            .layer(DefaultBodyLimit::max(96 * 1024))
            .route_layer(middleware::from_fn_with_state(self.clone(), require_origin))
            .with_state(self.clone())
    }

    pub async fn start_pair(&self) -> Result<String, String> {
        let mut s = self.0.state.lock().await;
        s.prune(Instant::now());
        if s.uncertain {
            return Err("approver state uncertain; revoke before enrollment".into());
        }
        if s.window.is_some() || s.registration.is_some() {
            return Err("pairing already in progress".into());
        }
        if self.0.live.approver().await?.is_some() {
            return Err("approver already enrolled".into());
        }
        let code = code()?;
        s.window = Some(Window {
            code: code.clone(),
            expires: Instant::now() + TTL,
            remaining: 5,
        });
        Ok(code)
    }

    pub async fn revoke(&self) -> Result<String, String> {
        let mut s = self.0.state.lock().await;
        *s = Ceremonies {
            uncertain: true,
            ..Default::default()
        };
        let old = self.0.live.approver().await?;
        self.0
            .live
            .replace_approver(old.as_deref(), None, None)
            .await
            .map_err(|_| "revocation not confirmed")?;
        s.uncertain = false;
        Ok("revoked".into())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairStart {
    code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveStart {
    routes: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finish {
    id: String,
    credential: Value,
}

async fn pair_start(State(a): State<Admin>, Json(body): Json<PairStart>) -> Reply {
    let mut s = a.0.state.lock().await;
    if s.uncertain {
        return Err(UNAVAILABLE);
    }
    let expires = s.guess(&body.code, Instant::now())?;
    let id = hex::encode(random::<16>().map_err(|_| UNAVAILABLE)?);
    let user = Uuid::from_bytes(random().map_err(|_| UNAVAILABLE)?);
    let (options, state) =
        a.0.webauthn
            .start_passkey_registration(user, "approver", "Relay approver", None)
            .map_err(|_| UNAVAILABLE)?;
    s.registration = Some((id.clone(), expires, state));
    Ok(Json(json!({"id":id,"options":options})))
}

async fn pair_finish(State(a): State<Admin>, Json(body): Json<Finish>) -> Reply {
    let mut s = a.0.state.lock().await;
    if s.uncertain {
        return Err(UNAVAILABLE);
    }
    let (_, expires, state) = s
        .registration
        .take_if(|(id, _, _)| id == &body.id)
        .ok_or(DENIED)?;
    let input = serde_json::from_value(body.credential).map_err(|_| DENIED)?;
    let key = verify(expires, Instant::now, || {
        a.0.webauthn.finish_passkey_registration(&input, &state)
    })?;
    let stored = serde_json::to_string(&key).map_err(|_| UNAVAILABLE)?;
    s.uncertain = true;
    if let Err(error) =
        a.0.live
            .replace_approver(None, Some(&stored), Some(expires))
            .await
    {
        s.uncertain = matches!(error, WriteError::Unavailable(_));
        return Err(write_status(error));
    }
    s.uncertain = false;
    Ok(Json(json!({})))
}

async fn approve_start(State(a): State<Admin>, Json(body): Json<ApproveStart>) -> Reply {
    let mut s = a.0.state.lock().await;
    if s.uncertain {
        return Err(UNAVAILABLE);
    }
    s.prune(Instant::now());
    if s.approvals.len() >= MAX_ASSERTIONS {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let pair = validate_pair(&body.routes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let credential =
        a.0.live
            .approver()
            .await
            .map_err(|_| UNAVAILABLE)?
            .ok_or(DENIED)?;
    let key = serde_json::from_str(&credential).map_err(|_| UNAVAILABLE)?;
    let (options, ceremony) =
        a.0.webauthn
            .start_passkey_authentication(&[key])
            .map_err(|_| UNAVAILABLE)?;
    let id = hex::encode(random::<16>().map_err(|_| UNAVAILABLE)?);
    s.approvals.insert(
        id.clone(),
        Approval {
            expires: Instant::now() + TTL,
            routes: body.routes,
            pair,
            credential,
            ceremony,
        },
    );
    Ok(Json(json!({"id":id,"options":options})))
}

async fn approve_finish(State(a): State<Admin>, Json(body): Json<Finish>) -> Reply {
    let mut s = a.0.state.clone().lock_owned().await;
    if s.uncertain {
        return Err(UNAVAILABLE);
    }
    let approval = s.approvals.remove(&body.id).ok_or(DENIED)?;
    let input = serde_json::from_value(body.credential).map_err(|_| DENIED)?;
    let old = approval.credential;
    let mut key: Passkey = serde_json::from_str(&old).map_err(|_| UNAVAILABLE)?;
    let result = verify(approval.expires, Instant::now, || {
        a.0.webauthn
            .finish_passkey_authentication(&input, &approval.ceremony)
    })?;
    if !result.user_verified() {
        return Err(DENIED);
    }
    tokio::spawn(async move {
        let updated = if key.update_credential(&result).ok_or(DENIED)? {
            serde_json::to_string(&key).map_err(|_| UNAVAILABLE)?
        } else {
            old.clone()
        };
        let result =
            a.0.live
                .approve(&approval.routes, &old, &updated, approval.expires)
                .await;
        drop(s);
        result.map_err(write_status)?;
        Ok(Json(json!({"pair": approval.pair})))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn window(expires: Instant) -> Ceremonies {
        Ceremonies {
            window: Some(Window {
                code: "000000001".into(),
                expires,
                remaining: 5,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn uniform_code_buckets_reject_the_partial_tail() {
        for bucket in 0..4 {
            assert_eq!(
                code_value(bucket * 1_000_000_000).as_deref(),
                Some("000000000")
            );
            assert_eq!(
                code_value(bucket * 1_000_000_000 + 999_999_999).as_deref(),
                Some("999999999")
            );
        }
        assert_eq!(code_value(4_000_000_000), None);
        assert_eq!(code_value(u32::MAX), None);
    }

    #[test]
    fn fifth_guess_can_succeed_but_sixth_cannot() {
        let now = Instant::now();
        for success in [false, true] {
            let mut s = window(now + TTL);
            for _ in 0..4 {
                assert_eq!(s.guess("123", now), Err(DENIED));
            }
            let fifth = s.guess(if success { "000000001" } else { "000000002" }, now);
            assert_eq!(fifth.is_ok(), success);
            assert_eq!(s.guess("000000001", now), Err(DENIED));
        }
        assert_eq!(window(now).guess("000000001", now), Err(DENIED));
    }

    #[test]
    fn verification_must_complete_before_expiry() {
        let start = Instant::now();
        let expires = start + TTL;
        let clock = Cell::new(start);
        assert_eq!(
            verify(
                expires,
                || clock.get(),
                || {
                    clock.set(expires);
                    Ok::<_, ()>(())
                }
            ),
            Err(DENIED)
        );
        assert_eq!(
            verify(expires, || expires, || -> Result<(), ()> { panic!() }),
            Err(DENIED)
        );
        assert_eq!(verify(expires, || start, || Ok::<_, ()>(7)), Ok(7));
    }

    #[test]
    fn configuration_and_requests_require_an_exact_https_origin() {
        let origin = "https://relay.example:8443";
        assert!(exact_origin(origin).is_ok());
        for bad in [
            "http://relay.example",
            "https://relay.example/",
            "https://relay.example/a",
            "https://u@relay.example",
            "https://relay.example?",
            "https://relay.example#fragment",
            "https://RELAY.example",
        ] {
            assert!(exact_origin(bad).is_err());
        }
        let mut h = HeaderMap::new();
        assert_eq!(check_origin(&h, origin), Err(DENIED));
        for bad in [
            "https://relay.example",
            "https://sub.relay.example:8443",
            "null",
        ] {
            h.insert(ORIGIN, bad.parse().unwrap());
            assert_eq!(check_origin(&h, origin), Err(DENIED));
        }
        h.insert(ORIGIN, origin.parse().unwrap());
        assert_eq!(check_origin(&h, origin), Ok(()));
        h.append(ORIGIN, origin.parse().unwrap());
        assert_eq!(check_origin(&h, origin), Err(DENIED));
    }
}

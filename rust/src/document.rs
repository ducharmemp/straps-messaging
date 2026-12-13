use crate::{Context, key_from_hex};
use openssl::{rand::rand_bytes, sha::sha256};
use reqwest::{Url, blocking::Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{env, fs, time::Duration};

pub type Fallible<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub const MAX_LABEL: usize = 64;
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    pub route: String,
    pub token: String,
    pub key: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pairing {
    pub v: u64,
    pub role: String,
    pub origin: String,
    pub pair: String,
    pub send: Channel,
    pub receive: Channel,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub pair: String,
    pub direction: String,
    pub id: String,
    pub send_sha256: String,
    pub receive_sha256: String,
}

pub struct Provisioned {
    pub editor: Pairing,
    pub app: Pairing,
    pub routes: [Route; 2],
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_bytes<const N: usize>() -> Fallible<[u8; N]> {
    let mut bytes = [0; N];
    rand_bytes(&mut bytes)?;
    Ok(bytes)
}

pub fn random(n: usize) -> Fallible<String> {
    let mut bytes = vec![0; n];
    rand_bytes(&mut bytes)?;
    Ok(hex(&bytes))
}

pub fn valid_hex(value: &str, n: usize) -> bool {
    value.len() == n
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn origin(value: &str) -> Fallible<()> {
    let url = Url::parse(value)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || url.origin().ascii_serialization() != value
    {
        return Err(
            "origin must be a canonical HTTPS origin without path, credentials, query or fragment"
                .into(),
        );
    }
    Ok(())
}

fn spacing(c: char) -> bool {
    matches!(
        c,
        ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{34f}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

pub fn valid_label(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    !chars.first().is_some_and(|&c| spacing(c))
        && !chars.last().is_some_and(|&c| spacing(c))
        && !chars.windows(2).any(|w| spacing(w[0]) && spacing(w[1]))
        && !value.is_empty()
        && value.len() <= MAX_LABEL
        && !value.chars().any(|c| {
            invisible(c)
                || c.is_control()
                || matches!(
                    c,
                    '\u{ad}'
                        | '\u{600}'..='\u{605}'
                        | '\u{61c}'
                        | '\u{6dd}'
                        | '\u{70f}'
                        | '\u{890}'..='\u{891}'
                        | '\u{8e2}'
                        | '\u{180e}'
                        | '\u{200b}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2060}'..='\u{206f}'
                        | '\u{feff}'
                        | '\u{fff9}'..='\u{fffb}'
                        | '\u{110bd}'
                        | '\u{110cd}'
                        | '\u{13430}'..='\u{1343f}'
                        | '\u{1bca0}'..='\u{1bca3}'
                        | '\u{1d173}'..='\u{1d17a}'
                        | '\u{e0001}'
                        | '\u{e0020}'..='\u{e007f}'
                )
        })
}

impl Pairing {
    pub fn validate(&self) -> Fallible<()> {
        origin(&self.origin)?;
        if self.v != 1
            || !matches!(self.role.as_str(), "editor" | "app")
            || !valid_hex(&self.pair, 32)
        {
            return Err("invalid pairing version, role or pair".into());
        }
        for channel in [&self.send, &self.receive] {
            if !valid_hex(&channel.route, 32)
                || !valid_hex(&channel.token, 64)
                || !valid_hex(&channel.key, 64)
            {
                return Err("invalid pairing channel".into());
            }
        }
        if self.send.route == self.receive.route
            || self.send.token == self.receive.token
            || self.send.key == self.receive.key
        {
            return Err("pairing channels must be independent".into());
        }
        Ok(())
    }

    pub fn context(&self, id: &str, sending: bool) -> Context {
        let editor_sends = (self.role == "editor") == sending;
        Context {
            pair: self.pair.clone(),
            route: if sending {
                &self.send.route
            } else {
                &self.receive.route
            }
            .clone(),
            mid: id.into(),
            direction: if editor_sends {
                "editor-to-app"
            } else {
                "app-to-editor"
            }
            .into(),
        }
    }
}

pub fn digest(token: &str) -> Fallible<String> {
    Ok(hex(&sha256(&key_from_hex(token)?)))
}

pub struct ProvisionInputs {
    pub pair: String,
    pub forward: Channel,
    pub backward: Channel,
    pub receive_forward: String,
    pub receive_backward: String,
}

impl ProvisionInputs {
    pub fn random() -> Fallible<Self> {
        Ok(Self {
            pair: random(16)?,
            forward: Channel {
                route: random(16)?,
                token: random(32)?,
                key: random(32)?,
            },
            backward: Channel {
                route: random(16)?,
                token: random(32)?,
                key: random(32)?,
            },
            receive_forward: random(32)?,
            receive_backward: random(32)?,
        })
    }
}

pub fn provision_pair(value: &str) -> Fallible<Provisioned> {
    provision_with(value, ProvisionInputs::random()?)
}

pub fn provision_with(value: &str, inputs: ProvisionInputs) -> Fallible<Provisioned> {
    origin(value)?;
    let ProvisionInputs {
        pair,
        forward,
        backward,
        receive_forward,
        receive_backward,
    } = inputs;
    let editor = Pairing {
        v: 1,
        role: "editor".into(),
        origin: value.into(),
        pair: pair.clone(),
        send: forward.clone(),
        receive: Channel {
            token: receive_backward.clone(),
            ..backward.clone()
        },
    };
    let app = Pairing {
        v: 1,
        role: "app".into(),
        origin: value.into(),
        pair: pair.clone(),
        send: backward.clone(),
        receive: Channel {
            token: receive_forward.clone(),
            ..forward.clone()
        },
    };
    editor.validate()?;
    app.validate()?;
    let routes = [
        Route {
            pair: pair.clone(),
            direction: "editor-to-app".into(),
            id: forward.route.clone(),
            send_sha256: digest(&forward.token)?,
            receive_sha256: digest(&receive_forward)?,
        },
        Route {
            pair,
            direction: "app-to-editor".into(),
            id: backward.route.clone(),
            send_sha256: digest(&backward.token)?,
            receive_sha256: digest(&receive_backward)?,
        },
    ];
    validate_routes(&routes)?;
    Ok(Provisioned {
        editor,
        app,
        routes,
    })
}

pub fn validate_routes(routes: &[Route]) -> Fallible<()> {
    let [forward, backward] = routes else {
        return Err("expected exactly two routes".into());
    };
    let digests = [
        &forward.send_sha256,
        &forward.receive_sha256,
        &backward.send_sha256,
        &backward.receive_sha256,
    ];
    let distinct = digests
        .iter()
        .enumerate()
        .all(|(i, a)| digests[i + 1..].iter().all(|b| a != b));
    if forward.direction != "editor-to-app"
        || backward.direction != "app-to-editor"
        || forward.pair != backward.pair
        || forward.id == backward.id
        || !distinct
        || ![forward, backward].iter().all(|r| {
            valid_hex(&r.pair, 32)
                && valid_hex(&r.id, 32)
                && valid_hex(&r.send_sha256, 64)
                && valid_hex(&r.receive_sha256, 64)
        })
    {
        return Err(
            "routes must be one valid pair, editor-to-app first, with distinct IDs and digests"
                .into(),
        );
    }
    Ok(())
}

pub fn validate_app_pairing(app: &Pairing, routes: &[Route], code_origin: &str) -> Fallible<()> {
    app.validate()?;
    validate_routes(routes)?;
    let [forward, backward] = routes else {
        unreachable!()
    };
    if app.role != "app"
        || app.origin != code_origin
        || forward.pair != app.pair
        || app.send.route != backward.id
        || app.receive.route != forward.id
        || digest(&app.send.token)? != backward.send_sha256
        || digest(&app.receive.token)? != forward.receive_sha256
    {
        return Err("app pairing does not match its routes or origin".into());
    }
    Ok(())
}

pub fn canonical_routes(routes: &[Route]) -> Fallible<String> {
    validate_routes(routes)?;
    Ok(serde_json::to_string(routes)?)
}

pub(crate) fn crockford(bits: &[u8], chars: usize) -> String {
    let mut out = String::with_capacity(chars);
    let total = bits.len() * 8;
    let start = total - chars * 5;
    for index in 0..chars {
        let mut value = 0;
        for bit in 0..5 {
            let position = start + index * 5 + bit;
            value = value << 1 | (bits[position / 8] >> (7 - position % 8) & 1);
        }
        out.push(CROCKFORD[value as usize] as char);
    }
    out
}

pub fn approval_check(routes: &[Route]) -> Fallible<String> {
    let mut input = b"straps-pair-v1 routes".to_vec();
    input.extend_from_slice(canonical_routes(routes)?.as_bytes());
    let hash = sha256(&input);
    let mut top = [0u8; 8];
    top.copy_from_slice(&hash[..8]);
    let value = u64::from_be_bytes(top) >> 4;
    let text = crockford(&value.to_be_bytes(), 12);
    Ok(format!("{}-{}-{}", &text[..4], &text[4..8], &text[8..]))
}

pub fn http_client(timeout: Duration) -> Fallible<Client> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .https_only(true)
        .timeout(timeout);
    if let Some(path) = env::var_os("SSL_CERT_FILE") {
        let pem = fs::read(path)?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem)? {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder.build()?)
}

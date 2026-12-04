use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const MAX_CONFIG_BYTES: usize = 64 * 1024;
const MAX_ROUTES: usize = 64;
const ID_HEX_LEN: usize = 32;
const TOKEN_BYTES: usize = 32;

#[derive(Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub routes: BTreeMap<String, Route>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Route {
    pair: String,
    direction: Direction,
    send_digest: [u8; TOKEN_BYTES],
    receive_digest: [u8; TOKEN_BYTES],
}

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
enum Direction {
    EditorToApp,
    AppToEditor,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Self::EditorToApp => "editor-to-app",
            Self::AppToEditor => "app-to-editor",
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ConfigFile {
    Object {
        listen: String,
        routes: Vec<RouteFile>,
    },
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RouteFile {
    Object {
        id: String,
        pair: String,
        direction: Direction,
        send_sha256: String,
        receive_sha256: String,
    },
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|err| format!("open relay config: {err}"))?;
        let mut bytes = Vec::new();
        file.take((MAX_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("read relay config: {err}"))?;
        if bytes.len() > MAX_CONFIG_BYTES {
            return Err(format!("relay config exceeds {MAX_CONFIG_BYTES} bytes"));
        }
        Self::parse(&bytes)
    }

    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let ConfigFile::Object { listen, routes } =
            serde_json::from_slice(bytes).map_err(|err| {
                format!(
                    "invalid relay config JSON or schema at line {}, column {}",
                    err.line(),
                    err.column()
                )
            })?;
        let listen: SocketAddr = listen
            .parse()
            .map_err(|_| "listen must be a socket address")?;
        if !listen.ip().is_loopback() {
            return Err("listen must use a loopback address".into());
        }
        Self::from_routes(listen, routes)
    }

    fn from_routes(listen: SocketAddr, routes: Vec<RouteFile>) -> Result<Self, String> {
        if !(1..=MAX_ROUTES).contains(&routes.len()) {
            return Err(format!(
                "relay config must contain 1 to {MAX_ROUTES} routes"
            ));
        }

        let mut pairs = BTreeMap::<String, BTreeSet<Direction>>::new();
        let mut digests = BTreeSet::new();
        let mut validated = BTreeMap::new();
        for (index, route) in routes.into_iter().enumerate() {
            let RouteFile::Object {
                id,
                pair,
                direction,
                send_sha256,
                receive_sha256,
            } = route;
            if !is_hex(&id, ID_HEX_LEN) || !is_hex(&pair, ID_HEX_LEN) {
                return Err(format!(
                    "routes[{index}]: id and pair must each be 32 lowercase hex characters"
                ));
            }
            let send_digest = decode_token(&send_sha256).ok_or_else(|| {
                format!("routes[{index}]: send_sha256 must be 64 lowercase hex characters")
            })?;
            let receive_digest = decode_token(&receive_sha256).ok_or_else(|| {
                format!("routes[{index}]: receive_sha256 must be 64 lowercase hex characters")
            })?;
            if !digests.insert(send_digest) || !digests.insert(receive_digest) {
                return Err(format!(
                    "routes[{index}]: credential digests must be unique"
                ));
            }
            if !pairs.entry(pair.clone()).or_default().insert(direction) {
                return Err(format!("routes[{index}]: duplicate direction for pair"));
            }
            let route = Route {
                pair,
                direction,
                send_digest,
                receive_digest,
            };
            if validated.insert(id, route).is_some() {
                return Err(format!("routes[{index}]: duplicate route id"));
            }
        }
        if pairs.values().any(|directions| directions.len() != 2) {
            return Err(
                "each pair must contain one editor-to-app and one app-to-editor route".into(),
            );
        }
        Ok(Self {
            listen,
            routes: validated,
        })
    }

    pub(crate) fn add_pair(&mut self, pair: &Self) -> Result<(), String> {
        let mut digests: BTreeSet<_> = self
            .routes
            .values()
            .flat_map(|r| [r.send_digest, r.receive_digest])
            .collect();
        if self.routes.len() + pair.routes.len() > MAX_ROUTES
            || pair.routes.iter().any(|(id, route)| {
                self.routes.contains_key(id)
                    || self.routes.values().any(|r| r.pair == route.pair)
                    || !digests.insert(route.send_digest)
                    || !digests.insert(route.receive_digest)
            })
        {
            return Err(
                "pair exceeds route limit or reuses a registered route, pair or credential".into(),
            );
        }
        self.routes.extend(pair.routes.clone());
        Ok(())
    }
    pub fn registry(&self) -> BTreeMap<String, String> {
        self.routes
            .iter()
            .map(|(id, route)| {
                (
                    id.clone(),
                    format!("{}:{}", route.pair, route.direction.as_str()),
                )
            })
            .collect()
    }
}

pub(crate) fn parse_pair(routes: &str) -> Result<(String, Config), String> {
    if routes.len() > MAX_CONFIG_BYTES {
        return Err("pair exceeds size limit".into());
    }
    let routes: [RouteFile; 2] =
        serde_json::from_str(routes).map_err(|_| "expected an array of two complete routes")?;
    let config = Config::from_routes(([127, 0, 0, 1], 0).into(), routes.into())?;
    let pair = config.routes.values().next().unwrap().pair.clone();
    Ok((pair, config))
}

pub fn validate_pair(routes: &str) -> Result<String, String> {
    Ok(parse_pair(routes)?.0)
}
impl Route {
    pub fn authorize(&self, bearer: &str, send: bool) -> bool {
        let Some(token) = decode_token(bearer) else {
            return false;
        };
        let expected = if send {
            &self.send_digest
        } else {
            &self.receive_digest
        };
        let digest: [u8; TOKEN_BYTES] = Sha256::digest(token).into();
        bool::from(digest.ct_eq(expected))
    }
}

pub fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn decode_token(value: &str) -> Option<[u8; TOKEN_BYTES]> {
    if !is_hex(value, TOKEN_BYTES * 2) {
        return None;
    }
    let mut bytes = [0; TOKEN_BYTES];
    hex::decode_to_slice(value, &mut bytes).ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use serde_json::{Value, json};

    use super::*;

    #[track_caller]
    fn check(condition: bool, case: &str) {
        let key = format!("config-{}-{case}", std::panic::Location::caller().line());
        if std::env::var_os("STRAPS_RELAY_LIST_CHECKS").is_some() {
            eprintln!("relay-check {key}");
        }
        let invert = std::env::var("STRAPS_RELAY_INVERT").as_deref() == Ok(&key);
        assert!(condition ^ invert, "check failed: {key}");
    }

    fn digest(byte: u8) -> String {
        hex::encode(Sha256::digest([byte; TOKEN_BYTES]))
    }

    fn fixture() -> Value {
        let pair = "c".repeat(32);
        json!({
            "listen": "127.0.0.1:8080",
            "routes": [
                { "id": "a".repeat(32), "pair": pair, "direction": "editor-to-app",
                  "send_sha256": digest(0xab), "receive_sha256": digest(0xbc) },
                { "id": "b".repeat(32), "pair": pair, "direction": "app-to-editor",
                  "send_sha256": digest(0xcd), "receive_sha256": digest(0xde) }
            ]
        })
    }

    fn parse(value: Value) -> Result<Config, String> {
        Config::parse(&serde_json::to_vec(&value).unwrap())
    }

    #[test]
    fn authorize_decoded_bearer_for_selected_role() {
        let config = parse(fixture()).unwrap();
        let route = &config.routes[&"a".repeat(32)];
        let send = "ab".repeat(32);
        let receive = "bc".repeat(32);
        check(route.authorize(&send, true), "send");
        check(route.authorize(&receive, false), "receive");
        check(!route.authorize(&send, false), "send-as-receive");
        check(!route.authorize(&receive, true), "receive-as-send");
        check(
            !route.authorize(&send.to_ascii_uppercase(), true),
            "uppercase",
        );
        check(!route.authorize(&send[..62], true), "short");
    }

    #[test]
    fn registry_binds_pair_and_direction_independent_of_digests() {
        let original = parse(fixture()).unwrap().registry();
        check(
            original[&"a".repeat(32)] == format!("{}:editor-to-app", "c".repeat(32)),
            "outbound",
        );
        check(
            original[&"b".repeat(32)] == format!("{}:app-to-editor", "c".repeat(32)),
            "inbound",
        );
        let mut rotated = fixture();
        rotated["routes"][0]["send_sha256"] = json!(digest(0xef));
        check(parse(rotated).unwrap().registry() == original, "rotation");
    }

    #[test]
    fn rejects_invalid_configuration() {
        let mut config = fixture();
        config["unknown"] = json!(true);
        check(parse(config).is_err(), "unknown-top-level");
        check(
            parse(json!(["127.0.0.1:8080", fixture()["routes"]])).is_err(),
            "array",
        );
        for (index, (field, value)) in [
            ("unknown", json!(true)),
            ("id", json!("a".repeat(32))),
            ("pair", json!("d".repeat(32))),
            ("direction", json!("editor-to-app")),
            ("direction", json!("invalid")),
            ("send_sha256", json!(digest(0xbc))),
            ("receive_sha256", json!("F".repeat(64))),
        ]
        .into_iter()
        .enumerate()
        {
            let mut config = fixture();
            config["routes"][1][field] = value;
            check(parse(config).is_err(), &format!("{index}-{field}"));
        }
        let mut config = fixture();
        config["listen"] = json!("0.0.0.0:8080");
        check(parse(config).is_err(), "not-loopback");
        let mut config = fixture();
        config["routes"] = json!([]);
        check(parse(config).is_err(), "empty-routes");
    }

    #[test]
    fn caps_config_read_size() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = serde_json::to_vec(&fixture()).unwrap();
        bytes.resize(MAX_CONFIG_BYTES, b' ');
        file.write_all(&bytes).unwrap();
        check(Config::load(file.path()).is_ok(), "size-limit");
        file.write_all(b" ").unwrap();
        check(Config::load(file.path()).is_err(), "oversized");
    }
}

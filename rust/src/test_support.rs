use crate::pairing::{MAX_SLOT_MESSAGE, Reply, SlotTransport, Transport};
use openssl::sha::sha256;
use std::{
    collections::HashMap,
    io::{self, PipeWriter, Write},
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy)]
pub enum Fault {
    DropResponseAfterStore {
        index: u8,
        times: usize,
    },
    DropRequest {
        index: u8,
        times: usize,
    },
    Status {
        index: u8,
        status: u16,
        store: bool,
        times: usize,
    },
    DropRead {
        index: u8,
        times: usize,
    },
    ForeignThenDrop {
        index: u8,
        times: usize,
    },
    ForeignMessage {
        index: u8,
        times: usize,
    },
    ReadStatus {
        index: u8,
        status: u16,
        times: usize,
    },
    Unreachable,
    ExpiresIn(u64),
    NoExpires,
}

#[derive(Default)]
struct Slot {
    digest: [u8; 32],
    messages: [Option<Vec<u8>>; 5],
}

#[derive(Default)]
struct State {
    slots: HashMap<String, Slot>,
    faults: Vec<Fault>,
    puts: Vec<(u8, u16)>,
}

#[derive(Clone, Default)]
pub struct MemoryRelay(Arc<Mutex<State>>);

pub struct MemoryHandle {
    relay: MemoryRelay,
}

impl MemoryRelay {
    pub fn handle(&self) -> MemoryHandle {
        MemoryHandle {
            relay: self.clone(),
        }
    }

    pub fn fault(&self, fault: Fault) {
        self.0.lock().unwrap().faults.push(fault);
    }

    pub fn stored(&self, slot: &str, index: u8) -> Option<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .slots
            .get(slot)
            .and_then(|s| s.messages[index as usize - 1].clone())
    }

    pub fn create(&self, slot: &str) {
        self.0.lock().unwrap().slots.entry(slot.into()).or_default();
    }

    pub fn puts(&self) -> Vec<(u8, u16)> {
        self.0.lock().unwrap().puts.clone()
    }

    fn expires(state: &State) -> Option<u64> {
        if state.faults.iter().any(|f| matches!(f, Fault::NoExpires)) {
            return None;
        }
        state
            .faults
            .iter()
            .find_map(|f| {
                if let Fault::ExpiresIn(s) = f {
                    Some(*s)
                } else {
                    None
                }
            })
            .or(Some(270))
    }

    fn take_fault(state: &mut State, index: u8) -> Option<Fault> {
        let position = state.faults.iter().position(|f| match f {
            Fault::DropResponseAfterStore { index: i, times }
            | Fault::DropRequest { index: i, times }
            | Fault::ForeignMessage { index: i, times }
            | Fault::ForeignThenDrop { index: i, times }
            | Fault::Status {
                index: i, times, ..
            } => *i == index && *times > 0,
            _ => false,
        })?;
        let fault = state.faults[position];
        match &mut state.faults[position] {
            Fault::DropResponseAfterStore { times, .. }
            | Fault::DropRequest { times, .. }
            | Fault::ForeignMessage { times, .. }
            | Fault::ForeignThenDrop { times, .. }
            | Fault::Status { times, .. } => *times -= 1,
            _ => (),
        }
        Some(fault)
    }

    fn store(state: &mut State, slot: &str, index: u8, body: &[u8]) -> u16 {
        if !(1..=5).contains(&index) {
            return 404;
        }
        if body.len() < 32 {
            return if index == 1 { 400 } else { 403 };
        }
        if body.len() == 32 {
            return 400;
        }
        if body.len() - 32 > MAX_SLOT_MESSAGE {
            return 413;
        }
        if index == 1 {
            if state.slots.contains_key(slot) {
                return 409;
            }
            let mut created = Slot {
                digest: [0; 32],
                messages: Default::default(),
            };
            created.digest.copy_from_slice(&body[..32]);
            created.messages[0] = Some(body[32..].to_vec());
            state.slots.insert(slot.into(), created);
            return 201;
        }
        let Some(existing) = state.slots.get_mut(slot) else {
            return 404;
        };
        if sha256(&body[..32]) != existing.digest {
            return 403;
        }
        let message = &body[32..];
        match &existing.messages[index as usize - 1] {
            Some(old) if old == message => 204,
            Some(_) => 409,
            None => {
                existing.messages[index as usize - 1] = Some(message.to_vec());
                201
            }
        }
    }
}

impl SlotTransport for MemoryHandle {
    fn put(&mut self, slot: &str, index: u8, body: &[u8]) -> Result<Reply, Transport> {
        let mut state = self.relay.0.lock().unwrap();
        if state.faults.iter().any(|f| matches!(f, Fault::Unreachable)) {
            return Err(Transport("memory relay unreachable".into()));
        }
        let expires_in = MemoryRelay::expires(&state);
        let fault = MemoryRelay::take_fault(&mut state, index);
        if matches!(fault, Some(Fault::DropRequest { .. })) {
            return Err(Transport("memory relay dropped the request".into()));
        }
        if matches!(
            fault,
            Some(Fault::ForeignMessage { .. } | Fault::ForeignThenDrop { .. })
        ) && body.len() > 32
        {
            let mut foreign = body.to_vec();
            *foreign.last_mut().unwrap() ^= 1;
            MemoryRelay::store(&mut state, slot, index, &foreign);
        }
        if matches!(fault, Some(Fault::ForeignThenDrop { .. })) {
            return Err(Transport("memory relay dropped the request".into()));
        }
        let status = match fault {
            Some(Fault::Status {
                status,
                store: false,
                ..
            }) => status,
            Some(Fault::Status {
                status,
                store: true,
                ..
            }) => {
                MemoryRelay::store(&mut state, slot, index, body);
                status
            }
            _ => MemoryRelay::store(&mut state, slot, index, body),
        };
        state.puts.push((index, status));
        if matches!(fault, Some(Fault::DropResponseAfterStore { .. })) {
            return Err(Transport("memory relay dropped the response".into()));
        }
        Ok(Reply {
            status,
            body: Vec::new(),
            expires_in,
        })
    }

    fn get(&mut self, slot: &str, index: u8) -> Result<Reply, Transport> {
        let mut state = self.relay.0.lock().unwrap();
        if state.faults.iter().any(|f| matches!(f, Fault::Unreachable)) {
            return Err(Transport("memory relay unreachable".into()));
        }
        for fault in state.faults.iter_mut() {
            if let Fault::DropRead { index: i, times } = fault
                && *i == index
                && *times > 0
            {
                *times -= 1;
                return Err(Transport("memory relay dropped the read".into()));
            }
            if let Fault::ReadStatus {
                index: i,
                status,
                times,
            } = fault
                && *i == index
                && *times > 0
            {
                *times -= 1;
                return Ok(Reply {
                    status: *status,
                    body: Vec::new(),
                    expires_in: None,
                });
            }
        }
        let expires_in = MemoryRelay::expires(&state);
        let Some(existing) = state.slots.get(slot).filter(|_| (1..=5).contains(&index)) else {
            return Ok(Reply {
                status: 404,
                body: Vec::new(),
                expires_in: None,
            });
        };
        Ok(
            match existing
                .messages
                .get(index as usize - 1)
                .and_then(|m| m.clone())
            {
                Some(body) => Reply {
                    status: 200,
                    body,
                    expires_in,
                },
                None => Reply {
                    status: 204,
                    body: Vec::new(),
                    expires_in,
                },
            },
        )
    }
}

pub struct Tap {
    pub prefix: &'static str,
    pub forward: Option<PipeWriter>,
    pub alter: fn(String) -> String,
    pub line: String,
    pub log: Arc<Mutex<String>>,
}

impl Tap {
    pub fn new(
        prefix: &'static str,
        forward: Option<PipeWriter>,
        alter: fn(String) -> String,
    ) -> Self {
        Self {
            prefix,
            forward,
            alter,
            line: String::new(),
            log: Arc::default(),
        }
    }
}

impl Write for Tap {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.log.lock().unwrap().push_str(&text);
        for c in text.chars() {
            if c != '\n' {
                self.line.push(c);
                continue;
            }
            if let (Some(number), Some(forward)) =
                (self.line.strip_prefix(self.prefix), self.forward.as_mut())
            {
                writeln!(forward, "{}", (self.alter)(number.into()))?;
            }
            self.line.clear();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub mod vector {
    use crate::{
        document::{
            Channel, Fallible, ProvisionInputs, approval_check, canonical_routes, hex,
            provision_with,
        },
        pairing::*,
    };
    use serde_json::{Value, json};

    pub const ORIGIN: &str = "https://relay.example";
    pub const KEM_D: &str = "6dbbc4375136df3b07f7c70e639e223e177e7fd53b161b3f4d57791794f12624";
    pub const KEM_Z: &str = "f696484048ec21f96cf50a56d0759c448f3779752f0383d37449690694cf7a68";
    pub const KEM_MSG: &str = "20a7b7e10f70496cc38220b944def699bf14d14e55cf4c90a12c1b33fc80ffff";

    pub fn unhex(value: &str) -> Vec<u8> {
        (0..value.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&value[i..i + 2], 16).unwrap())
            .collect()
    }

    fn fixed<const N: usize>(byte: u8) -> [u8; N] {
        [byte; N]
    }

    fn array<const N: usize>(bytes: &[u8]) -> [u8; N] {
        let mut out = [0; N];
        out.copy_from_slice(bytes);
        out
    }

    pub fn inputs() -> ProvisionInputs {
        let filled = |c: char, n: usize| c.to_string().repeat(n);
        ProvisionInputs {
            pair: filled('a', 32),
            forward: Channel {
                route: filled('b', 32),
                token: filled('c', 64),
                key: filled('d', 64),
            },
            backward: Channel {
                route: filled('e', 32),
                token: filled('f', 64),
                key: format!("{}{}", filled('0', 63), "1"),
            },
            receive_forward: format!("{}{}", filled('0', 63), "2"),
            receive_backward: format!("{}{}", filled('0', 63), "3"),
        }
    }

    fn bundle_value(nonce: &[u8; 32], label: &str, app: &Value, routes: &Value) -> Value {
        json!({"v": 1, "r": hex(nonce), "label": label, "app": app, "routes": routes})
    }

    fn flip_last(bytes: &[u8]) -> Vec<u8> {
        let mut out = bytes.to_vec();
        *out.last_mut().unwrap() ^= 1;
        out
    }

    pub fn known_answer() -> Fallible<Value> {
        let secret: [u8; 16] = array(&(0u8..16).collect::<Vec<_>>());
        let kem_seed: [u8; 64] = array(&[unhex(KEM_D), unhex(KEM_Z)].concat());
        let editor_exchange = fixed::<32>(0x11);
        let nonce = fixed::<32>(0x22);
        let app_exchange = fixed::<32>(0x33);
        let kem_randomness: [u8; 32] = array(&unhex(KEM_MSG));
        let ivs = [fixed::<12>(0x44), fixed::<12>(0x55), fixed::<12>(0x66)];
        let label = "Work Laptop";
        let provisioned = provision_with(ORIGIN, inputs())?;
        let derived = derive(&secret, ORIGIN)?;
        let keys = editor_keys(&kem_seed, &editor_exchange, &nonce)?;
        let m1 = build_m1(&derived, &keys)?;
        let first = read_m1(&derived, &m1)?;
        let (m2, shared) = build_m2(&derived, &m1, &first, &app_exchange, Some(&kem_randomness))?;
        let editor_shared = read_m2(&derived, &m1, &m2, &keys)?;
        if editor_shared != shared {
            return Err("editor and app shared secrets differ".into());
        }
        let session = session_keys(&derived, &m1, &m2, &shared)?;
        let app = serde_json::to_value(&provisioned.app)?;
        let routes = serde_json::to_value(&provisioned.routes)?;
        let bundle = bundle_value(&nonce, label, &app, &routes);
        let bundle_json = serde_json::to_vec(&bundle)?;
        let m3 = seal(
            &session.editor,
            &ivs[0],
            &aad(b"m3", &[&m1, &m2]),
            &pad_bundle(&bundle_json)?,
        )?;
        let short_padding = seal(
            &session.editor,
            &[0x31; 12],
            &aad(b"m3", &[&m1, &m2]),
            &pad_bundle(&bundle_json)?[..BUNDLE_PLAINTEXT - 1],
        )?;
        let mut zero_padding = pad_bundle(&bundle_json)?;
        *zero_padding.last_mut().unwrap() = 0;
        let zero_padding = seal(
            &session.editor,
            &[0x32; 12],
            &aad(b"m3", &[&m1, &m2]),
            &zero_padding,
        )?;
        let sealed_m3 = |iv: u8, plaintext: &[u8]| {
            seal(
                &session.editor,
                &[iv; 12],
                &aad(b"m3", &[&m1, &m2]),
                plaintext,
            )
        };
        let mut unknown_member = bundle.clone();
        unknown_member["extra"] = json!(1);
        let unknown_member = sealed_m3(0x33, &pad_bundle(&serde_json::to_vec(&unknown_member)?)?)?;
        let duplicate_member = sealed_m3(
            0x34,
            &pad_bundle(&[b"{\"v\":1,".as_slice(), &bundle_json[1..]].concat())?,
        )?;
        let mut newline_padding = bundle_json.clone();
        newline_padding.resize(BUNDLE_PLAINTEXT, b'\n');
        let newline_padding = sealed_m3(0x35, &newline_padding)?;
        let imported = json!({"v": 1, "status": "imported", "pair": provisioned.app.pair});
        let m4 = seal(
            &session.app,
            &ivs[1],
            &aad(b"m4", &[&m1, &m2, &m3]),
            &serde_json::to_vec(&imported)?,
        )?;
        let sealed_m4 = |iv: u8, plaintext: &[u8]| {
            seal(
                &session.app,
                &[iv; 12],
                &aad(b"m4", &[&m1, &m2, &m3]),
                plaintext,
            )
        };
        let mut status_extra = imported.clone();
        status_extra["extra"] = json!(1);
        let status_extra = sealed_m4(0x41, &serde_json::to_vec(&status_extra)?)?;
        let status_duplicate = sealed_m4(
            0x42,
            &[
                b"{\"v\":1,".as_slice(),
                &serde_json::to_vec(&imported)?[1..],
            ]
            .concat(),
        )?;
        let mut status_version = imported.clone();
        status_version["v"] = json!(2);
        let status_version = sealed_m4(0x43, &serde_json::to_vec(&status_version)?)?;
        let committed = json!({"v": 1, "status": "committed", "pair": provisioned.app.pair});
        let m5 = seal(
            &session.commit,
            &ivs[2],
            &aad(b"m5", &[&m1, &m2, &m3, &m4]),
            &serde_json::to_vec(&committed)?,
        )?;
        let code = encode_code(&secret);

        let mut bad_ek = m1[..KEM_PUBLIC].to_vec();
        bad_ek[0] = 0xff;
        bad_ek[1] |= 0x0f;
        let tagged = |body: Vec<u8>| -> Fallible<Vec<u8>> {
            use openssl::{hash::MessageDigest, pkey::PKey, sign::Signer};
            let key = PKey::hmac(&derived.auth)?;
            let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
            signer.update(b"m1")?;
            signer.update(&derived.origin)?;
            signer.update(&body)?;
            Ok([body, signer.sign_to_vec()?].concat())
        };
        let invalid_ek_m1 = tagged([bad_ek.as_slice(), &m1[KEM_PUBLIC..m1.len() - 32]].concat())?;
        let zero_exchange_m1 = tagged(
            [
                &m1[..KEM_PUBLIC],
                &[0u8; 32],
                &m1[KEM_PUBLIC + 32..m1.len() - 32],
            ]
            .concat(),
        )?;

        let zero_exchange_m2 = {
            use openssl::{hash::MessageDigest, pkey::PKey, sign::Signer};
            let body = [&[0u8; 32][..], &m2[32..m2.len() - 32]].concat();
            let key = PKey::hmac(&derived.auth)?;
            let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
            signer.update(b"m2")?;
            signer.update(&derived.origin)?;
            signer.update(&openssl::sha::sha256(&m1))?;
            signer.update(&body)?;
            [body, signer.sign_to_vec()?].concat()
        };

        let route = |index: usize, field: &str, value: Value| {
            let mut changed = routes.clone();
            changed[index][field] = value;
            changed
        };
        let mut swapped_ids = routes.clone();
        swapped_ids[0]["id"] = routes[1]["id"].clone();
        swapped_ids[1]["id"] = routes[0]["id"].clone();
        let mut swapped_directions = routes.clone();
        swapped_directions[0]["direction"] = routes[1]["direction"].clone();
        swapped_directions[1]["direction"] = routes[0]["direction"].clone();
        let mut other_origin = app.clone();
        other_origin["origin"] = json!("https://other.example");
        let mut editor_role = app.clone();
        editor_role["role"] = json!("editor");
        let mut three_routes = routes.clone();
        let mut extra = routes[0].clone();
        extra["id"] = json!("e".repeat(32));
        three_routes
            .as_array_mut()
            .ok_or("routes are not an array")?
            .push(extra);
        let mut other_pair = routes.clone();
        other_pair[0]["pair"] = json!("d".repeat(32));
        other_pair[1]["pair"] = json!("d".repeat(32));
        let bad_bundles = [
            ("label-empty", bundle_value(&nonce, "", &app, &routes)),
            (
                "label-long",
                bundle_value(&nonce, &"x".repeat(65), &app, &routes),
            ),
            (
                "label-control",
                bundle_value(&nonce, "a\u{7}b", &app, &routes),
            ),
            (
                "label-format",
                bundle_value(&nonce, "a\u{200b}b", &app, &routes),
            ),
            (
                "label-soft-hyphen",
                bundle_value(&nonce, "a\u{ad}b", &app, &routes),
            ),
            (
                "label-tag",
                bundle_value(&nonce, "a\u{e0041}b", &app, &routes),
            ),
            (
                "label-pound-mark",
                bundle_value(&nonce, "a\u{890}b", &app, &routes),
            ),
            (
                "label-hieroglyph-control",
                bundle_value(&nonce, "a\u{13439}b", &app, &routes),
            ),
            (
                "label-arabic-number-sign",
                bundle_value(&nonce, "a\u{600}b", &app, &routes),
            ),
            (
                "label-arabic-letter-mark",
                bundle_value(&nonce, "a\u{61c}b", &app, &routes),
            ),
            (
                "label-arabic-end-of-ayah",
                bundle_value(&nonce, "a\u{6dd}b", &app, &routes),
            ),
            (
                "label-syriac-abbreviation",
                bundle_value(&nonce, "a\u{70f}b", &app, &routes),
            ),
            (
                "label-arabic-disputed-end",
                bundle_value(&nonce, "a\u{8e2}b", &app, &routes),
            ),
            (
                "label-mongolian-vowel-separator",
                bundle_value(&nonce, "a\u{180e}b", &app, &routes),
            ),
            (
                "label-bidi-override",
                bundle_value(&nonce, "a\u{202e}b", &app, &routes),
            ),
            (
                "label-word-joiner",
                bundle_value(&nonce, "a\u{2060}b", &app, &routes),
            ),
            (
                "label-unassigned-2065",
                bundle_value(&nonce, "a\u{2065}b", &app, &routes),
            ),
            (
                "label-byte-order-mark",
                bundle_value(&nonce, "a\u{feff}b", &app, &routes),
            ),
            (
                "label-interlinear-annotation",
                bundle_value(&nonce, "a\u{fff9}b", &app, &routes),
            ),
            (
                "label-kaithi-number-sign",
                bundle_value(&nonce, "a\u{110bd}b", &app, &routes),
            ),
            (
                "label-kaithi-number-sign-above",
                bundle_value(&nonce, "a\u{110cd}b", &app, &routes),
            ),
            (
                "label-shorthand-format",
                bundle_value(&nonce, "a\u{1bca0}b", &app, &routes),
            ),
            (
                "label-musical-symbol-format",
                bundle_value(&nonce, "a\u{1d173}b", &app, &routes),
            ),
            (
                "label-language-tag",
                bundle_value(&nonce, "a\u{e0001}b", &app, &routes),
            ),
            (
                "label-delete",
                bundle_value(&nonce, "a\u{7f}b", &app, &routes),
            ),
            (
                "label-c1-control",
                bundle_value(&nonce, "a\u{85}b", &app, &routes),
            ),
            (
                "label-variation-selector",
                bundle_value(&nonce, "Work Laptop\u{fe0f}", &app, &routes),
            ),
            (
                "label-grapheme-joiner",
                bundle_value(&nonce, "Work Laptop\u{34f}", &app, &routes),
            ),
            (
                "label-hangul-filler",
                bundle_value(&nonce, "Work\u{3164}Laptop", &app, &routes),
            ),
            (
                "label-hangul-choseong-filler",
                bundle_value(&nonce, "Work Laptop\u{115f}", &app, &routes),
            ),
            (
                "label-khmer-inherent-vowel",
                bundle_value(&nonce, "Work Laptop\u{17b4}", &app, &routes),
            ),
            (
                "label-braille-blank",
                bundle_value(&nonce, "Work\u{2800}Laptop", &app, &routes),
            ),
            (
                "label-supplementary-variation-selector",
                bundle_value(&nonce, "Work Laptop\u{e0100}", &app, &routes),
            ),
            (
                "label-leading-space",
                bundle_value(&nonce, " Work Laptop", &app, &routes),
            ),
            (
                "label-trailing-space",
                bundle_value(&nonce, "Work Laptop ", &app, &routes),
            ),
            (
                "label-double-space",
                bundle_value(&nonce, "Work  Laptop", &app, &routes),
            ),
            (
                "label-trailing-no-break-space",
                bundle_value(&nonce, "Work Laptop\u{a0}", &app, &routes),
            ),
            (
                "label-mixed-spaces",
                bundle_value(&nonce, "Work \u{3000}Laptop", &app, &routes),
            ),
            (
                "label-line-separator",
                bundle_value(&nonce, "a\u{2028}b", &app, &routes),
            ),
            (
                "label-paragraph-separator",
                bundle_value(&nonce, "a\u{2029}b", &app, &routes),
            ),
            (
                "route-id-swap",
                bundle_value(&nonce, label, &app, &swapped_ids),
            ),
            (
                "direction-swap",
                bundle_value(&nonce, label, &app, &swapped_directions),
            ),
            (
                "send-route-unbound",
                bundle_value(&nonce, label, &app, &route(1, "id", json!("ab".repeat(16)))),
            ),
            (
                "receive-route-unbound",
                bundle_value(&nonce, label, &app, &route(0, "id", json!("cd".repeat(16)))),
            ),
            (
                "forward-direction",
                bundle_value(
                    &nonce,
                    label,
                    &app,
                    &route(0, "direction", json!("app-to-editor")),
                ),
            ),
            (
                "backward-direction",
                bundle_value(
                    &nonce,
                    label,
                    &app,
                    &route(1, "direction", json!("editor-to-app")),
                ),
            ),
            (
                "digest-mismatch",
                bundle_value(
                    &nonce,
                    label,
                    &app,
                    &route(1, "send_sha256", json!("0".repeat(64))),
                ),
            ),
            (
                "duplicate-digests",
                bundle_value(
                    &nonce,
                    label,
                    &app,
                    &route(0, "send_sha256", routes[1]["send_sha256"].clone()),
                ),
            ),
            (
                "role-editor",
                bundle_value(&nonce, label, &editor_role, &routes),
            ),
            (
                "route-count",
                bundle_value(&nonce, label, &app, &three_routes),
            ),
            (
                "route-pairs-differ",
                bundle_value(
                    &nonce,
                    label,
                    &app,
                    &route(1, "pair", json!("d".repeat(32))),
                ),
            ),
            (
                "route-pair-not-app",
                bundle_value(&nonce, label, &app, &other_pair),
            ),
            (
                "route-id-length",
                bundle_value(&nonce, label, &app, &route(0, "id", json!("a".repeat(31)))),
            ),
            (
                "receive-digest-mismatch",
                bundle_value(
                    &nonce,
                    label,
                    &app,
                    &route(0, "receive_sha256", json!("1".repeat(64))),
                ),
            ),
            (
                "origin-mismatch",
                bundle_value(&nonce, label, &other_origin, &routes),
            ),
            (
                "nonce-mismatch",
                bundle_value(&fixed::<32>(0x23), label, &app, &routes),
            ),
            ("version", {
                let mut changed = bundle.clone();
                changed["v"] = json!(2);
                changed
            }),
        ];

        Ok(json!({
            "origin": ORIGIN,
            "inputs": {
                "secret": hex(&secret),
                "kem_seed": hex(&kem_seed),
                "editor_exchange": hex(&editor_exchange),
                "nonce": hex(&nonce),
                "app_exchange": hex(&app_exchange),
                "kem_randomness": hex(&kem_randomness),
                "m3_iv": hex(&ivs[0]),
                "m4_iv": hex(&ivs[1]),
                "m5_iv": hex(&ivs[2]),
                "label": label,
                "editor": provisioned.editor,
                "app": provisioned.app,
                "routes": provisioned.routes,
            },
            "expected": {
                "code": code,
                "qr": qr_payload(ORIGIN, &code),
                "slot": derived.slot,
                "auth": hex(&derived.auth),
                "write": hex(&derived.write),
                "write_digest": hex(&openssl::sha::sha256(&derived.write)),
                "commitment": hex(&commitment(&nonce)),
                "m1": hex(&m1),
                "m2": hex(&m2),
                "shared": hex(&shared),
                "k_e": hex(&session.editor),
                "k_a": hex(&session.app),
                "k_c": hex(&session.commit),
                "sas": format!("{:06}", phone_number(&session, &nonce, SAS_MODULUS)?),
                "asas": format!("{:06}", machine_number(&session, &nonce, SAS_MODULUS)?),
                "bundle": bundle,
                "m3": hex(&m3),
                "m4": hex(&m4),
                "m5": hex(&m5),
                "routes_json": canonical_routes(&provisioned.routes)?,
                "check": approval_check(&provisioned.routes)?,
            },
            "negative": {
                "m1": [
                    {"name": "m1-tag", "origin": ORIGIN, "m1": hex(&flip_last(&m1))},
                    {"name": "m1-origin", "origin": "https://other.example", "m1": hex(&m1)},
                    {"name": "m1-invalid-ek", "origin": ORIGIN, "m1": hex(&invalid_ek_m1)},
                    {"name": "m1-short", "origin": ORIGIN, "m1": hex(&m1[..m1.len() - 1])},
                ],
                "m1_agreement": [
                    {"name": "m1-low-order-exchange", "m1": hex(&zero_exchange_m1)},
                ],
                "m2": [
                    {"name": "m2-tag", "origin": ORIGIN, "m2": hex(&flip_last(&m2))},
                    {"name": "m2-origin", "origin": "https://other.example", "m2": hex(&m2)},
                    {"name": "m2-low-order-exchange", "origin": ORIGIN, "m2": hex(&zero_exchange_m2)},
                ],
                "m3": [
                    {"name": "m3-tag", "m3": hex(&flip_last(&m3))},
                    {"name": "m3-padding-length", "m3": hex(&short_padding)},
                    {"name": "m3-padding-byte", "m3": hex(&zero_padding)},
                    {"name": "m3-padding-newline", "m3": hex(&newline_padding)},
                    {"name": "m3-unknown-member", "m3": hex(&unknown_member)},
                    {"name": "m3-duplicate-member", "m3": hex(&duplicate_member)},
                ],
                "m4": [
                    {"name": "m4-unknown-member", "m4": hex(&status_extra)},
                    {"name": "m4-duplicate-member", "m4": hex(&status_duplicate)},
                    {"name": "m4-version", "m4": hex(&status_version)},
                ],
                "bundles": bad_bundles.iter().map(|(name, value)| json!({"name": name, "bundle": value})).collect::<Vec<_>>(),
                "codes": [
                    {"name": "code-first-character", "code": format!("8{}", &code[1..])},
                    {"name": "code-u", "code": format!("{}U", &code[..code.len() - 1])},
                    {"name": "code-short", "code": &code[..code.len() - 1]},
                    {"name": "code-long", "code": format!("{code}0")},
                    {"name": "code-symbol", "code": format!("{}*", &code[..code.len() - 1])},
                ],
                "origins": [
                    {"name": "origin-default-port", "origin": "https://relay.example:443"},
                    {"name": "origin-idn", "origin": "https://bücher.example"},
                    {"name": "origin-trailing-slash", "origin": "https://relay.example/"},
                    {"name": "origin-uppercase", "origin": "https://Relay.example"},
                    {"name": "origin-http", "origin": "http://relay.example"},
                ],
                "qr": [
                    {"name": "qr-prefix", "text": format!("STRAPS-PAIR-2 {ORIGIN} {code}")},
                    {"name": "qr-extra-field", "text": format!("{} x", qr_payload(ORIGIN, &code))},
                ],
            },
            "aliases": [
                {"name": "alias-lowercase", "code": code.to_lowercase()},
                {"name": "alias-spaces", "code": code.replace('-', " ")},
                {"name": "alias-ungrouped", "code": code.replace('-', "")},
                {"name": "alias-letters", "code": code.replace('1', "I").replace('0', "O")},
                {"name": "alias-l", "code": code.replace('1', "l")},
            ],
            "label_uniqueness": [
                {"name": "unique-case", "existing": "Work Laptop", "label": "work laptop", "duplicate": true},
                {"name": "unique-fullwidth", "existing": "work", "label": "ｗｏｒｋ", "duplicate": true},
                {"name": "unique-sharp-s", "existing": "STRASSE", "label": "straße", "duplicate": false},
                {"name": "unique-different", "existing": "work", "label": "home", "duplicate": false},
            ],
        }))
    }
}

use crate::document::{
    Fallible, Pairing, Provisioned, Route, crockford, hex, random_bytes, valid_hex, valid_label,
    validate_app_pairing,
};
use foreign_types::ForeignTypeRef;
use openssl::{
    derive::Deriver,
    hash::MessageDigest,
    md::Md,
    memcmp,
    pkey::{Id, KeyType, PKey, PKeyRef, Private, Public},
    pkey_ctx::{HkdfMode, PkeyCtx},
    sha::sha256,
    sign::Signer,
    symm::{Cipher, decrypt_aead, encrypt_aead},
};
use openssl_sys as ffi;
use qrcode::{Color, EcLevel, QrCode};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, Read, Write},
    ptr, thread,
    time::{Duration, Instant},
};

pub const SAS_MODULUS: u64 = 1_000_000;
pub const KEM_PUBLIC: usize = 1184;
pub const KEM_CIPHERTEXT: usize = 1088;
pub const MAX_SLOT_MESSAGE: usize = 4096;
const TAG: usize = 32;
const M1_LEN: usize = KEM_PUBLIC + 32 + 32 + TAG;
const M2_LEN: usize = 32 + KEM_CIPHERTEXT + TAG;
const CODE_PREFIX: &str = "STRAPS-PAIR-1";
const FAILED_ANSWER: &str = "Pairing failed. The code may have been seen by someone else, or the session was disrupted. Do not approve routes for this attempt";

fn hmac(key: &[u8], parts: &[&[u8]]) -> Fallible<Vec<u8>> {
    let key = PKey::hmac(key)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
    for part in parts {
        signer.update(part)?;
    }
    Ok(signer.sign_to_vec()?)
}

fn hkdf(mode: HkdfMode, ikm: &[u8], salt: &[u8], info: &[u8], len: usize) -> Fallible<Vec<u8>> {
    let mut ctx = PkeyCtx::new_id(Id::HKDF)?;
    ctx.derive_init()?;
    ctx.set_hkdf_md(Md::sha256())?;
    ctx.set_hkdf_mode(mode)?;
    ctx.set_hkdf_key(ikm)?;
    if !salt.is_empty() {
        ctx.set_hkdf_salt(salt)?;
    }
    if !info.is_empty() {
        ctx.add_hkdf_info(info)?;
    }
    let mut out = vec![0; len];
    let written = ctx.derive(Some(&mut out))?;
    out.truncate(written);
    if out.len() != len {
        return Err("hkdf output length".into());
    }
    Ok(out)
}

fn expand(prk: &[u8], info: &[&[u8]], len: usize) -> Fallible<Vec<u8>> {
    hkdf(HkdfMode::EXPAND_ONLY, prk, &[], &info.concat(), len)
}

fn array<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(bytes);
    out
}

pub fn encode_code(secret: &[u8; 16]) -> String {
    let mut padded = vec![0];
    padded.extend_from_slice(secret);
    let text = crockford(&padded, 26);
    format!(
        "{}-{}-{}-{}-{}",
        &text[..5],
        &text[5..10],
        &text[10..15],
        &text[15..20],
        &text[20..]
    )
}

pub fn decode_code(text: &str) -> Fallible<[u8; 16]> {
    let mut value: u128 = 0;
    let mut count = 0;
    for c in text.chars().filter(|c| !matches!(c, '-' | ' ')) {
        let digit = match c.to_ascii_uppercase() {
            'I' | 'L' => 1,
            'O' => 0,
            c @ '0'..='9' => c as u32 - '0' as u32,
            c => match b"ABCDEFGHJKMNPQRSTVWXYZ"
                .iter()
                .position(|&b| b as char == c)
            {
                Some(index) => 10 + index as u32,
                None => return Err("pairing code contains an invalid character".into()),
            },
        };
        if count == 0 && digit > 7 {
            return Err("pairing code is not canonical".into());
        }
        count += 1;
        if count > 26 {
            return Err("pairing code must have 26 characters".into());
        }
        value = value << 5 | digit as u128;
    }
    if count != 26 {
        return Err("pairing code must have 26 characters".into());
    }
    Ok(value.to_be_bytes())
}

pub fn qr_payload(origin: &str, code: &str) -> String {
    format!("{CODE_PREFIX} {origin} {code}")
}

pub fn parse_qr_payload(text: &str) -> Fallible<(String, [u8; 16])> {
    let mut parts = text.split(' ');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(CODE_PREFIX), Some(origin), Some(code), None) => {
            crate::document::origin(origin)?;
            Ok((origin.into(), decode_code(code)?))
        }
        _ => Err("not a Straps pairing code".into()),
    }
}

pub fn render_qr(text: &str) -> Fallible<String> {
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::M)
        .map_err(|e| format!("QR encoding failed: {e:?}"))?;
    let width = code.width() as isize;
    let dark = |x: isize, y: isize| {
        x >= 0 && y >= 0 && x < width && y < width && code[(x as usize, y as usize)] == Color::Dark
    };
    let mut out = String::new();
    for y in (-4..width + 4).step_by(2) {
        for x in -4..width + 4 {
            out.push(match (dark(x, y), dark(x, y + 1)) {
                (true, true) => ' ',
                (true, false) => '▄',
                (false, true) => '▀',
                (false, false) => '█',
            });
        }
        out.push('\n');
    }
    Ok(out)
}

pub struct Derived {
    pub secret: [u8; 16],
    pub slot: String,
    pub auth: Vec<u8>,
    pub write: Vec<u8>,
    pub origin: Vec<u8>,
}

pub fn derive(secret: &[u8; 16], origin: &str) -> Fallible<Derived> {
    let derive = |info: &str, len| {
        hkdf(
            HkdfMode::EXTRACT_THEN_EXPAND,
            secret,
            &[],
            info.as_bytes(),
            len,
        )
    };
    let length = u16::try_from(origin.len()).map_err(|_| "origin too long")?;
    let mut bound = length.to_be_bytes().to_vec();
    bound.extend_from_slice(origin.as_bytes());
    Ok(Derived {
        secret: *secret,
        slot: hex(&derive("straps-pair-v1 slot", 16)?),
        auth: derive("straps-pair-v1 auth", 32)?,
        write: derive("straps-pair-v1 write", 32)?,
        origin: bound,
    })
}

fn context(key: &PKeyRef<impl openssl::pkey::HasPublic>) -> Fallible<*mut ffi::EVP_PKEY_CTX> {
    let ctx = unsafe { ffi::EVP_PKEY_CTX_new(key.as_ptr(), ptr::null_mut()) };
    if ctx.is_null() {
        Err("ML-KEM context".into())
    } else {
        Ok(ctx)
    }
}

pub fn kem_encapsulate(ek: &[u8], randomness: Option<&[u8; 32]>) -> Fallible<(Vec<u8>, Vec<u8>)> {
    let key = PKey::public_key_from_raw_bytes_ex(None, KeyType::ML_KEM_768, None, ek)
        .map_err(|_| "invalid ML-KEM encapsulation key")?;
    let ctx = context(&key)?;
    let mut seed = randomness.map(|r| r.to_vec());
    let result: Result<_, &str> = unsafe {
        let params = match seed.as_mut() {
            Some(bytes) => vec![
                ffi::OSSL_PARAM_construct_octet_string(
                    c"ikme".as_ptr(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                ),
                ffi::OSSL_PARAM_construct_end(),
            ],
            None => vec![ffi::OSSL_PARAM_construct_end()],
        };
        let mut ct_len = 0;
        let mut ss_len = 0;
        if ffi::EVP_PKEY_encapsulate_init(ctx, params.as_ptr()) != 1
            || ffi::EVP_PKEY_encapsulate(
                ctx,
                ptr::null_mut(),
                &mut ct_len,
                ptr::null_mut(),
                &mut ss_len,
            ) != 1
        {
            Err("ML-KEM encapsulation setup failed")
        } else {
            let mut ct = vec![0; ct_len];
            let mut ss = vec![0; ss_len];
            if ffi::EVP_PKEY_encapsulate(
                ctx,
                ct.as_mut_ptr(),
                &mut ct_len,
                ss.as_mut_ptr(),
                &mut ss_len,
            ) != 1
            {
                Err("ML-KEM encapsulation failed")
            } else {
                ct.truncate(ct_len);
                ss.truncate(ss_len);
                Ok((ct, ss))
            }
        }
    };
    unsafe { ffi::EVP_PKEY_CTX_free(ctx) };
    let (ct, ss) = result?;
    if ct.len() != KEM_CIPHERTEXT || ss.len() != 32 {
        return Err("unexpected ML-KEM output size".into());
    }
    Ok((ct, ss))
}

pub fn kem_decapsulate(key: &PKeyRef<Private>, ct: &[u8]) -> Fallible<Vec<u8>> {
    let ctx = context(key)?;
    let result: Result<_, &str> = unsafe {
        let mut ss_len = 0;
        if ffi::EVP_PKEY_decapsulate_init(ctx, ptr::null()) != 1
            || ffi::EVP_PKEY_decapsulate(ctx, ptr::null_mut(), &mut ss_len, ct.as_ptr(), ct.len())
                != 1
        {
            Err("ML-KEM decapsulation setup failed")
        } else {
            let mut ss = vec![0; ss_len];
            if ffi::EVP_PKEY_decapsulate(ctx, ss.as_mut_ptr(), &mut ss_len, ct.as_ptr(), ct.len())
                != 1
            {
                Err("ML-KEM decapsulation failed")
            } else {
                ss.truncate(ss_len);
                Ok(ss)
            }
        }
    };
    unsafe { ffi::EVP_PKEY_CTX_free(ctx) };
    let ss = result?;
    if ss.len() != 32 {
        return Err("unexpected ML-KEM secret size".into());
    }
    Ok(ss)
}

fn x25519(private: &PKeyRef<Private>, public: &[u8]) -> Fallible<Vec<u8>> {
    let peer: PKey<Public> = PKey::public_key_from_raw_bytes(public, Id::X25519)?;
    let mut deriver = Deriver::new(private)?;
    deriver.set_peer(&peer)?;
    let shared = deriver.derive_to_vec()?;
    if shared.len() != 32 || shared.iter().all(|&b| b == 0) {
        return Err("invalid X25519 shared secret".into());
    }
    Ok(shared)
}

pub fn commitment(nonce: &[u8; 32]) -> [u8; 32] {
    let mut input = b"straps-pair-v1 commit-nonce".to_vec();
    input.extend_from_slice(nonce);
    sha256(&input)
}

pub struct EditorKeys {
    kem: PKey<Private>,
    exchange: PKey<Private>,
    pub nonce: [u8; 32],
}

pub fn editor_keys(
    kem_seed: &[u8; 64],
    exchange: &[u8; 32],
    nonce: &[u8; 32],
) -> Fallible<EditorKeys> {
    Ok(EditorKeys {
        kem: PKey::private_key_from_seed(None, KeyType::ML_KEM_768, None, kem_seed)?,
        exchange: PKey::private_key_from_raw_bytes(exchange, Id::X25519)?,
        nonce: *nonce,
    })
}

pub fn build_m1(derived: &Derived, keys: &EditorKeys) -> Fallible<Vec<u8>> {
    let mut body = keys.kem.raw_public_key()?;
    body.extend_from_slice(&keys.exchange.raw_public_key()?);
    body.extend_from_slice(&commitment(&keys.nonce));
    let tag = hmac(&derived.auth, &[b"m1", &derived.origin, &body])?;
    body.extend_from_slice(&tag);
    Ok(body)
}

pub struct FirstMessage {
    pub ek: Vec<u8>,
    pub exchange: [u8; 32],
    pub commitment: [u8; 32],
}

fn verify_tag(expected: &[u8], actual: &[u8]) -> Fallible<()> {
    if expected.len() == actual.len() && memcmp::eq(expected, actual) {
        Ok(())
    } else {
        Err("pairing message authentication failed".into())
    }
}

pub fn read_m1(derived: &Derived, m1: &[u8]) -> Fallible<FirstMessage> {
    if m1.len() != M1_LEN {
        return Err("pairing message has the wrong size".into());
    }
    let (body, tag) = m1.split_at(M1_LEN - TAG);
    verify_tag(&hmac(&derived.auth, &[b"m1", &derived.origin, body])?, tag)?;
    let ek = body[..KEM_PUBLIC].to_vec();
    PKey::public_key_from_raw_bytes_ex(None, KeyType::ML_KEM_768, None, &ek)
        .map_err(|_| "invalid ML-KEM encapsulation key")?;
    Ok(FirstMessage {
        ek,
        exchange: array(&body[KEM_PUBLIC..KEM_PUBLIC + 32]),
        commitment: array(&body[KEM_PUBLIC + 32..]),
    })
}

pub fn build_m2(
    derived: &Derived,
    m1: &[u8],
    first: &FirstMessage,
    exchange: &[u8; 32],
    kem_randomness: Option<&[u8; 32]>,
) -> Fallible<(Vec<u8>, Vec<u8>)> {
    let private = PKey::private_key_from_raw_bytes(exchange, Id::X25519)?;
    let mut shared = x25519(&private, &first.exchange)?;
    let (ct, kem_secret) = kem_encapsulate(&first.ek, kem_randomness)?;
    shared.extend_from_slice(&kem_secret);
    let mut body = private.raw_public_key()?;
    body.extend_from_slice(&ct);
    let tag = hmac(&derived.auth, &[b"m2", &derived.origin, &sha256(m1), &body])?;
    body.extend_from_slice(&tag);
    Ok((body, shared))
}

pub fn read_m2(derived: &Derived, m1: &[u8], m2: &[u8], keys: &EditorKeys) -> Fallible<Vec<u8>> {
    if m2.len() != M2_LEN {
        return Err("pairing message has the wrong size".into());
    }
    let (body, tag) = m2.split_at(M2_LEN - TAG);
    verify_tag(
        &hmac(&derived.auth, &[b"m2", &derived.origin, &sha256(m1), body])?,
        tag,
    )?;
    let mut shared = x25519(&keys.exchange, &body[..32])?;
    shared.extend_from_slice(&kem_decapsulate(&keys.kem, &body[32..])?);
    Ok(shared)
}

pub struct SessionKeys {
    prk: Vec<u8>,
    transcript: Vec<u8>,
    pub editor: Vec<u8>,
    pub app: Vec<u8>,
    pub commit: Vec<u8>,
}

pub fn session_keys(
    derived: &Derived,
    m1: &[u8],
    m2: &[u8],
    shared: &[u8],
) -> Fallible<SessionKeys> {
    let prk = hkdf(HkdfMode::EXTRACT_ONLY, shared, &derived.secret, &[], 32)?;
    let mut transcript = derived.origin.clone();
    transcript.extend_from_slice(&sha256(&[m1, m2].concat()));
    Ok(SessionKeys {
        editor: expand(&prk, &[b"straps-pair-v1 editor", &transcript], 32)?,
        app: expand(&prk, &[b"straps-pair-v1 app", &transcript], 32)?,
        commit: expand(&prk, &[b"straps-pair-v1 commit", &transcript], 32)?,
        prk,
        transcript,
    })
}

fn confirmation(keys: &SessionKeys, label: &[u8], nonce: &[u8; 32], modulus: u64) -> Fallible<u64> {
    if modulus == 0 {
        return Err("confirmation modulus must be positive".into());
    }
    let bytes = expand(&keys.prk, &[label, &keys.transcript, nonce], 8)?;
    Ok(u64::from_be_bytes(array(&bytes)) % modulus)
}

pub fn phone_number(keys: &SessionKeys, nonce: &[u8; 32], modulus: u64) -> Fallible<u64> {
    confirmation(keys, b"straps-pair-v1 confirm", nonce, modulus)
}

pub fn machine_number(keys: &SessionKeys, nonce: &[u8; 32], modulus: u64) -> Fallible<u64> {
    confirmation(keys, b"straps-pair-v1 confirm-app", nonce, modulus)
}

pub const BUNDLE_PLAINTEXT: usize = MAX_SLOT_MESSAGE - 28;

pub fn pad_bundle(json: &[u8]) -> Fallible<Vec<u8>> {
    if json.len() > BUNDLE_PLAINTEXT || json.last() == Some(&b' ') {
        return Err("pairing bundle is too large".into());
    }
    let mut padded = json.to_vec();
    padded.resize(BUNDLE_PLAINTEXT, b' ');
    Ok(padded)
}

pub fn unpad_bundle(plaintext: &[u8]) -> Fallible<&[u8]> {
    if plaintext.len() != BUNDLE_PLAINTEXT {
        return Err("pairing bundle has the wrong size".into());
    }
    let end = plaintext
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);
    if plaintext[..end].last() != Some(&b'}') {
        return Err("pairing bundle padding is not spaces".into());
    }
    Ok(&plaintext[..end])
}

pub fn seal(key: &[u8], nonce: &[u8; 12], aad: &[u8], plaintext: &[u8]) -> Fallible<Vec<u8>> {
    let mut tag = [0; 16];
    let ciphertext = encrypt_aead(
        Cipher::aes_256_gcm(),
        key,
        Some(nonce),
        aad,
        plaintext,
        &mut tag,
    )?;
    Ok([nonce.as_slice(), &ciphertext, &tag].concat())
}

pub fn open(key: &[u8], aad: &[u8], sealed: &[u8]) -> Fallible<Vec<u8>> {
    if sealed.len() < 28 || sealed.len() > MAX_SLOT_MESSAGE {
        return Err("pairing message has the wrong size".into());
    }
    let (nonce, rest) = sealed.split_at(12);
    let (ciphertext, tag) = rest.split_at(rest.len() - 16);
    decrypt_aead(
        Cipher::aes_256_gcm(),
        key,
        Some(nonce),
        aad,
        ciphertext,
        tag,
    )
    .map_err(|_| "pairing message decryption failed".into())
}

pub fn aad(label: &[u8], messages: &[&[u8]]) -> Vec<u8> {
    [label, &sha256(&messages.concat())].concat()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub v: u64,
    pub r: String,
    pub label: String,
    pub app: Pairing,
    pub routes: Vec<Route>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub v: u64,
    pub status: String,
    pub pair: String,
}

pub fn validate_bundle(
    bundle: &Bundle,
    code_origin: &str,
    expected_commitment: &[u8; 32],
) -> Fallible<[u8; 32]> {
    if !valid_hex(&bundle.r, 64) {
        return Err("invalid commitment nonce".into());
    }
    let nonce: [u8; 32] = array(&crate::key_from_hex(&bundle.r)?);
    if !memcmp::eq(&commitment(&nonce), expected_commitment) {
        return Err("commitment nonce does not match".into());
    }
    if bundle.v != 1 || !valid_label(&bundle.label) {
        return Err("invalid pairing bundle version or label".into());
    }
    validate_app_pairing(&bundle.app, &bundle.routes, code_origin)?;
    Ok(nonce)
}

#[derive(Debug)]
pub struct Transport(pub String);

impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "relay request failed: {}", self.0)
    }
}

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
    pub expires_in: Option<u64>,
}

pub trait SlotTransport {
    fn put(&mut self, slot: &str, index: u8, body: &[u8]) -> Result<Reply, Transport>;
    fn get(&mut self, slot: &str, index: u8) -> Result<Reply, Transport>;
}

pub struct HttpSlots {
    client: Client,
    origin: String,
}

impl HttpSlots {
    pub fn new(origin: &str) -> Fallible<Self> {
        crate::document::origin(origin)?;
        Ok(Self {
            client: crate::document::http_client(Duration::from_secs(5))?,
            origin: origin.into(),
        })
    }

    fn send(&self, request: reqwest::blocking::RequestBuilder) -> Result<Reply, Transport> {
        let response = request
            .send()
            .map_err(|e| Transport(e.without_url().to_string()))?;
        let status = response.status().as_u16();
        let expires_in = response
            .headers()
            .get("slot-expires-in")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let mut body = Vec::new();
        response
            .take(MAX_SLOT_MESSAGE as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|e| Transport(e.to_string()))?;
        if body.len() > MAX_SLOT_MESSAGE {
            return Err(Transport("oversized slot response".into()));
        }
        Ok(Reply {
            status,
            body,
            expires_in,
        })
    }
}

impl SlotTransport for HttpSlots {
    fn put(&mut self, slot: &str, index: u8, body: &[u8]) -> Result<Reply, Transport> {
        let request = self
            .client
            .put(format!("{}/v1/pairing/{slot}/{index}", self.origin))
            .header("content-type", "application/octet-stream")
            .body(body.to_vec());
        self.send(request)
    }

    fn get(&mut self, slot: &str, index: u8) -> Result<Reply, Transport> {
        self.send(
            self.client
                .get(format!("{}/v1/pairing/{slot}/{index}", self.origin)),
        )
    }
}

#[derive(Clone, Copy)]
pub struct Timing {
    pub lifetime: Duration,
    pub poll: Duration,
    pub retry_pause: Duration,
    pub commit_margin: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            lifetime: Duration::from_secs(270),
            poll: Duration::from_secs(2),
            retry_pause: Duration::from_secs(1),
            commit_margin: Duration::from_secs(20),
        }
    }
}

struct Session<'a> {
    transport: &'a mut dyn SlotTransport,
    timing: Timing,
    slot: String,
    deadline: Instant,
}

enum Outcome {
    Stored,
    Rejected(u16),
    Unknown(String),
}

impl Session<'_> {
    fn limit(&mut self, reply: &Reply) -> Result<(), Transport> {
        if !matches!(reply.status, 200 | 201 | 204) {
            return Ok(());
        }
        let Some(seconds) = reply.expires_in else {
            return Err(Transport(
                "relay reply lacks Slot-Expires-In; check that the proxy passes that header".into(),
            ));
        };
        if let Some(limit) = Instant::now().checked_add(Duration::from_secs(seconds)) {
            self.deadline = self.deadline.min(limit);
        }
        Ok(())
    }

    fn request(&mut self, index: u8, put: Option<&[u8]>) -> Result<Reply, Transport> {
        let mut attempt = 0;
        loop {
            let result = match put {
                Some(body) => self.transport.put(&self.slot, index, body),
                None => self.transport.get(&self.slot, index),
            };
            match result {
                Ok(reply)
                    if matches!(reply.status, 408 | 503) && Instant::now() < self.deadline =>
                {
                    thread::sleep(self.timing.retry_pause);
                }
                Ok(reply) => {
                    self.limit(&reply)?;
                    return Ok(reply);
                }
                Err(error) if attempt >= 2 => return Err(error),
                Err(_) => {
                    attempt += 1;
                    thread::sleep(self.timing.retry_pause);
                }
            }
        }
    }

    fn put(&mut self, index: u8, body: &[u8]) -> Outcome {
        match self.request(index, Some(body)) {
            Ok(reply) if matches!(reply.status, 201 | 204) => Outcome::Stored,
            Ok(reply) => Outcome::Rejected(reply.status),
            Err(error) => Outcome::Unknown(error.to_string()),
        }
    }

    fn wait(&mut self, index: u8) -> Fallible<Vec<u8>> {
        loop {
            let last = Instant::now() >= self.deadline;
            let reply = self.request(index, None).map_err(|e| e.to_string())?;
            match reply.status {
                200 => return Ok(reply.body),
                204 if !last => thread::sleep(self.timing.poll),
                204 | 408 | 503 => return Err("pairing session expired".into()),
                404 => return Err("pairing session expired or unknown code".into()),
                status => {
                    return Err(
                        format!("relay returned {status} for pairing message {index}").into(),
                    );
                }
            }
        }
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

fn read_number(input: &mut dyn BufRead) -> Fallible<u64> {
    let mut line = String::new();
    input.take(64).read_line(&mut line)?;
    let line = line.trim();
    if line.len() != 6 || !line.bytes().all(|b| b.is_ascii_digit()) {
        return Err("expected a 6-digit number".into());
    }
    Ok(line.parse()?)
}

pub struct EditorSecrets {
    pub code: [u8; 16],
    pub kem_seed: [u8; 64],
    pub exchange: [u8; 32],
    pub nonce: [u8; 32],
}

impl EditorSecrets {
    pub fn random() -> Fallible<Self> {
        Ok(Self {
            code: random_bytes()?,
            kem_seed: random_bytes()?,
            exchange: random_bytes()?,
            nonce: random_bytes()?,
        })
    }
}

pub struct EditorRun<'a> {
    pub transport: &'a mut dyn SlotTransport,
    pub origin: &'a str,
    pub label: &'a str,
    pub provisioned: Provisioned,
    pub secrets: EditorSecrets,
    pub timing: Timing,
    pub modulus: u64,
    pub output: &'a mut dyn Write,
    pub input: &'a mut dyn BufRead,
    pub commit: &'a mut dyn FnMut(&Pairing) -> Fallible<()>,
    pub rollback: &'a mut dyn FnMut() -> Fallible<()>,
}

fn digits(value: u64) -> String {
    format!("{value:06}")
}

pub fn editor_session(run: EditorRun) -> Fallible<Pairing> {
    let EditorRun {
        transport,
        origin,
        label,
        provisioned,
        secrets,
        timing,
        modulus,
        output,
        input,
        commit,
        rollback,
    } = run;
    let unsaved = |e: Box<dyn std::error::Error>| -> Box<dyn std::error::Error> {
        format!("{e}. Nothing was saved. Select Cancel pairing on the phone if it shows this pairing, then start again with a new code").into()
    };
    crate::document::origin(origin)?;
    if !valid_label(label) {
        return Err("label must be 1-64 UTF-8 bytes without control, format, line separator or paragraph separator characters, and without leading, trailing or repeated spaces".into());
    }
    let derived = derive(&secrets.code, origin)?;
    let keys = editor_keys(&secrets.kem_seed, &secrets.exchange, &secrets.nonce)?;
    let m1 = build_m1(&derived, &keys)?;
    let mut session = Session {
        transport,
        timing,
        slot: derived.slot.clone(),
        deadline: Instant::now() + timing.lifetime,
    };
    let first = [sha256(&derived.write).as_slice(), &m1].concat();
    let mut told = false;
    let reply = loop {
        let reply = session
            .transport
            .put(&session.slot, 1, &first)
            .map_err(|e| format!("{e}. Nothing was saved; check the relay origin and network, then run pair again"))?;
        if !matches!(reply.status, 408 | 503) || Instant::now() >= session.deadline {
            break reply;
        }
        if !told {
            writeln!(
                output,
                "The relay did not accept the session yet (status {}); retrying for up to {} seconds.",
                reply.status,
                session.remaining().as_secs()
            )?;
            output.flush()?;
            told = true;
        }
        thread::sleep(timing.retry_pause);
    };
    if reply.status == 404 {
        return Err("relay returned 404 when opening the pairing session. Nothing was saved. The relay has pairing disabled, or its proxy does not forward /v1/pairing/; see the relay README section Approve a pair from a phone".into());
    }
    if reply.status == 429 {
        return Err("relay returned 429: all pairing slots are in use. Nothing was saved. Slots expire within 300 seconds; wait, then run pair again".into());
    }
    if reply.status != 201 {
        return Err(format!(
            "relay returned {} when opening the pairing session. Nothing was saved; run pair again",
            reply.status
        )
        .into());
    }
    session.deadline = Instant::now() + timing.lifetime;
    session
        .limit(&reply)
        .map_err(|e| format!("{e}. Nothing was saved; run pair again"))?;
    let code = encode_code(&secrets.code);
    writeln!(output, "{}", render_qr(&qr_payload(origin, &code))?)?;
    writeln!(
        output,
        "Relay: {origin}\nPairing code: {code}\nScan the code with Straps Messages or type it. The code expires in {} seconds.",
        session.remaining().as_secs()
    )?;
    output.flush()?;
    let m2 = session.wait(2).map_err(unsaved)?;
    let shared = read_m2(&derived, &m1, &m2, &keys).map_err(|_| unsaved(FAILED_ANSWER.into()))?;
    let session_keys = session_keys(&derived, &m1, &m2, &shared)?;
    let bundle = Bundle {
        v: 1,
        r: hex(&keys.nonce),
        label: label.into(),
        app: provisioned.app.clone(),
        routes: provisioned.routes.to_vec(),
    };
    let m3 = seal(
        &session_keys.editor,
        &random_bytes()?,
        &aad(b"m3", &[&m1, &m2]),
        &pad_bundle(&serde_json::to_vec(&bundle)?)?,
    )?;
    match session.put(3, &[derived.write.as_slice(), &m3].concat()) {
        Outcome::Stored => (),
        Outcome::Rejected(status) => {
            return Err(unsaved(
                format!("relay returned {status} for pairing message 3").into(),
            ));
        }
        Outcome::Unknown(error) => return Err(unsaved(error.into())),
    }
    let m4 = session.wait(4).map_err(unsaved)?;
    let status: Status = open(&session_keys.app, &aad(b"m4", &[&m1, &m2, &m3]), &m4)
        .and_then(|plain| Ok(serde_json::from_slice(&plain)?))
        .map_err(|_| unsaved(FAILED_ANSWER.into()))?;
    if status
        != (Status {
            v: 1,
            status: "imported".into(),
            pair: provisioned.editor.pair.clone(),
        })
    {
        return Err(unsaved("phone reported a different pairing".into()));
    }
    write!(output, "Type the 6-digit number the phone shows: ")?;
    output.flush()?;
    let typed = read_number(input).map_err(unsaved)?;
    if typed != phone_number(&session_keys, &keys.nonce, modulus)? {
        return Err(
            "the number does not match; nothing was saved. Select Cancel pairing on the phone, then start again with a new code".into(),
        );
    }
    if session.remaining() < timing.commit_margin {
        return Err("too little session time remains to finish; nothing was saved. Select Cancel pairing on the phone, then start again with a new code".into());
    }
    let committed = Status {
        v: 1,
        status: "committed".into(),
        pair: provisioned.editor.pair.clone(),
    };
    let m5 = seal(
        &session_keys.commit,
        &random_bytes()?,
        &aad(b"m5", &[&m1, &m2, &m3, &m4]),
        &serde_json::to_vec(&committed)?,
    )?;
    commit(&provisioned.editor).map_err(|e| {
        format!("saving the pairing failed: {e}. Select Cancel pairing on the phone, delete the state directory with any .state-* file inside it, and pair again with a new code")
    })?;
    let saved = |e: Box<dyn std::error::Error>| -> Box<dyn std::error::Error> {
        format!("{e}. The pairing was saved; if the phone does not show Paired, delete the state directory and pair again").into()
    };
    let stored = match session.put(5, &[derived.write.as_slice(), &m5].concat()) {
        Outcome::Stored => true,
        Outcome::Unknown(_) | Outcome::Rejected(_) => {
            matches!(session.request(5, None), Ok(reply) if reply.status == 200 && reply.body == m5)
        }
    };
    if !stored {
        rollback().map_err(|e| {
            format!("could not confirm that the relay stored the final message, and deleting the saved pairing failed: {e}. Delete the state directory and pair again with a new code")
        })?;
        return Err("could not confirm that the relay stored the final message; nothing was saved and this machine shows no number. Select Cancel pairing on the phone, then start again with a new code".into());
    }
    (|| -> Fallible<()> {
        writeln!(
            output,
            "\nType this number on the phone: {}\nPair {} ({label}) saved. Approve it on the relay only if the phone shows this pair ID. If the phone does not show Paired, delete the state directory and pair again.",
            digits(machine_number(&session_keys, &keys.nonce, modulus)?),
            provisioned.editor.pair
        )?;
        output.flush()?;
        Ok(())
    })()
    .map_err(saved)?;
    Ok(provisioned.editor)
}

pub struct AppSecrets {
    pub exchange: [u8; 32],
    pub kem_randomness: Option<[u8; 32]>,
}

impl AppSecrets {
    pub fn random() -> Fallible<Self> {
        Ok(Self {
            exchange: random_bytes()?,
            kem_randomness: None,
        })
    }
}

pub struct AppRun<'a> {
    pub transport: &'a mut dyn SlotTransport,
    pub origin: &'a str,
    pub code: [u8; 16],
    pub secrets: AppSecrets,
    pub timing: Timing,
    pub modulus: u64,
    pub output: &'a mut dyn Write,
    pub input: &'a mut dyn BufRead,
}

pub struct AppResult {
    pub label: String,
    pub app: Pairing,
    pub routes: Vec<Route>,
}

pub fn app_session(run: AppRun) -> Fallible<AppResult> {
    let AppRun {
        transport,
        origin,
        code,
        secrets,
        timing,
        modulus,
        output,
        input,
    } = run;
    crate::document::origin(origin)?;
    let derived = derive(&code, origin)?;
    let mut session = Session {
        transport,
        timing,
        slot: derived.slot.clone(),
        deadline: Instant::now() + timing.lifetime,
    };
    let m1 = session.wait(1)?;
    let first = read_m1(&derived, &m1)?;
    let (m2, shared) = build_m2(
        &derived,
        &m1,
        &first,
        &secrets.exchange,
        secrets.kem_randomness.as_ref(),
    )?;
    match session.put(2, &[derived.write.as_slice(), &m2].concat()) {
        Outcome::Stored => (),
        Outcome::Rejected(409) => return Err(format!("{FAILED_ANSWER}.").into()),
        Outcome::Rejected(status) => {
            return Err(format!("relay returned {status} for pairing message 2").into());
        }
        Outcome::Unknown(error) => return Err(error.into()),
    }
    let keys = session_keys(&derived, &m1, &m2, &shared)?;
    let m3 = session.wait(3)?;
    let bundle: Bundle = open(&keys.editor, &aad(b"m3", &[&m1, &m2]), &m3)
        .and_then(|plain| Ok(serde_json::from_slice(unpad_bundle(&plain)?)?))
        .map_err(|_| format!("{FAILED_ANSWER}."))?;
    let nonce = validate_bundle(&bundle, origin, &first.commitment)?;
    let imported = Status {
        v: 1,
        status: "imported".into(),
        pair: bundle.app.pair.clone(),
    };
    let m4 = seal(
        &keys.app,
        &random_bytes()?,
        &aad(b"m4", &[&m1, &m2, &m3]),
        &serde_json::to_vec(&imported)?,
    )?;
    let stored = match session.put(4, &[derived.write.as_slice(), &m4].concat()) {
        Outcome::Stored => true,
        Outcome::Rejected(status) => {
            return Err(format!(
                "relay returned {status} for pairing message 4; nothing was saved"
            )
            .into());
        }
        Outcome::Unknown(_) => {
            matches!(session.request(4, None), Ok(reply) if reply.status == 200 && reply.body == m4)
        }
    };
    if !stored {
        return Err(
            "could not confirm that the relay stored the import status; nothing was saved".into(),
        );
    }
    writeln!(
        output,
        "Type this number on the machine: {}",
        digits(phone_number(&keys, &nonce, modulus)?)
    )?;
    output.flush()?;
    let m5 = session.wait(5)?;
    let committed: Status = serde_json::from_slice(&open(
        &keys.commit,
        &aad(b"m5", &[&m1, &m2, &m3, &m4]),
        &m5,
    )?)?;
    if committed
        != (Status {
            v: 1,
            status: "committed".into(),
            pair: bundle.app.pair.clone(),
        })
    {
        return Err("machine reported a different pairing".into());
    }
    write!(output, "Type the 6-digit number the machine shows: ")?;
    output.flush()?;
    if read_number(input)? != machine_number(&keys, &nonce, modulus)? {
        return Err("the number does not match; the pairing was not confirmed".into());
    }
    Ok(AppResult {
        label: bundle.label,
        app: bundle.app,
        routes: bundle.routes,
    })
}

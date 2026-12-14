use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use openssl::symm::{Cipher, encrypt_aead};
use straps_message_client::*;

fn context() -> Context {
    Context {
        pair: "1".repeat(32),
        route: "2".repeat(32),
        mid: "3".repeat(32),
        direction: "editor-to-app".into(),
    }
}

fn seal(header: &[u8], payload: &[u8]) -> String {
    let protected = B64.encode(header);
    let mut tag = [0; 16];
    let iv = [9; 12];
    let ciphertext = encrypt_aead(
        Cipher::aes_256_gcm(),
        &[7; 32],
        Some(&iv),
        protected.as_bytes(),
        payload,
        &mut tag,
    )
    .unwrap();
    format!(
        "{}..{}.{}.{}",
        protected,
        B64.encode(iv),
        B64.encode(ciphertext),
        B64.encode(tag)
    )
}

fn cases() -> Vec<(String, bool)> {
    let key = [7; 32];
    let context = context();
    let payload = Payload {
        text: "hello 🦀\n".into(),
        reply_to: Some("a".repeat(32)),
        from: None,
        thread_id: None,
        seq: None,
        sent_at: None,
    };
    let envelope = encode(&key, &context, &payload).unwrap();
    let parts: Vec<String> = envelope.split('.').map(String::from).collect();
    let header = B64.decode(&parts[0]).unwrap();
    let header_text = String::from_utf8(header.clone()).unwrap();
    let mut checks = vec![];
    let mut check = |name: &str, valid| checks.push((name.to_string(), valid));
    check(
        "roundtrip",
        decode(&key, &context, &envelope).unwrap() == payload,
    );
    check(
        "random_iv",
        encode(&key, &context, &payload).unwrap().split('.').nth(2) != envelope.split('.').nth(2),
    );
    check(
        "wire_shape",
        parts.len() == 5
            && parts[1].is_empty()
            && B64.decode(&parts[2]).unwrap().len() == 12
            && B64.decode(&parts[4]).unwrap().len() == 16,
    );
    let v2_header = header_text.replace("\"v\":1", "\"v\":2");
    let titled = Payload {
        from: Some("é".repeat(4096)),
        ..payload.clone()
    };
    let titled_json = serde_json::to_vec(&titled).unwrap();
    let titled_wire = encode(&key, &context, &titled).unwrap();
    let protected: serde_json::Value =
        serde_json::from_slice(&B64.decode(titled_wire.split('.').next().unwrap()).unwrap())
            .unwrap();
    check(
        "v2_version",
        protected["v"] == 2 && protected.get("from").is_none(),
    );
    check(
        "v2_boundary",
        decode(&key, &context, &titled_wire).unwrap() == titled,
    );
    check(
        "v1_forbids_from",
        decode(&key, &context, &seal(&header, &titled_json)).is_err(),
    );
    let reverse = Context {
        direction: "app-to-editor".into(),
        ..context.clone()
    };
    let reverse_header = v2_header.replace("editor-to-app", "app-to-editor");
    check(
        "v2_decode_direction",
        decode(
            &key,
            &reverse,
            &seal(reverse_header.as_bytes(), &titled_json),
        )
        .is_err(),
    );
    check(
        "v2_encode_direction",
        encode(&key, &reverse, &titled).is_err(),
    );
    for (name, from) in [
        ("empty", String::new()),
        ("nul", "a\0b".into()),
        ("newline", "a\nb".into()),
        ("del", "a\x7fb".into()),
        ("oversize", "é".repeat(4096) + "a"),
    ] {
        let bad = Payload {
            from: Some(from),
            ..payload.clone()
        };
        check(
            &format!("v2_encode_{name}"),
            encode(&key, &context, &bad).is_err(),
        );
        check(
            &format!("v2_decode_{name}"),
            decode(
                &key,
                &context,
                &seal(v2_header.as_bytes(), &serde_json::to_vec(&bad).unwrap()),
            )
            .is_err(),
        );
    }
    for (name, json) in [
        ("missing", r#"{"text":"a"}"#),
        ("null", r#"{"text":"a","from":null}"#),
        ("number", r#"{"text":"a","from":1}"#),
        ("duplicate", r#"{"text":"a","from":"x","from":"y"}"#),
        ("unknown", r#"{"text":"a","from":"x","title":"x"}"#),
    ] {
        check(
            &format!("v2_from_{name}"),
            decode(&key, &context, &seal(v2_header.as_bytes(), json.as_bytes())).is_err(),
        );
    }
    let v3_header = header_text.replace("\"v\":1", "\"v\":3");
    let threaded = Payload {
        thread_id: Some("b".repeat(32)),
        seq: None,
        sent_at: None,
        ..titled.clone()
    };
    let threaded_json = serde_json::to_vec(&threaded).unwrap();
    let wire = encode(&key, &context, &threaded).unwrap();
    let protected: serde_json::Value =
        serde_json::from_slice(&B64.decode(wire.split('.').next().unwrap()).unwrap()).unwrap();
    check("v3_version", protected["v"] == 3);
    check("v3_private_from", protected.get("from").is_none());
    check("v3_private_thread", protected.get("thread_id").is_none());
    check(
        "v3_roundtrip",
        decode(&key, &context, &wire).unwrap() == threaded,
    );
    check(
        "v3_encode_direction",
        encode(&key, &reverse, &threaded).is_err(),
    );
    let reverse_header = v3_header.replace("editor-to-app", "app-to-editor");
    check(
        "v3_decode_direction",
        decode(
            &key,
            &reverse,
            &seal(reverse_header.as_bytes(), &threaded_json),
        )
        .is_err(),
    );
    for (name, version) in [
        ("v1_forbids_thread", &header_text),
        ("v2_forbids_thread", &v2_header),
    ] {
        check(
            name,
            decode(&key, &context, &seal(version.as_bytes(), &threaded_json)).is_err(),
        );
    }
    let rejects_v3 =
        |bytes: &[u8]| decode(&key, &context, &seal(v3_header.as_bytes(), bytes)).is_err();
    check("v3_missing_thread", rejects_v3(&titled_json));
    let untitled = Payload {
        from: None,
        ..threaded.clone()
    };
    check(
        "v3_encode_missing_from",
        encode(&key, &context, &untitled).is_err(),
    );
    check(
        "v3_decode_missing_from",
        rejects_v3(&serde_json::to_vec(&untitled).unwrap()),
    );
    for (name, value) in [
        ("short", "a".repeat(31)),
        ("long", "b".repeat(33)),
        ("upper", "A".repeat(32)),
        ("nonhex", "x".repeat(32)),
    ] {
        let bad = Payload {
            thread_id: Some(value),
            seq: None,
            sent_at: None,
            ..threaded.clone()
        };
        check(
            &format!("v3_encode_{name}"),
            encode(&key, &context, &bad).is_err(),
        );
        check(
            &format!("v3_decode_{name}"),
            rejects_v3(&serde_json::to_vec(&bad).unwrap()),
        );
    }
    for (name, value) in [
        ("null", "null"),
        ("number", "1"),
        (
            "duplicate",
            r#""aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","thread_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb""#,
        ),
    ] {
        let json = format!(r#"{{"text":"x","from":"y","thread_id":{value}}}"#);
        check(&format!("v3_thread_{name}"), rejects_v3(json.as_bytes()));
    }
    let null_thread = br#"{"text":"x","from":"y","thread_id":null}"#;
    check(
        "v2_null_thread",
        decode(&key, &context, &seal(v2_header.as_bytes(), null_thread)).is_err(),
    );
    for (name, fixture) in [
        ("v1_vector", include_str!("fixtures/known-answer.json")),
        ("v2_vector", include_str!("fixtures/known-answer-v2.json")),
        ("v3_vector", include_str!("fixtures/known-answer-v3.json")),
    ] {
        let vector: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let decoded = decode(
            &key_from_hex(vector["key"].as_str().unwrap()).unwrap(),
            &serde_json::from_value(vector["context"].clone()).unwrap(),
            vector["envelope"].as_str().unwrap(),
        )
        .unwrap();
        check(
            name,
            serde_json::to_value(decoded).unwrap() == vector["payload"],
        );
    }
    check("wrong_key", decode(&[8; 32], &context, &envelope).is_err());
    for field in ["pair", "route", "mid", "direction"] {
        let mut trusted = context.clone();
        match field {
            "pair" => trusted.pair = "a".repeat(32),
            "route" => trusted.route = "a".repeat(32),
            "mid" => trusted.mid = "a".repeat(32),
            _ => trusted.direction = "app-to-editor".into(),
        }
        check(
            &format!("context_{field}"),
            decode(&key, &trusted, &envelope).is_err(),
        );
    }
    for (name, input) in [
        (
            "payload_duplicate",
            r#"{"text":"a","text":"b"}"#.to_string(),
        ),
        (
            "reply_duplicate",
            format!(
                r#"{{"text":"a","reply_to":"{}","reply_to":"{}"}}"#,
                "a".repeat(32),
                "b".repeat(32)
            ),
        ),
        ("payload_unknown", r#"{"text":"a","extra":1}"#.into()),
        ("payload_null", r#"{"text":"a","reply_to":null}"#.into()),
        ("payload_missing", "{}".into()),
        ("payload_array", r#"["array"]"#.into()),
        ("payload_type", r#"{"text":1}"#.into()),
        ("reply_invalid", r#"{"text":"a","reply_to":"A"}"#.into()),
        ("payload_trailing", r#"{"text":"a"} {}"#.into()),
        (
            "payload_limit",
            format!("{}{}", r#"{"text":"a"}"#, " ".repeat(MAX_PAYLOAD)),
        ),
        (
            "text_limit",
            serde_json::to_string(&Payload {
                text: "é".repeat(4097),
                reply_to: None,
                from: None,
                thread_id: None,
                seq: None,
                sent_at: None,
            })
            .unwrap(),
        ),
    ] {
        check(
            name,
            decode(&key, &context, &seal(&header, input.as_bytes())).is_err(),
        );
    }
    check(
        "payload_invalid_utf8",
        decode(&key, &context, &seal(&header, &[255])).is_err(),
    );
    for (name, text) in [
        (
            "header_array",
            serde_json::to_string(&vec![
                serde_json::json!("dir"),
                serde_json::json!("A256GCM"),
                serde_json::json!(1),
                serde_json::json!(context.pair),
                serde_json::json!(context.route),
                serde_json::json!(context.mid),
                serde_json::json!(context.direction),
            ])
            .unwrap(),
        ),
        (
            "header_unknown",
            header_text.replacen('{', "{\"extra\":1,", 1),
        ),
        (
            "header_duplicate",
            header_text.replacen('{', "{\"v\":1,", 1),
        ),
        ("header_float", header_text.replace("\"v\":1", "\"v\":1.0")),
        ("header_version", header_text.replace("\"v\":1", "\"v\":4")),
        ("header_null", header_text.replace("\"v\":1", "\"v\":null")),
        (
            "header_algorithm",
            header_text.replace("\"dir\"", "\"none\""),
        ),
        (
            "header_encryption",
            header_text.replace("A256GCM", "A128GCM"),
        ),
        ("header_missing", header_text.replace("\"v\":1,", "")),
        (
            "header_limit",
            format!("{}{}", header_text, " ".repeat(MAX_HEADER)),
        ),
    ] {
        let mut changed = parts.clone();
        changed[0] = B64.encode(text.as_bytes());
        check(name, decode(&key, &context, &changed.join(".")).is_err());
        if !matches!(name, "header_algorithm" | "header_encryption") {
            check(
                &format!("authenticated_{name}"),
                decode(&key, &context, &seal(text.as_bytes(), b"{\"text\":\"ok\"}")).is_err(),
            );
        }
    }
    for i in [0, 2, 3, 4] {
        let mut changed = parts.clone();
        changed[i].push('=');
        check(
            &format!("padding_{i}"),
            decode(&key, &context, &changed.join(".")).is_err(),
        );
        let mut changed = parts.clone();
        let replacement = if changed[i].starts_with('A') {
            "B"
        } else {
            "A"
        };
        changed[i].replace_range(0..1, replacement);
        check(
            &format!("tamper_{i}"),
            decode(&key, &context, &changed.join(".")).is_err(),
        );
    }
    for (name, index, value) in [
        ("nonempty_key", 1, "AA"),
        ("iv_short", 2, "AA"),
        ("tag_short", 4, "AA"),
        ("noncanonical", 4, "AAAAAAAAAAAAAAAAAAAAAB"),
        ("alphabet", 3, "+/"),
    ] {
        let mut changed = parts.clone();
        changed[index] = value.into();
        check(name, decode(&key, &context, &changed.join(".")).is_err());
    }
    check(
        "segments_short",
        decode(&key, &context, &parts[..4].join(".")).is_err(),
    );
    check(
        "segments_extra",
        decode(&key, &context, &(envelope.clone() + ".")).is_err(),
    );
    check(
        "wire_limit",
        decode(&key, &context, &"A".repeat(MAX_WIRE + 1)).is_err(),
    );
    check(
        "encode_text_limit",
        encode(
            &key,
            &context,
            &Payload {
                text: "é".repeat(4097),
                reply_to: None,
                from: None,
                thread_id: None,
                seq: None,
                sent_at: None,
            },
        )
        .is_err(),
    );
    let boundary = Payload {
        text: "é".repeat(4096),
        reply_to: None,
        from: None,
        thread_id: None,
        seq: None,
        sent_at: None,
    };
    check(
        "text_boundary",
        decode(&key, &context, &encode(&key, &context, &boundary).unwrap()).unwrap() == boundary,
    );
    let escapes = Payload {
        text: "\0".repeat(MAX_TEXT),
        reply_to: None,
        from: None,
        thread_id: None,
        seq: None,
        sent_at: None,
    };
    check(
        "conjunctive_limit",
        encode(&key, &context, &escapes).is_err(),
    );
    for (name, value) in [
        ("id_upper", "A".repeat(32)),
        ("id_short", "a".repeat(31)),
        ("id_nonhex", "g".repeat(32)),
    ] {
        let mut bad = context.clone();
        bad.mid = value;
        check(name, encode(&key, &bad, &payload).is_err());
    }
    let mut reverse = context.clone();
    reverse.direction = "app-to-editor".into();
    check(
        "reverse",
        decode(&key, &reverse, &encode(&key, &reverse, &payload).unwrap()).unwrap() == payload,
    );
    reverse.direction = "other".into();
    check(
        "invalid_direction",
        encode(&key, &reverse, &payload).is_err(),
    );
    check("key_hex", key_from_hex(&"07".repeat(32)).unwrap() == key);
    check("key_short", key_from_hex(&"07".repeat(31)).is_err());
    check("key_nonhex", key_from_hex(&"zz".repeat(32)).is_err());
    checks.extend(session_cases());
    checks
}

#[test]
fn contract() {
    let mutation = std::env::var("STRAPS_COUNTERFACTUAL").unwrap_or_default();
    for (name, valid) in cases() {
        assert!(if mutation == name { !valid } else { valid }, "{name}");
    }
}

#[test]
fn counterfactual_assertions() {
    for (name, _) in cases() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "contract"])
            .env("STRAPS_COUNTERFACTUAL", &name)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "counterfactual did not fail: {name}"
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&format!("{name}\n")),
            "wrong failure: {name}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

fn pairing_cases() -> Vec<(String, bool)> {
    use straps_message_client::{
        document::{Route, approval_check, canonical_routes, hex, origin},
        pairing::*,
        test_support::vector::{known_answer, unhex},
    };
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/pairing-known-answer.json")).unwrap();
    let mut checks = vec![];
    let mut check = |name: &str, valid: bool| checks.push((name.to_string(), valid));
    let mut regenerated = known_answer().unwrap();
    regenerated["kat"] = fixture["kat"].clone();
    check("pairing_regenerates", regenerated == fixture);
    let input = |key: &str| unhex(fixture["inputs"][key].as_str().unwrap());
    let expected = |key: &str| fixture["expected"][key].as_str().unwrap().to_string();
    let kat = |key: &str| unhex(fixture["kat"][key].as_str().unwrap());
    let fixed = |bytes: Vec<u8>| -> [u8; 32] { bytes.try_into().unwrap() };
    let value = fixture["origin"].as_str().unwrap();
    let secret: [u8; 16] = input("secret").try_into().unwrap();
    let derived = derive(&secret, value).unwrap();
    check("pairing_code", encode_code(&secret) == expected("code"));
    check(
        "pairing_code_decodes",
        decode_code(&expected("code")).unwrap() == secret,
    );
    check(
        "pairing_qr",
        parse_qr_payload(&expected("qr")).is_ok_and(|(o, s)| o == value && s == secret),
    );
    check("pairing_slot", derived.slot == expected("slot"));
    check("pairing_auth", hex(&derived.auth) == expected("auth"));
    check("pairing_write", hex(&derived.write) == expected("write"));
    let m1 = unhex(&expected("m1"));
    check("pairing_kat_ek", m1[..KEM_PUBLIC] == kat("pk")[..]);
    let first = read_m1(&derived, &m1).unwrap();
    check(
        "pairing_commitment",
        hex(&first.commitment) == expected("commitment"),
    );
    let (m2, shared) = build_m2(
        &derived,
        &m1,
        &first,
        &fixed(input("app_exchange")),
        Some(&fixed(input("kem_randomness"))),
    )
    .unwrap();
    check("pairing_m2", hex(&m2) == expected("m2"));
    check(
        "pairing_kat_ct",
        m2[32..32 + KEM_CIPHERTEXT] == kat("ct")[..],
    );
    check("pairing_kat_ss", shared[32..] == kat("ss")[..]);
    let keys = session_keys(&derived, &m1, &m2, &shared).unwrap();
    check("pairing_k_e", hex(&keys.editor) == expected("k_e"));
    check("pairing_k_a", hex(&keys.app) == expected("k_a"));
    check("pairing_k_c", hex(&keys.commit) == expected("k_c"));
    let m3 = unhex(&expected("m3"));
    let plain = open(&keys.editor, &aad(b"m3", &[&m1, &m2]), &m3).unwrap();
    check("pairing_m3_padded", m3.len() == MAX_SLOT_MESSAGE);
    let timing = Timing::default();
    check(
        "pairing_default_timing",
        timing.lifetime == std::time::Duration::from_secs(270)
            && timing.commit_margin == std::time::Duration::from_secs(20),
    );
    check(
        "pairing_label_inner_spaces",
        straps_message_client::document::valid_label("Work\u{a0}Laptop 2"),
    );
    let oversized = seal(
        &keys.editor,
        &[0x51; 12],
        b"x",
        &vec![b' '; MAX_SLOT_MESSAGE - 27],
    )
    .unwrap();
    check(
        "pairing_open_size_limit",
        oversized.len() == MAX_SLOT_MESSAGE + 1 && open(&keys.editor, b"x", &oversized).is_err(),
    );
    check(
        "pairing_pad_trailing_space",
        pad_bundle(b"{} ").is_err() && pad_bundle(b"{}").is_ok(),
    );
    let plain = unpad_bundle(&plain).unwrap().to_vec();
    let bundle_value: serde_json::Value = serde_json::from_slice(&plain).unwrap();
    check(
        "pairing_bundle",
        bundle_value == fixture["expected"]["bundle"],
    );
    let bundle: Bundle = serde_json::from_slice(&plain).unwrap();
    let nonce = validate_bundle(&bundle, value, &first.commitment);
    check("pairing_bundle_valid", nonce.is_ok());
    let nonce = nonce.unwrap();
    check(
        "pairing_sas",
        format!("{:06}", phone_number(&keys, &nonce, SAS_MODULUS).unwrap()) == expected("sas"),
    );
    check(
        "pairing_asas",
        format!("{:06}", machine_number(&keys, &nonce, SAS_MODULUS).unwrap()) == expected("asas"),
    );
    let imported =
        serde_json::to_vec(&serde_json::json!({"v":1,"status":"imported","pair":bundle.app.pair}))
            .unwrap();
    let m4 = seal(
        &keys.app,
        &input("m4_iv").try_into().unwrap(),
        &aad(b"m4", &[&m1, &m2, &m3]),
        &imported,
    )
    .unwrap();
    check("pairing_m4", hex(&m4) == expected("m4"));
    let m5 = open(
        &keys.commit,
        &aad(b"m5", &[&m1, &m2, &m3, &m4]),
        &unhex(&expected("m5")),
    )
    .unwrap();
    check(
        "pairing_m5",
        serde_json::from_slice::<Status>(&m5)
            .is_ok_and(|s| s.status == "committed" && s.pair == bundle.app.pair && s.v == 1),
    );
    let routes: Vec<Route> = serde_json::from_value(fixture["inputs"]["routes"].clone()).unwrap();
    check(
        "pairing_routes_json",
        canonical_routes(&routes).unwrap() == expected("routes_json"),
    );
    check(
        "pairing_check",
        approval_check(&routes).unwrap() == expected("check"),
    );
    let negative = &fixture["negative"];
    for case in negative["m1"].as_array().unwrap() {
        let derived = derive(&secret, case["origin"].as_str().unwrap()).unwrap();
        check(
            case["name"].as_str().unwrap(),
            read_m1(&derived, &unhex(case["m1"].as_str().unwrap())).is_err(),
        );
    }
    for case in negative["m1_agreement"].as_array().unwrap() {
        let m1 = unhex(case["m1"].as_str().unwrap());
        let first = read_m1(&derived, &m1).unwrap();
        check(
            case["name"].as_str().unwrap(),
            build_m2(&derived, &m1, &first, &fixed(input("app_exchange")), None).is_err(),
        );
    }
    let editor = editor_keys(
        &input("kem_seed").try_into().unwrap(),
        &fixed(input("editor_exchange")),
        &fixed(input("nonce")),
    )
    .unwrap();
    check(
        "pairing_editor_shared",
        read_m2(&derived, &m1, &m2, &editor).is_ok_and(|s| s == shared),
    );
    for case in negative["m2"].as_array().unwrap() {
        let derived = derive(&secret, case["origin"].as_str().unwrap()).unwrap();
        check(
            case["name"].as_str().unwrap(),
            read_m2(&derived, &m1, &unhex(case["m2"].as_str().unwrap()), &editor).is_err(),
        );
    }
    for case in negative["m3"].as_array().unwrap() {
        check(
            case["name"].as_str().unwrap(),
            open(
                &keys.editor,
                &aad(b"m3", &[&m1, &m2]),
                &unhex(case["m3"].as_str().unwrap()),
            )
            .and_then(|plain| {
                serde_json::from_slice::<Bundle>(unpad_bundle(&plain)?).map_err(Into::into)
            })
            .is_err(),
        );
    }
    for case in negative["m4"].as_array().unwrap() {
        let expected = Status {
            v: 1,
            status: "imported".into(),
            pair: fixture["inputs"]["app"]["pair"].as_str().unwrap().into(),
        };
        let accepted = open(
            &keys.app,
            &aad(b"m4", &[&m1, &m2, &m3]),
            &unhex(case["m4"].as_str().unwrap()),
        )
        .ok()
        .and_then(|plain| serde_json::from_slice::<Status>(&plain).ok())
        .is_some_and(|status| status == expected);
        check(case["name"].as_str().unwrap(), !accepted);
    }
    for case in negative["bundles"].as_array().unwrap() {
        let rejected = serde_json::from_value::<Bundle>(case["bundle"].clone()).map_or(true, |b| {
            validate_bundle(&b, value, &first.commitment).is_err()
        });
        check(case["name"].as_str().unwrap(), rejected);
    }
    for case in negative["codes"].as_array().unwrap() {
        check(
            case["name"].as_str().unwrap(),
            decode_code(case["code"].as_str().unwrap()).is_err(),
        );
    }
    for case in negative["origins"].as_array().unwrap() {
        check(
            case["name"].as_str().unwrap(),
            origin(case["origin"].as_str().unwrap()).is_err(),
        );
    }
    for case in negative["qr"].as_array().unwrap() {
        check(
            case["name"].as_str().unwrap(),
            parse_qr_payload(case["text"].as_str().unwrap()).is_err(),
        );
    }
    for case in fixture["aliases"].as_array().unwrap() {
        check(
            case["name"].as_str().unwrap(),
            decode_code(case["code"].as_str().unwrap()).is_ok_and(|s| s == secret),
        );
    }
    checks
}

#[test]
fn pairing_contract() {
    let mutation = std::env::var("STRAPS_COUNTERFACTUAL").unwrap_or_default();
    for (name, valid) in pairing_cases() {
        assert!(if mutation == name { !valid } else { valid }, "{name}");
    }
}

#[test]
fn pairing_counterfactual_assertions() {
    let names: Vec<String> = pairing_cases().into_iter().map(|(name, _)| name).collect();
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "duplicate pairing check names");
    for name in names {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "pairing_contract"])
            .env("STRAPS_COUNTERFACTUAL", &name)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "counterfactual did not fail: {name}"
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&format!("{name}\n")),
            "wrong failure: {name}"
        );
    }
}

fn header(version: u64, direction: &str) -> String {
    format!(
        r#"{{"alg":"dir","enc":"A256GCM","v":{version},"pair":"{}","route":"{}","mid":"{}","direction":"{direction}"}}"#,
        "1".repeat(32),
        "2".repeat(32),
        "3".repeat(32)
    )
}

fn padded(json: &str, size: usize) -> Vec<u8> {
    let mut bytes = json.as_bytes().to_vec();
    bytes.resize(size, b' ');
    bytes
}

fn session_cases() -> Vec<(String, bool)> {
    let key = [7; 32];
    let editor = context();
    let app = Context {
        direction: "app-to-editor".into(),
        ..editor.clone()
    };
    let mut checks = vec![];
    let mut check = |name: &str, valid: bool| checks.push((name.to_string(), valid));
    let thread = "0123456789abcdef0123456789abcdef";
    let message = Payload {
        text: "phone".into(),
        reply_to: Some("a".repeat(32)),
        from: None,
        thread_id: Some(thread.into()),
        seq: Some(1 << 20),
        sent_at: Some((1 << 53) - 1),
    };
    let wire = encode(&key, &app, &message).unwrap();
    let protected: serde_json::Value =
        serde_json::from_slice(&B64.decode(wire.split('.').next().unwrap()).unwrap()).unwrap();
    check("v4_version", protected["v"] == 4);
    check(
        "v4_private_fields",
        ["thread_id", "seq", "sent_at"]
            .iter()
            .all(|f| protected.get(*f).is_none()),
    );
    check(
        "v4_roundtrip",
        decode(&key, &app, &wire).unwrap() == message,
    );
    check(
        "v4_encode_direction",
        encode(&key, &editor, &message).is_err(),
    );
    let v4 = header(4, "app-to-editor");
    let rejects_v4 =
        |json: &str| decode(&key, &app, &seal(v4.as_bytes(), json.as_bytes())).is_err();
    check(
        "v4_decode_direction",
        decode(
            &key,
            &editor,
            &seal(
                header(4, "editor-to-app").as_bytes(),
                &serde_json::to_vec(&message).unwrap(),
            ),
        )
        .is_err(),
    );
    let t = format!(r#""thread_id":"{thread}""#);
    check(
        "v4_accepts_raw",
        !rejects_v4(&format!(r#"{{"text":"x",{t},"seq":1,"sent_at":0}}"#)),
    );
    for (name, body) in [
        (
            "seq_null",
            format!(r#"{{"text":"x",{t},"seq":null,"sent_at":0}}"#),
        ),
        (
            "sent_at_null",
            format!(r#"{{"text":"x",{t},"seq":1,"sent_at":null}}"#),
        ),
        (
            "seq_zero",
            format!(r#"{{"text":"x",{t},"seq":0,"sent_at":0}}"#),
        ),
        (
            "seq_above",
            format!(r#"{{"text":"x",{t},"seq":1048577,"sent_at":0}}"#),
        ),
        (
            "seq_float",
            format!(r#"{{"text":"x",{t},"seq":1.0,"sent_at":0}}"#),
        ),
        (
            "sent_at_float",
            format!(r#"{{"text":"x",{t},"seq":1,"sent_at":0.5}}"#),
        ),
        (
            "sent_at_above",
            format!(r#"{{"text":"x",{t},"seq":1,"sent_at":9007199254740992}}"#),
        ),
        (
            "sent_at_negative_zero",
            format!(r#"{{"text":"x",{t},"seq":1,"sent_at":-0}}"#),
        ),
        (
            "seq_negative",
            format!(r#"{{"text":"x",{t},"seq":-1,"sent_at":0}}"#),
        ),
        ("missing_seq", format!(r#"{{"text":"x",{t},"sent_at":0}}"#)),
        ("missing_sent_at", format!(r#"{{"text":"x",{t},"seq":1}}"#)),
        (
            "seq_without_thread",
            r#"{"text":"x","seq":1,"sent_at":0}"#.to_string(),
        ),
        (
            "with_from",
            format!(r#"{{"text":"x","from":"y",{t},"seq":1,"sent_at":0}}"#),
        ),
        (
            "unknown_member",
            format!(r#"{{"text":"x",{t},"seq":1,"sent_at":0,"extra":1}}"#),
        ),
        (
            "duplicate_seq",
            format!(r#"{{"text":"x",{t},"seq":1,"seq":2,"sent_at":0}}"#),
        ),
        (
            "duplicate_sent_at",
            format!(r#"{{"text":"x",{t},"seq":1,"sent_at":0,"sent_at":1}}"#),
        ),
        ("v3_payload", format!(r#"{{"text":"x","from":"y",{t}}}"#)),
        ("v1_payload", r#"{"text":"x"}"#.to_string()),
        (
            "thread_upper",
            format!(
                r#"{{"text":"x","thread_id":"{}","seq":1,"sent_at":0}}"#,
                "A".repeat(32)
            ),
        ),
    ] {
        check(&format!("v4_rejects_{name}"), rejects_v4(&body));
    }
    for (name, bad) in [
        (
            "seq_only",
            Payload {
                sent_at: None,
                ..message.clone()
            },
        ),
        (
            "sent_at_only",
            Payload {
                seq: None,
                ..message.clone()
            },
        ),
        (
            "with_from",
            Payload {
                from: Some("y".into()),
                ..message.clone()
            },
        ),
        (
            "no_thread",
            Payload {
                thread_id: None,
                ..message.clone()
            },
        ),
        (
            "seq_zero",
            Payload {
                seq: Some(0),
                ..message.clone()
            },
        ),
        (
            "seq_above",
            Payload {
                seq: Some((1 << 20) + 1),
                ..message.clone()
            },
        ),
        (
            "sent_at_above",
            Payload {
                sent_at: Some(1 << 53),
                ..message.clone()
            },
        ),
    ] {
        check(
            &format!("v4_encode_rejects_{name}"),
            encode(&key, &app, &bad).is_err(),
        );
    }
    let stamp = r#","seq":1,"sent_at":0"#;
    for (name, version, base) in [
        ("v1_forbids_seq", 1, r#"{"text":"x""#.to_string()),
        ("v2_forbids_seq", 2, r#"{"text":"x","from":"y""#.to_string()),
        (
            "v3_forbids_seq",
            3,
            format!(r#"{{"text":"x","from":"y",{t}"#),
        ),
    ] {
        let direction = if version == 1 {
            "app-to-editor"
        } else {
            "editor-to-app"
        };
        let context = if version == 1 { &app } else { &editor };
        let opens = |body: String| {
            decode(
                &key,
                context,
                &seal(header(version, direction).as_bytes(), body.as_bytes()),
            )
            .is_ok()
        };
        check(
            name,
            opens(format!("{base}}}")) && !opens(format!("{base}{stamp}}}")),
        );
    }
    let roster = Roster {
        sent_at: 1_800_000_000_000,
        sessions: (0..64)
            .map(|n| RosterSession {
                thread_id: format!("{n:032x}"),
                from: "\"".repeat(256),
            })
            .collect(),
    };
    let wire = encode_roster(&key, &editor, &roster).unwrap();
    let protected: serde_json::Value =
        serde_json::from_slice(&B64.decode(wire.split('.').next().unwrap()).unwrap()).unwrap();
    check(
        "v5_version",
        protected["v"] == 5 && protected.get("sessions").is_none(),
    );
    check(
        "v5_roundtrip_full",
        decode_roster(&key, &editor, &wire).unwrap() == roster,
    );
    let empty = Roster {
        sent_at: 0,
        sessions: vec![],
    };
    let empty_wire = encode_roster(&key, &editor, &empty).unwrap();
    check(
        "v5_fixed_size",
        empty_wire.len() == wire.len()
            && decode_roster(&key, &editor, &empty_wire).unwrap() == empty,
    );
    check(
        "v5_encode_direction",
        encode_roster(&key, &app, &empty).is_err(),
    );
    check("decode_rejects_v5", decode(&key, &editor, &wire).is_err());
    let plain = encode(
        &key,
        &editor,
        &Payload {
            text: "x".into(),
            reply_to: None,
            from: None,
            thread_id: None,
            seq: None,
            sent_at: None,
        },
    )
    .unwrap();
    check(
        "roster_rejects_v1",
        decode_roster(&key, &editor, &plain).is_err(),
    );
    check(
        "roster_rejects_v2",
        decode_roster(
            &key,
            &editor,
            &encode(
                &key,
                &editor,
                &Payload {
                    text: "x".into(),
                    reply_to: None,
                    from: Some("y".into()),
                    thread_id: None,
                    seq: None,
                    sent_at: None,
                },
            )
            .unwrap(),
        )
        .is_err(),
    );
    check(
        "roster_rejects_v3",
        decode_roster(
            &key,
            &editor,
            &encode(
                &key,
                &editor,
                &Payload {
                    text: "x".into(),
                    reply_to: None,
                    from: Some("y".into()),
                    thread_id: Some(thread.into()),
                    seq: None,
                    sent_at: None,
                },
            )
            .unwrap(),
        )
        .is_err(),
    );
    check(
        "roster_rejects_v4",
        decode_roster(&key, &app, &encode(&key, &app, &message).unwrap()).is_err(),
    );
    let v5 = header(5, "editor-to-app");
    let rejects_v5 =
        |bytes: &[u8]| decode_roster(&key, &editor, &seal(v5.as_bytes(), bytes)).is_err();
    let s = |id: &str, from: &str| format!(r#"{{"thread_id":"{id}","from":"{from}"}}"#);
    let roster_json =
        |sessions: &[String]| format!(r#"{{"sent_at":1,"sessions":[{}]}}"#, sessions.join(","));
    check(
        "v5_accepts_raw",
        !rejects_v5(&padded(&roster_json(&[s(thread, "a")]), ROSTER_SIZE)),
    );
    let list_body = padded(&roster_json(&[]), ROSTER_SIZE);
    check(
        "roster_rejects_full_size_v1_to_v4",
        !rejects_v5(&list_body)
            && [1, 2, 3].iter().all(|v| {
                decode_roster(
                    &key,
                    &editor,
                    &seal(header(*v, "editor-to-app").as_bytes(), &list_body),
                )
                .is_err()
            })
            && decode_roster(
                &key,
                &app,
                &seal(header(4, "app-to-editor").as_bytes(), &list_body),
            )
            .is_err(),
    );
    check(
        "v5_app_direction_header",
        decode_roster(
            &key,
            &app,
            &seal(
                header(5, "app-to-editor").as_bytes(),
                &padded(&roster_json(&[]), ROSTER_SIZE),
            ),
        )
        .is_err(),
    );
    let sixty_five: Vec<String> = (0..65).map(|n| s(&format!("{n:032x}"), "a")).collect();
    for (name, body) in [
        ("short_padding", padded(&roster_json(&[]), ROSTER_SIZE - 1)),
        ("long_padding", padded(&roster_json(&[]), ROSTER_SIZE + 1)),
        (
            "newline_padding",
            padded(&(roster_json(&[]) + "\n"), ROSTER_SIZE),
        ),
        (
            "tab_padding",
            padded(&(roster_json(&[]) + "\t"), ROSTER_SIZE),
        ),
        (
            "text",
            padded(r#"{"sent_at":1,"sessions":[],"text":"x"}"#, ROSTER_SIZE),
        ),
        (
            "duplicate_ids",
            padded(&roster_json(&[s(thread, "a"), s(thread, "b")]), ROSTER_SIZE),
        ),
        ("sixty_five", padded(&roster_json(&sixty_five), ROSTER_SIZE)),
        (
            "long_title",
            padded(&roster_json(&[s(thread, &"a".repeat(257))]), ROSTER_SIZE),
        ),
        (
            "empty_title",
            padded(&roster_json(&[s(thread, "")]), ROSTER_SIZE),
        ),
        (
            "control_title",
            padded(&roster_json(&[s(thread, "a\\u0001")]), ROSTER_SIZE),
        ),
        (
            "del_title",
            padded(&roster_json(&[s(thread, "a\u{7f}")]), ROSTER_SIZE),
        ),
        (
            "nonhex_id",
            padded(&roster_json(&[s(&"x".repeat(32), "a")]), ROSTER_SIZE),
        ),
        (
            "upper_id",
            padded(&roster_json(&[s(&"A".repeat(32), "a")]), ROSTER_SIZE),
        ),
        (
            "short_id",
            padded(&roster_json(&[s(&"a".repeat(31), "a")]), ROSTER_SIZE),
        ),
        (
            "session_member",
            padded(
                &format!(
                    r#"{{"sent_at":1,"sessions":[{{"thread_id":"{thread}","from":"a","x":1}}]}}"#
                ),
                ROSTER_SIZE,
            ),
        ),
        (
            "unknown_member",
            padded(r#"{"sent_at":1,"sessions":[],"x":1}"#, ROSTER_SIZE),
        ),
        (
            "sessions_object",
            padded(r#"{"sent_at":1,"sessions":{}}"#, ROSTER_SIZE),
        ),
        ("sent_at_missing", padded(r#"{"sessions":[]}"#, ROSTER_SIZE)),
        (
            "sent_at_null",
            padded(r#"{"sent_at":null,"sessions":[]}"#, ROSTER_SIZE),
        ),
        (
            "sent_at_float",
            padded(r#"{"sent_at":1.5,"sessions":[]}"#, ROSTER_SIZE),
        ),
        (
            "sent_at_above",
            padded(r#"{"sent_at":9007199254740992,"sessions":[]}"#, ROSTER_SIZE),
        ),
        (
            "sent_at_negative_zero",
            padded(r#"{"sent_at":-0,"sessions":[]}"#, ROSTER_SIZE),
        ),
        ("sessions_missing", padded(r#"{"sent_at":1}"#, ROSTER_SIZE)),
        (
            "duplicate_sent_at",
            padded(r#"{"sent_at":1,"sent_at":2,"sessions":[]}"#, ROSTER_SIZE),
        ),
        (
            "duplicate_sessions",
            padded(r#"{"sent_at":1,"sessions":[],"sessions":[]}"#, ROSTER_SIZE),
        ),
        (
            "duplicate_session_member",
            padded(
                &format!(
                    r#"{{"sent_at":1,"sessions":[{{"thread_id":"{thread}","thread_id":"{thread}","from":"a"}}]}}"#
                ),
                ROSTER_SIZE,
            ),
        ),
        (
            "trailing_json",
            padded(&(roster_json(&[]) + &roster_json(&[])), ROSTER_SIZE),
        ),
        (
            "leading_padding",
            [vec![b' '], padded(&roster_json(&[]), ROSTER_SIZE - 1)].concat(),
        ),
    ] {
        check(&format!("v5_rejects_{name}"), rejects_v5(&body));
    }
    for (name, bad) in [
        (
            "duplicate",
            vec![
                RosterSession {
                    thread_id: thread.into(),
                    from: "a".into()
                };
                2
            ],
        ),
        (
            "long_title",
            vec![RosterSession {
                thread_id: thread.into(),
                from: "a".repeat(257),
            }],
        ),
        (
            "empty_title",
            vec![RosterSession {
                thread_id: thread.into(),
                from: String::new(),
            }],
        ),
        (
            "control_title",
            vec![RosterSession {
                thread_id: thread.into(),
                from: "a\nb".into(),
            }],
        ),
        (
            "bad_id",
            vec![RosterSession {
                thread_id: "A".repeat(32),
                from: "a".into(),
            }],
        ),
        (
            "sixty_five",
            (0..65)
                .map(|n| RosterSession {
                    thread_id: format!("{n:032x}"),
                    from: "a".into(),
                })
                .collect(),
        ),
    ] {
        check(
            &format!("v5_encode_rejects_{name}"),
            encode_roster(
                &key,
                &editor,
                &Roster {
                    sent_at: 1,
                    sessions: bad,
                },
            )
            .is_err(),
        );
    }
    check(
        "v5_encode_rejects_sent_at",
        encode_roster(
            &key,
            &editor,
            &Roster {
                sent_at: 1 << 53,
                sessions: vec![],
            },
        )
        .is_err(),
    );
    let vector: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/known-answer-v4.json")).unwrap();
    let decoded = decode(
        &key_from_hex(vector["key"].as_str().unwrap()).unwrap(),
        &serde_json::from_value(vector["context"].clone()).unwrap(),
        vector["envelope"].as_str().unwrap(),
    )
    .unwrap();
    check(
        "v4_vector",
        serde_json::to_value(decoded).unwrap() == vector["payload"],
    );
    let v4_key = vector["key"].clone();
    let vector: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/known-answer-v5.json")).unwrap();
    let decoded = decode_roster(
        &key_from_hex(vector["key"].as_str().unwrap()).unwrap(),
        &serde_json::from_value(vector["context"].clone()).unwrap(),
        vector["envelope"].as_str().unwrap(),
    )
    .unwrap();
    check(
        "v5_vector",
        serde_json::to_value(decoded).unwrap() == vector["roster"],
    );
    let v2: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/known-answer-v2.json")).unwrap();
    check("v4_vector_shares_key", v4_key == v2["key"]);
    check("v5_vector_shares_key", vector["key"] == v2["key"]);
    checks
}

#[test]
fn kotlin_v4() {
    let Some(path) = std::env::var_os("KOTLIN_V4") else {
        println!("kotlin_v4 skipped: KOTLIN_V4 not set");
        return;
    };
    let vector: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let envelope = vector["envelope"].as_str().unwrap();
    let decoded = decode(
        &key_from_hex(vector["key"].as_str().unwrap()).unwrap(),
        &serde_json::from_value(vector["context"].clone()).unwrap(),
        envelope,
    )
    .unwrap();
    let protected: serde_json::Value =
        serde_json::from_slice(&B64.decode(envelope.split('.').next().unwrap()).unwrap()).unwrap();
    let valid = protected["v"] == 4 && serde_json::to_value(decoded).unwrap() == vector["payload"];
    let mutation = std::env::var("STRAPS_COUNTERFACTUAL").unwrap_or_default();
    assert!(
        if mutation == "kotlin_v4" {
            !valid
        } else {
            valid
        },
        "kotlin_v4"
    );
}

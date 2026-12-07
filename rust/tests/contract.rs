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
    let titled = Payload { from: Some("é".repeat(4096)), ..payload.clone() };
    let titled_json = serde_json::to_vec(&titled).unwrap();
    let titled_wire = encode(&key, &context, &titled).unwrap();
    let protected: serde_json::Value = serde_json::from_slice(&B64.decode(titled_wire.split('.').next().unwrap()).unwrap()).unwrap();
    check("v2_version", protected["v"] == 2 && protected.get("from").is_none());
    check("v2_boundary", decode(&key, &context, &titled_wire).unwrap() == titled);
    check("v1_forbids_from", decode(&key, &context, &seal(&header, &titled_json)).is_err());
    let reverse = Context { direction: "app-to-editor".into(), ..context.clone() };
    let reverse_header = v2_header.replace("editor-to-app", "app-to-editor");
    check("v2_decode_direction", decode(&key, &reverse, &seal(reverse_header.as_bytes(), &titled_json)).is_err());
    check("v2_encode_direction", encode(&key, &reverse, &titled).is_err());
    for (name, from) in [("empty", String::new()), ("nul", "a\0b".into()), ("newline", "a\nb".into()), ("del", "a\x7fb".into()), ("oversize", "é".repeat(4096) + "a")] {
        let bad = Payload { from: Some(from), ..payload.clone() };
        check(&format!("v2_encode_{name}"), encode(&key, &context, &bad).is_err());
        check(&format!("v2_decode_{name}"), decode(&key, &context, &seal(v2_header.as_bytes(), &serde_json::to_vec(&bad).unwrap())).is_err());
    }
    for (name, json) in [("missing", r#"{"text":"a"}"#), ("null", r#"{"text":"a","from":null}"#), ("number", r#"{"text":"a","from":1}"#), ("duplicate", r#"{"text":"a","from":"x","from":"y"}"#), ("unknown", r#"{"text":"a","from":"x","title":"x"}"#)] {
        check(&format!("v2_from_{name}"), decode(&key, &context, &seal(v2_header.as_bytes(), json.as_bytes())).is_err());
    }
    for (name, fixture) in [("v1_vector", include_str!("../../fixtures/known-answer.json")), ("v2_vector", include_str!("../../fixtures/known-answer-v2.json"))] {
        let vector: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let decoded = decode(&key_from_hex(vector["key"].as_str().unwrap()).unwrap(), &serde_json::from_value(vector["context"].clone()).unwrap(), vector["envelope"].as_str().unwrap()).unwrap();
        check(name, serde_json::to_value(decoded).unwrap() == vector["payload"]);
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
        ("header_version", header_text.replace("\"v\":1", "\"v\":3")),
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
            },
        )
        .is_err(),
    );
    let boundary = Payload {
        text: "é".repeat(4096),
        reply_to: None,
        from: None,
    };
    check(
        "text_boundary",
        decode(&key, &context, &encode(&key, &context, &boundary).unwrap()).unwrap() == boundary,
    );
    let escapes = Payload {
        text: "\0".repeat(MAX_TEXT),
        reply_to: None,
        from: None,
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

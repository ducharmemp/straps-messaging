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

const THREAD: &str = "0123456789abcdef0123456789abcdef";
const AT: u64 = 1_767_139_200_000;

fn header(version: u64, direction: &str) -> String {
    format!(
        r#"{{"alg":"dir","enc":"A256GCM","v":{version},"pair":"{}","route":"{}","mid":"{}","direction":"{direction}"}}"#,
        "1".repeat(32),
        "2".repeat(32),
        "3".repeat(32)
    )
}

fn padded(json: &str, size: usize, fill: u8) -> Vec<u8> {
    let mut bytes = json.as_bytes().to_vec();
    bytes.resize(size, fill);
    bytes
}

fn record(kind: &str, number: u32, body: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"type": kind, "id": format!("{number:032x}"), "thread": THREAD, "at": AT, "body": body})
}

fn with(
    base: &serde_json::Value,
    path: &[&str],
    value: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut changed = base.clone();
    let (last, parents) = path.split_last().unwrap();
    let mut target = &mut changed;
    for name in parents {
        target = &mut target[*name];
    }
    match value {
        Some(value) => target[*last] = value,
        None => {
            target.as_object_mut().unwrap().remove(*last);
        }
    }
    changed
}

fn escaped_len(json: &str) -> usize {
    serde_json::to_string(json).unwrap().len() - 2
}

fn cases() -> Vec<(String, bool)> {
    use serde_json::json;
    let key = [7; 32];
    let editor = context();
    let app = Context {
        direction: "app-to-editor".into(),
        ..editor.clone()
    };
    let mut checks = vec![];
    let mut check = |name: &str, valid: bool| checks.push((name.to_string(), valid));

    let note =
        json!({"type": "note", "id": "a".repeat(32), "at": AT, "body": {"text": "Hello ☃\n"}});
    let chunk = Chunk {
        seq: 17,
        sent_at: AT,
        stream: "c".repeat(32),
        part: 1,
        total: 1,
        data: serde_json::to_string(&json!([note])).unwrap(),
    };
    let envelope = encode_chunk(&key, &editor, &chunk).unwrap();
    let parts: Vec<String> = envelope.split('.').map(String::from).collect();
    let header_text = String::from_utf8(B64.decode(&parts[0]).unwrap()).unwrap();
    let protected: serde_json::Value = serde_json::from_str(&header_text).unwrap();
    check(
        "chunk_roundtrip",
        decode_chunk(&key, &editor, &envelope).is_ok_and(|decoded| decoded == chunk),
    );
    check(
        "chunk_roundtrip_app",
        encode_chunk(&key, &app, &chunk)
            .and_then(|wire| decode_chunk(&key, &app, &wire))
            .is_ok_and(|decoded| decoded == chunk),
    );
    check(
        "random_iv",
        encode_chunk(&key, &editor, &chunk)
            .unwrap()
            .split('.')
            .nth(2)
            != envelope.split('.').nth(2),
    );
    check(
        "wire_shape",
        parts.len() == 5
            && parts[1].is_empty()
            && B64.decode(&parts[2]).unwrap().len() == 12
            && B64.decode(&parts[4]).unwrap().len() == 16,
    );
    check("header_version", protected["v"] == 6);
    check(
        "header_members",
        protected.as_object().unwrap().len() == 7
            && serde_json::from_str::<serde_json::Value>(&header(6, "editor-to-app")).unwrap()
                == protected,
    );

    let head = header(6, "editor-to-app");
    let stream = "c".repeat(32);
    let chunk_json = |seq: &str,
                      sent_at: &str,
                      stream: &str,
                      part: &str,
                      total: &str,
                      data: &str| {
        format!(
            r#"{{"k":"chunk","seq":{seq},"sent_at":{sent_at},"stream":"{stream}","part":{part},"total":{total},"data":{data}}}"#
        )
    };
    let good = chunk_json("17", "1", &stream, "1", "1", "\"[]\"");
    let accepts =
        |json: &str| decode_chunk(&key, &editor, &seal(head.as_bytes(), json.as_bytes())).is_ok();
    check("chunk_sealed_accepted", accepts(&good));
    for (name, json) in [
        (
            "chunk_unknown_member",
            good.replacen('{', "{\"extra\":1,", 1),
        ),
        ("chunk_wrong_k", good.replace("\"chunk\"", "\"section\"")),
        ("chunk_missing_k", good.replace("\"k\":\"chunk\",", "")),
        (
            "chunk_duplicate_member",
            good.replacen('{', "{\"seq\":17,", 1),
        ),
        (
            "chunk_null_member",
            chunk_json("17", "1", &stream, "1", "1", "null"),
        ),
        ("chunk_missing_data", good.replace(",\"data\":\"[]\"", "")),
        (
            "chunk_seq_zero",
            chunk_json("0", "1", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_seq_above",
            chunk_json("1048577", "1", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_seq_float",
            chunk_json("17.0", "1", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_seq_string",
            chunk_json("\"17\"", "1", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_sent_at_above",
            chunk_json("17", "9007199254740992", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_sent_at_negative",
            chunk_json("17", "-1", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_stream_short",
            chunk_json("17", "1", &"c".repeat(31), "1", "1", "\"[]\""),
        ),
        (
            "chunk_stream_upper",
            chunk_json("17", "1", &"C".repeat(32), "1", "1", "\"[]\""),
        ),
        (
            "chunk_part_zero",
            chunk_json("17", "1", &stream, "0", "1", "\"[]\""),
        ),
        (
            "chunk_part_above_total",
            chunk_json("17", "1", &stream, "3", "2", "\"[]\""),
        ),
        (
            "chunk_total_zero",
            chunk_json("17", "1", &stream, "0", "0", "\"[]\""),
        ),
        (
            "chunk_total_above",
            chunk_json("17", "1", &stream, "1", "17", "\"[]\""),
        ),
        (
            "chunk_data_number",
            chunk_json("17", "1", &stream, "1", "1", "1"),
        ),
        (
            "chunk_data_array",
            chunk_json("17", "1", &stream, "1", "1", "[]"),
        ),
        ("chunk_trailing", format!("{good} {{}}")),
        ("chunk_array", "[]".to_string()),
        (
            "chunk_limit",
            format!("{good}{}", " ".repeat(MAX_PAYLOAD + 1 - good.len())),
        ),
    ] {
        check(name, !accepts(&json));
    }
    for (name, json) in [
        (
            "chunk_seq_max",
            chunk_json("1048576", "1", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_sent_at_max",
            chunk_json("17", "9007199254740991", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_sent_at_zero",
            chunk_json("1", "0", &stream, "1", "1", "\"[]\""),
        ),
        (
            "chunk_total_max",
            chunk_json("17", "1", &stream, "16", "16", "\"[]\""),
        ),
        (
            "chunk_at_limit",
            format!("{good}{}", " ".repeat(MAX_PAYLOAD - good.len())),
        ),
        (
            "chunk_member_order",
            format!(
                r#"{{"data":"[]","total":1,"part":1,"stream":"{stream}","sent_at":1,"seq":17,"k":"chunk"}}"#
            ),
        ),
    ] {
        check(name, accepts(&json));
    }
    check(
        "chunk_invalid_utf8",
        decode_chunk(&key, &editor, &seal(head.as_bytes(), &[255])).is_err(),
    );
    for (name, bad) in [
        (
            "chunk_encode_seq_zero",
            Chunk {
                seq: 0,
                ..chunk.clone()
            },
        ),
        (
            "chunk_encode_seq_above",
            Chunk {
                seq: MAX_SEQ + 1,
                ..chunk.clone()
            },
        ),
        (
            "chunk_encode_sent_at",
            Chunk {
                sent_at: MAX_SENT_AT + 1,
                ..chunk.clone()
            },
        ),
        (
            "chunk_encode_stream",
            Chunk {
                stream: "c".repeat(33),
                ..chunk.clone()
            },
        ),
        (
            "chunk_encode_part",
            Chunk {
                part: 2,
                ..chunk.clone()
            },
        ),
        (
            "chunk_encode_total",
            Chunk {
                part: 17,
                total: 17,
                ..chunk.clone()
            },
        ),
        (
            "chunk_encode_limit",
            Chunk {
                data: "a".repeat(MAX_PAYLOAD),
                ..chunk.clone()
            },
        ),
    ] {
        check(name, encode_chunk(&key, &editor, &bad).is_err());
    }
    let budget = data_budget();
    check(
        "budget_fits",
        encode_chunk(
            &key,
            &editor,
            &Chunk {
                seq: MAX_SEQ,
                sent_at: MAX_SENT_AT,
                part: 16,
                total: 16,
                data: "a".repeat(budget),
                ..chunk.clone()
            },
        )
        .is_ok(),
    );
    check(
        "budget_exact",
        encode_chunk(
            &key,
            &editor,
            &Chunk {
                seq: MAX_SEQ,
                sent_at: MAX_SENT_AT,
                part: 16,
                total: 16,
                data: "a".repeat(budget + 1),
                ..chunk.clone()
            },
        )
        .is_err(),
    );

    let section = Section {
        name: "sessions".into(),
        sent_at: AT,
        body: json!({"items": [], "cut": 0}).as_object().unwrap().clone(),
    };
    let section_wire = encode_section(&key, &editor, &section).unwrap();
    check(
        "section_roundtrip",
        decode_section(&key, &editor, &section_wire).is_ok_and(|decoded| decoded == section),
    );
    check(
        "section_encode_direction",
        encode_section(&key, &app, &section).is_err(),
    );
    let section_json =
        r#"{"k":"section","name":"sessions","sent_at":1,"body":{"items":[],"cut":0}}"#;
    let section_accepts =
        |bytes: &[u8]| decode_section(&key, &editor, &seal(head.as_bytes(), bytes)).is_ok();
    check(
        "section_sealed_accepted",
        section_accepts(&padded(section_json, 1024, b' ')),
    );
    check(
        "section_decode_direction",
        decode_section(
            &key,
            &app,
            &seal(
                header(6, "app-to-editor").as_bytes(),
                &padded(section_json, 1024, b' '),
            ),
        )
        .is_err(),
    );
    check(
        "chunk_from_slot",
        decode_section(&key, &editor, &envelope).is_err(),
    );
    check(
        "chunk_padded_from_slot",
        !section_accepts(&padded(&good, 1024, b' ')),
    );
    check(
        "section_from_queue",
        decode_chunk(&key, &editor, &section_wire).is_err(),
    );
    let sized = |filler: usize| Section {
        body: json!({"filler": "a".repeat(filler)})
            .as_object()
            .unwrap()
            .clone(),
        ..section.clone()
    };
    let plaintext_len = |section: &Section| {
        encode_section(&key, &editor, section)
            .map(|wire| B64.decode(wire.split('.').nth(3).unwrap()).unwrap().len())
            .unwrap_or(0)
    };
    let overhead = section_len(&sized(0)).unwrap();
    for (size, previous) in [
        (1_024, 0),
        (4_096, 1_024),
        (16_384, 4_096),
        (40_960, 16_384),
    ] {
        check(
            &format!("section_size_{size}"),
            plaintext_len(&sized(size - overhead)) == size,
        );
        check(
            &format!("section_size_above_{previous}"),
            plaintext_len(&sized(previous + 1 - overhead.min(previous + 1))) == size,
        );
    }
    check(
        "section_too_large",
        encode_section(&key, &editor, &sized(40_961 - overhead)).is_err(),
    );
    check(
        "section_len",
        section_len(&sized(100)).is_ok_and(|length| length == overhead + 100),
    );
    check(
        "section_size_table",
        [
            (0, 1_024),
            (1_024, 1_024),
            (1_025, 4_096),
            (4_097, 16_384),
            (16_385, 40_960),
            (40_960, 40_960),
        ]
        .into_iter()
        .all(|(length, size)| section_size(length).is_ok_and(|found| found == size))
            && section_size(40_961).is_err(),
    );
    for size in SECTION_SIZES {
        check(
            &format!("section_decode_{size}"),
            section_accepts(&padded(section_json, size, b' ')),
        );
    }
    let named = |name: &str| section_json.replace("\"sessions\"", &format!("\"{name}\""));
    for (name, bytes) in [
        ("section_unpadded", section_json.as_bytes().to_vec()),
        ("section_size_other", padded(section_json, 2_048, b' ')),
        ("section_size_short", padded(section_json, 1_023, b' ')),
        ("section_size_long", padded(section_json, 1_025, b' ')),
        (
            "section_padding_newline",
            padded(section_json, 1_024, b'\n'),
        ),
        ("section_padding_zero", padded(section_json, 1_024, 0)),
        ("section_padding_tab", padded(section_json, 1_024, b'\t')),
        (
            "section_leading_space",
            padded(&format!(" {section_json}"), 1_024, b' '),
        ),
        ("section_all_spaces", padded("", 1_024, b' ')),
        (
            "section_unknown_member",
            padded(&section_json.replacen('{', "{\"extra\":1,", 1), 1_024, b' '),
        ),
        (
            "section_wrong_k",
            padded(
                &section_json.replace("\"section\"", "\"chunk\""),
                1_024,
                b' ',
            ),
        ),
        (
            "section_missing_k",
            padded(&section_json.replace("\"k\":\"section\",", ""), 1_024, b' '),
        ),
        (
            "section_duplicate_member",
            padded(
                &section_json.replacen('{', "{\"sent_at\":1,", 1),
                1_024,
                b' ',
            ),
        ),
        (
            "section_null_body",
            padded(
                &section_json.replace("{\"items\":[],\"cut\":0}", "null"),
                1_024,
                b' ',
            ),
        ),
        (
            "section_body_array",
            padded(
                &section_json.replace("{\"items\":[],\"cut\":0}", "[]"),
                1_024,
                b' ',
            ),
        ),
        (
            "section_missing_body",
            padded(
                &section_json.replace(",\"body\":{\"items\":[],\"cut\":0}", ""),
                1_024,
                b' ',
            ),
        ),
        (
            "section_name_upper",
            padded(&named("Sessions"), 1_024, b' '),
        ),
        ("section_name_empty", padded(&named(""), 1_024, b' ')),
        ("section_name_space", padded(&named("a b"), 1_024, b' ')),
        (
            "section_name_long",
            padded(&named(&"a".repeat(65)), 1_024, b' '),
        ),
        (
            "section_sent_at_above",
            padded(
                &section_json.replace("\"sent_at\":1", "\"sent_at\":9007199254740992"),
                1_024,
                b' ',
            ),
        ),
        (
            "section_sent_at_float",
            padded(
                &section_json.replace("\"sent_at\":1", "\"sent_at\":1.5"),
                1_024,
                b' ',
            ),
        ),
        (
            "section_trailing",
            padded(&format!("{section_json} {{}}"), 1_024, b' '),
        ),
    ] {
        check(name, !section_accepts(&bytes));
    }
    for (name, json) in [
        ("section_name_extension", named("org.example_x-1")),
        ("section_name_max", named(&"a".repeat(64))),
        (
            "section_sent_at_max",
            section_json.replace("\"sent_at\":1", "\"sent_at\":9007199254740991"),
        ),
    ] {
        check(name, section_accepts(&padded(&json, 1_024, b' ')));
    }
    let later = section_json.replace("\"cut\":0", "\"cut\":0,\"later\":{\"x\":[1,null]}");
    check(
        "section_unknown_body_member_kept",
        decode_section(
            &key,
            &editor,
            &seal(head.as_bytes(), &padded(&later, 1_024, b' ')),
        )
        .is_ok_and(|decoded| decoded.body["later"] == json!({"x": [1, null]})),
    );
    for (name, fixture) in [
        (
            "section_encode_name",
            Section {
                name: "A".into(),
                ..section.clone()
            },
        ),
        (
            "section_encode_sent_at",
            Section {
                sent_at: MAX_SENT_AT + 1,
                ..section.clone()
            },
        ),
    ] {
        check(name, encode_section(&key, &editor, &fixture).is_err());
    }

    let vector: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/known-answer-v6.json")).unwrap();
    let vector_chunk = decode_chunk(
        &key_from_hex(vector["key"].as_str().unwrap()).unwrap(),
        &serde_json::from_value(vector["context"].clone()).unwrap(),
        vector["envelope"].as_str().unwrap(),
    );
    check(
        "v6_vector",
        vector_chunk
            .as_ref()
            .is_ok_and(|decoded| serde_json::to_value(decoded).unwrap() == vector["chunk"]),
    );
    let vector_data = vector["chunk"]["data"].as_str().unwrap();
    let vector_array: Vec<serde_json::Value> = serde_json::from_str(vector_data).unwrap();
    check(
        "v6_vector_records",
        vector_array.len() > 1 && records(vector_data).is_ok_and(|list| list == vector_array),
    );
    let section_vector: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/known-answer-v6-section.json")).unwrap();
    check(
        "v6_section_vector",
        decode_section(
            &key_from_hex(section_vector["key"].as_str().unwrap()).unwrap(),
            &serde_json::from_value(section_vector["context"].clone()).unwrap(),
            section_vector["envelope"].as_str().unwrap(),
        )
        .is_ok_and(|decoded| serde_json::to_value(decoded).unwrap() == section_vector["section"]),
    );

    let message = record(
        "session.message",
        1,
        json!({"role": "assistant", "text": "Done."}),
    );
    check("record_valid", valid_record(&message));
    for (name, value) in [
        ("record_array", json!([1])),
        ("record_string", json!("record")),
        ("record_missing_type", with(&message, &["type"], None)),
        ("record_missing_id", with(&message, &["id"], None)),
        ("record_missing_at", with(&message, &["at"], None)),
        ("record_missing_body", with(&message, &["body"], None)),
        (
            "record_type_upper",
            with(&message, &["type"], Some(json!("Session.message"))),
        ),
        (
            "record_type_empty",
            with(&message, &["type"], Some(json!(""))),
        ),
        (
            "record_type_space",
            with(&message, &["type"], Some(json!("a b"))),
        ),
        (
            "record_type_long",
            with(&message, &["type"], Some(json!("a".repeat(65)))),
        ),
        (
            "record_type_number",
            with(&message, &["type"], Some(json!(1))),
        ),
        (
            "record_id_short",
            with(&message, &["id"], Some(json!("a".repeat(31)))),
        ),
        (
            "record_id_upper",
            with(&message, &["id"], Some(json!("A".repeat(32)))),
        ),
        ("record_id_number", with(&message, &["id"], Some(json!(1)))),
        (
            "record_at_negative",
            with(&message, &["at"], Some(json!(-1))),
        ),
        ("record_at_float", with(&message, &["at"], Some(json!(1.5)))),
        (
            "record_at_string",
            with(&message, &["at"], Some(json!("1"))),
        ),
        (
            "record_at_above",
            with(&message, &["at"], Some(json!(MAX_SENT_AT + 1))),
        ),
        (
            "record_body_array",
            with(&message, &["body"], Some(json!([]))),
        ),
        (
            "record_body_null",
            with(&message, &["body"], Some(json!(null))),
        ),
        ("record_thread_required", with(&message, &["thread"], None)),
        (
            "record_thread_null",
            with(&message, &["thread"], Some(json!(null))),
        ),
        (
            "record_thread_short",
            with(&message, &["thread"], Some(json!("a".repeat(31)))),
        ),
        (
            "record_optional_thread_invalid",
            with(&note, &["thread"], Some(json!("x"))),
        ),
    ] {
        check(name, !valid_record(&value));
    }
    let unknown_type = with(
        &with(&message, &["type"], Some(json!("future.kind_x-1"))),
        &["body"],
        Some(json!({"x": 1})),
    );
    let unknown_member = with(&message, &["later"], Some(json!({"y": [2]})));
    for (name, value) in [
        (
            "record_type_max",
            with(&message, &["type"], Some(json!("a".repeat(64)))),
        ),
        (
            "record_at_max",
            with(&message, &["at"], Some(json!(MAX_SENT_AT))),
        ),
        ("record_at_zero", with(&message, &["at"], Some(json!(0)))),
        ("record_thread_optional", note.clone()),
        (
            "record_optional_thread_valid",
            with(&note, &["thread"], Some(json!(THREAD))),
        ),
        ("record_unknown_type", unknown_type.clone()),
        ("record_unknown_member", unknown_member.clone()),
        (
            "record_unknown_body_member",
            with(&message, &["body", "later"], Some(json!(1))),
        ),
        (
            "record_session_unknown_type",
            with(&message, &["type"], Some(json!("session.future"))),
        ),
    ] {
        check(name, valid_record(&value));
    }
    check(
        "session_unknown_type_needs_thread",
        !valid_record(&with(
            &with(&message, &["type"], Some(json!("session.future"))),
            &["thread"],
            None,
        )),
    );
    let kept = records(&serde_json::to_string(&json!([unknown_type, unknown_member])).unwrap());
    check(
        "records_keep_unknown",
        kept.is_ok_and(|list| list == vec![unknown_type.clone(), unknown_member.clone()]),
    );

    let repeated = records(&format!(
        r#"[{{"type":"note","id":"{}","at":1,"body":{{"text":"first","text":"last"}}}}]"#,
        "a".repeat(32)
    ));
    check(
        "record_body_duplicate_member_last",
        repeated.is_ok_and(|list| list.len() == 1 && list[0]["body"] == json!({"text": "last"})),
    );
    check(
        "section_body_duplicate_member_last",
        decode_section(
            &key,
            &editor,
            &seal(
                head.as_bytes(),
                &padded(
                    &section_json.replace("\"cut\":0", "\"cut\":1,\"cut\":0"),
                    1_024,
                    b' ',
                ),
            ),
        )
        .is_ok_and(|section| section.body == *json!({"items": [], "cut": 0}).as_object().unwrap()),
    );

    let request = "d".repeat(32);
    let prompt = record(
        "session.prompt",
        2,
        json!({"request": request, "kind": "permission", "text": "Run?", "choices": ["Yes", "No"], "free": false}),
    );
    let closed = record(
        "session.closed",
        3,
        json!({"request": request, "text": "Allowed"}),
    );
    let answer = record("session.answer", 4, json!({"request": request, "index": 1}));
    let answer_text = record(
        "session.answer",
        5,
        json!({"request": request, "text": "é".repeat(MAX_TEXT / 2)}),
    );
    for (name, value) in [
        ("prompt_valid", prompt.clone()),
        (
            "prompt_question",
            with(&prompt, &["body", "kind"], Some(json!("question"))),
        ),
        (
            "prompt_free_without_choices",
            with(
                &with(&prompt, &["body", "choices"], Some(json!([]))),
                &["body", "free"],
                Some(json!(true)),
            ),
        ),
        (
            "prompt_free_with_choices",
            with(&prompt, &["body", "free"], Some(json!(true))),
        ),
        (
            "prompt_text_no_break_space",
            with(&prompt, &["body", "text"], Some(json!("\u{a0}"))),
        ),
        (
            "prompt_text_form_feed",
            with(&prompt, &["body", "text"], Some(json!(" \u{c}\n"))),
        ),
        ("closed_valid", closed.clone()),
        (
            "closed_empty_text",
            with(&closed, &["body", "text"], Some(json!(""))),
        ),
        ("answer_index", answer.clone()),
        (
            "answer_index_max",
            with(&answer, &["body", "index"], Some(json!(MAX_INDEX))),
        ),
        ("answer_text", answer_text.clone()),
    ] {
        check(name, valid_record(&value));
    }
    for (name, value) in [
        (
            "prompt_no_choices_not_free",
            with(&prompt, &["body", "choices"], Some(json!([]))),
        ),
        (
            "prompt_unknown_body_member",
            with(&prompt, &["body", "later"], Some(json!(1))),
        ),
        (
            "prompt_unknown_record_member",
            with(&prompt, &["later"], Some(json!(1))),
        ),
        (
            "prompt_kind",
            with(&prompt, &["body", "kind"], Some(json!("other"))),
        ),
        (
            "prompt_blank_text",
            with(&prompt, &["body", "text"], Some(json!(" \n"))),
        ),
        (
            "prompt_text_four_blank_characters",
            with(&prompt, &["body", "text"], Some(json!(" \t\n\r"))),
        ),
        (
            "prompt_empty_text",
            with(&prompt, &["body", "text"], Some(json!(""))),
        ),
        (
            "prompt_text_number",
            with(&prompt, &["body", "text"], Some(json!(1))),
        ),
        (
            "prompt_choice_number",
            with(&prompt, &["body", "choices"], Some(json!(["Yes", 1]))),
        ),
        (
            "prompt_choices_string",
            with(&prompt, &["body", "choices"], Some(json!("Yes"))),
        ),
        (
            "prompt_request_short",
            with(&prompt, &["body", "request"], Some(json!("d".repeat(31)))),
        ),
        (
            "prompt_missing_request",
            with(&prompt, &["body", "request"], None),
        ),
        (
            "prompt_missing_kind",
            with(&prompt, &["body", "kind"], None),
        ),
        (
            "prompt_missing_text",
            with(&prompt, &["body", "text"], None),
        ),
        (
            "prompt_missing_choices",
            with(&prompt, &["body", "choices"], None),
        ),
        (
            "prompt_missing_free",
            with(&prompt, &["body", "free"], None),
        ),
        (
            "prompt_free_string",
            with(&prompt, &["body", "free"], Some(json!("true"))),
        ),
        ("prompt_missing_thread", with(&prompt, &["thread"], None)),
        (
            "closed_unknown_body_member",
            with(&closed, &["body", "later"], Some(json!(1))),
        ),
        (
            "closed_unknown_record_member",
            with(&closed, &["later"], Some(json!(1))),
        ),
        (
            "closed_missing_text",
            with(&closed, &["body", "text"], None),
        ),
        (
            "closed_missing_request",
            with(&closed, &["body", "request"], None),
        ),
        (
            "closed_text_number",
            with(&closed, &["body", "text"], Some(json!(1))),
        ),
        (
            "closed_request_upper",
            with(&closed, &["body", "request"], Some(json!("D".repeat(32)))),
        ),
        (
            "answer_both",
            with(&answer, &["body", "text"], Some(json!("x"))),
        ),
        ("answer_neither", with(&answer, &["body", "index"], None)),
        (
            "answer_index_zero",
            with(&answer, &["body", "index"], Some(json!(0))),
        ),
        (
            "answer_index_negative",
            with(&answer, &["body", "index"], Some(json!(-1))),
        ),
        (
            "answer_index_above",
            with(&answer, &["body", "index"], Some(json!(MAX_INDEX + 1))),
        ),
        (
            "answer_index_two_to_63",
            with(
                &answer,
                &["body", "index"],
                Some(json!(9_223_372_036_854_775_808u64)),
            ),
        ),
        (
            "answer_index_float",
            with(&answer, &["body", "index"], Some(json!(1.5))),
        ),
        (
            "answer_index_string",
            with(&answer, &["body", "index"], Some(json!("1"))),
        ),
        (
            "answer_text_number",
            with(&answer_text, &["body", "text"], Some(json!(1))),
        ),
        (
            "answer_text_above",
            with(
                &answer_text,
                &["body", "text"],
                Some(json!("a".repeat(MAX_TEXT + 1))),
            ),
        ),
        (
            "answer_unknown_body_member",
            with(&answer, &["body", "later"], Some(json!(1))),
        ),
        (
            "answer_unknown_record_member",
            with(&answer, &["later"], Some(json!(1))),
        ),
        (
            "answer_missing_request",
            with(&answer, &["body", "request"], None),
        ),
        (
            "answer_request_short",
            with(&answer, &["body", "request"], Some(json!("d"))),
        ),
        ("answer_missing_thread", with(&answer, &["thread"], None)),
    ] {
        check(name, !valid_record(&value));
    }
    let malformed_answer = with(&answer, &["body", "later"], Some(json!(1)));
    check(
        "records_drop_strict",
        records(&serde_json::to_string(&json!([message, malformed_answer, closed])).unwrap())
            .is_ok_and(|list| list == vec![message.clone(), closed.clone()]),
    );
    check(
        "records_drop_malformed",
        records(
            &serde_json::to_string(&json!([1, message, {"type": "note"}, note, null])).unwrap(),
        )
        .is_ok_and(|list| list == vec![message.clone(), note.clone()]),
    );
    check(
        "records_empty",
        records("[]").is_ok_and(|list| list.is_empty()),
    );
    for (name, data) in [
        ("records_object", "{}".to_string()),
        ("records_invalid_json", "[".to_string()),
        ("records_trailing", "[] []".to_string()),
        (
            "records_stream_limit",
            format!("[{}]", " ".repeat(MAX_STREAM - 1)),
        ),
    ] {
        check(name, records(&data).is_err());
    }
    check(
        "records_at_stream_limit",
        records(&format!("[{}]", " ".repeat(MAX_STREAM - 2))).is_ok(),
    );

    let info = record("session.info", 6, json!({"title": "Fix it"}));
    let send = record("session.send", 7, json!({"text": "é".repeat(MAX_TEXT / 2)}));
    let note_reply = json!({"type": "note.reply", "id": "b".repeat(32), "at": AT, "body": {"text": "ok", "reply": "a".repeat(32)}});
    for (name, value) in [
        ("body_info", info.clone()),
        (
            "body_info_parent",
            with(&info, &["body", "parent"], Some(json!("f".repeat(32)))),
        ),
        (
            "body_info_title_max",
            with(
                &info,
                &["body", "title"],
                Some(json!("a".repeat(MAX_TITLE))),
            ),
        ),
        (
            "body_info_unknown_member",
            with(&info, &["body", "later"], Some(json!(1))),
        ),
        ("body_message", message.clone()),
        (
            "body_message_user",
            with(&message, &["body", "role"], Some(json!("user"))),
        ),
        (
            "body_message_agent",
            with(&message, &["body", "role"], Some(json!("agent"))),
        ),
        ("body_note", note.clone()),
        (
            "body_note_title_reply",
            with(
                &with(&note, &["body", "title"], Some(json!("Build"))),
                &["body", "reply"],
                Some(json!("b".repeat(32))),
            ),
        ),
        ("body_send", send.clone()),
        (
            "body_send_reply",
            with(&send, &["body", "reply"], Some(json!("b".repeat(32)))),
        ),
        ("body_note_reply", note_reply.clone()),
        ("body_prompt", prompt.clone()),
        ("body_answer", answer.clone()),
        ("body_unknown_type", unknown_type.clone()),
    ] {
        check(name, valid_body(&value));
    }
    for (name, value) in [
        (
            "body_info_parent_self",
            with(&info, &["body", "parent"], Some(json!(THREAD))),
        ),
        (
            "body_info_parent_short",
            with(&info, &["body", "parent"], Some(json!("f"))),
        ),
        (
            "body_info_title_missing",
            with(&info, &["body", "title"], None),
        ),
        (
            "body_info_title_empty",
            with(&info, &["body", "title"], Some(json!(""))),
        ),
        (
            "body_info_title_control",
            with(&info, &["body", "title"], Some(json!("a\nb"))),
        ),
        (
            "body_info_title_delete",
            with(&info, &["body", "title"], Some(json!("a\u{7f}b"))),
        ),
        (
            "body_info_title_above",
            with(
                &info,
                &["body", "title"],
                Some(json!("a".repeat(MAX_TITLE + 1))),
            ),
        ),
        (
            "body_message_role",
            with(&message, &["body", "role"], Some(json!("system"))),
        ),
        (
            "body_message_text_number",
            with(&message, &["body", "text"], Some(json!(1))),
        ),
        (
            "body_message_text_missing",
            with(&message, &["body", "text"], None),
        ),
        (
            "body_note_text_missing",
            with(&note, &["body", "text"], None),
        ),
        (
            "body_note_title_control",
            with(&note, &["body", "title"], Some(json!("a\tb"))),
        ),
        (
            "body_note_reply_short",
            with(&note, &["body", "reply"], Some(json!("b"))),
        ),
        (
            "body_send_text_above",
            with(
                &send,
                &["body", "text"],
                Some(json!("a".repeat(MAX_TEXT + 1))),
            ),
        ),
        (
            "body_send_text_missing",
            with(&send, &["body", "text"], None),
        ),
        (
            "body_send_reply_number",
            with(&send, &["body", "reply"], Some(json!(1))),
        ),
        (
            "body_note_reply_missing_reply",
            with(&note_reply, &["body", "reply"], None),
        ),
        (
            "body_note_reply_text_above",
            with(
                &note_reply,
                &["body", "text"],
                Some(json!("a".repeat(MAX_TEXT + 1))),
            ),
        ),
        ("body_malformed_record", with(&info, &["id"], None)),
        ("body_malformed_answer", malformed_answer.clone()),
    ] {
        check(name, !valid_body(&value));
    }
    check(
        "title_rule",
        valid_title("a")
            && valid_title(&"é".repeat(128))
            && !valid_title("")
            && !valid_title(&"é".repeat(129))
            && !valid_title("a\0b"),
    );
    check(
        "type_rule",
        valid_type("a.b_c-9") && !valid_type("") && !valid_type("a/b") && !valid_type("é"),
    );

    let small: Vec<serde_json::Value> = (0..3)
        .map(|n| {
            record(
                "session.message",
                n,
                json!({"role": "user", "text": format!("line {n}\n\"quoted\" ☃")}),
            )
        })
        .collect();
    let single = pack(&small).unwrap();
    check(
        "pack_single_chunk",
        single.len() == 1 && single[0].len() == 1 && records(&single[0][0]).unwrap() == small,
    );
    check(
        "pack_empty",
        pack(&[]).is_ok_and(|streams| streams.is_empty()),
    );
    check("pack_malformed", pack(&[json!({"type": "note"})]).is_err());
    let filler: Vec<serde_json::Value> = (0..120)
        .map(|n| {
            record(
                "session.message",
                n,
                json!({"role": "assistant", "text": "x\n".repeat(500)}),
            )
        })
        .collect();
    let cost = escaped_len(&serde_json::to_string(&filler[0]).unwrap());
    let filled = pack(&filler).unwrap();
    check(
        "pack_whole_records",
        filled.len() > 1 && filled.iter().all(|parts| parts.len() == 1),
    );
    check(
        "pack_fills_chunk",
        records(&filled[0][0]).unwrap().len() == (budget - 1) / (cost + 1),
    );
    check(
        "pack_order",
        filled
            .iter()
            .flat_map(|parts| records(&parts[0]).unwrap())
            .collect::<Vec<_>>()
            == filler,
    );
    check(
        "pack_chunks_encode",
        filled.iter().all(|parts| {
            encode_chunk(
                &key,
                &editor,
                &Chunk {
                    seq: MAX_SEQ,
                    sent_at: MAX_SENT_AT,
                    data: parts[0].clone(),
                    ..chunk.clone()
                },
            )
            .is_ok()
        }),
    );
    let sized_record = |length: usize| {
        let empty = record(
            "session.message",
            9,
            json!({"role": "assistant", "text": ""}),
        );
        let base = escaped_len(&serde_json::to_string(&empty).unwrap());
        record(
            "session.message",
            9,
            json!({"role": "assistant", "text": "a".repeat(length - 2 - base)}),
        )
    };
    check(
        "pack_exact_fit",
        pack(&[sized_record(budget)])
            .is_ok_and(|streams| streams.len() == 1 && streams[0].len() == 1),
    );
    check(
        "pack_one_over_splits",
        pack(&[sized_record(budget + 1)])
            .is_ok_and(|streams| streams.len() == 1 && streams[0].len() == 2),
    );
    let big = record(
        "session.message",
        200,
        json!({"role": "assistant", "text": "line \"q\" ☃\n\u{1}\\".repeat(12_000)}),
    );
    let split = pack(&[small[0].clone(), big.clone(), small[1].clone()]).unwrap();
    check(
        "pack_split_alone",
        split.len() == 3 && split[0].len() == 1 && split[1].len() > 2 && split[2].len() == 1,
    );
    check(
        "pack_split_reassembles",
        records(&split[1].concat()).is_ok_and(|list| list == vec![big.clone()]),
    );
    check(
        "pack_split_neighbours",
        records(&split[0][0]).unwrap() == vec![small[0].clone()]
            && records(&split[2][0]).unwrap() == vec![small[1].clone()],
    );
    check(
        "pack_split_parts_encode",
        split[1].iter().enumerate().all(|(index, data)| {
            let part = Chunk {
                seq: MAX_SEQ,
                sent_at: MAX_SENT_AT,
                part: index as u64 + 1,
                total: split[1].len() as u64,
                data: data.clone(),
                ..chunk.clone()
            };
            encode_chunk(&key, &editor, &part)
                .and_then(|wire| decode_chunk(&key, &editor, &wire))
                .is_ok_and(|decoded| decoded == part)
        }),
    );
    check(
        "pack_split_parts_full",
        split[1][..split[1].len() - 1]
            .iter()
            .all(|data| escaped_len(data) > budget - 8 && escaped_len(data) <= budget),
    );
    check(
        "reassembly_missing_part",
        records(&[split[1][0].as_str(), split[1][2].as_str()].concat()).is_err(),
    );
    check(
        "reassembly_partial",
        records(&split[1][..split[1].len() - 1].concat()).is_err(),
    );
    check(
        "pack_split_parts_largest_header",
        split[1].iter().all(|data| {
            encode_chunk(
                &key,
                &editor,
                &Chunk {
                    seq: MAX_SEQ,
                    sent_at: MAX_SENT_AT,
                    part: MAX_PARTS,
                    total: MAX_PARTS,
                    data: data.clone(),
                    ..chunk.clone()
                },
            )
            .is_ok()
        }),
    );
    let mut invalid_utf8 = padded(section_json, 1_024, b' ');
    invalid_utf8[25] = 255;
    check("section_invalid_utf8", !section_accepts(&invalid_utf8));
    check(
        "pack_two_exact_fit",
        pack(&[sized_record(1_002), sized_record(budget - 1_001)])
            .is_ok_and(|streams| streams.len() == 1 && streams[0].len() == 1),
    );
    check(
        "pack_two_one_over",
        pack(&[sized_record(1_002), sized_record(budget - 1_000)])
            .is_ok_and(|streams| streams.len() == 2),
    );
    let stream_base = serde_json::to_string(&record(
        "session.message",
        9,
        json!({"role": "assistant", "text": ""}),
    ))
    .unwrap()
    .len()
        + 2;
    let stream_sized = |length: usize| {
        record(
            "session.message",
            9,
            json!({"role": "assistant", "text": "a".repeat(length - stream_base)}),
        )
    };
    check(
        "pack_stream_limit",
        pack(&[stream_sized(MAX_STREAM)])
            .is_ok_and(|streams| streams[0].len() > MAX_STREAM / budget)
            && pack(&[stream_sized(MAX_STREAM + 1)]).is_err(),
    );
    check(
        "pack_parts_limit",
        pack(&[record(
            "session.message",
            9,
            json!({"role": "assistant", "text": "\"".repeat(250_000)}),
        )])
        .is_err(),
    );

    check(
        "wrong_key",
        decode_chunk(&[8; 32], &editor, &envelope).is_err(),
    );
    for field in ["pair", "route", "mid", "direction"] {
        let mut trusted = editor.clone();
        match field {
            "pair" => trusted.pair = "a".repeat(32),
            "route" => trusted.route = "a".repeat(32),
            "mid" => trusted.mid = "a".repeat(32),
            _ => trusted.direction = "app-to-editor".into(),
        }
        check(
            &format!("context_{field}"),
            decode_chunk(&key, &trusted, &envelope).is_err(),
        );
        check(
            &format!("section_context_{field}"),
            decode_section(&key, &trusted, &section_wire).is_err(),
        );
    }
    for (name, text) in [
        (
            "header_array",
            json!([
                "dir",
                "A256GCM",
                6,
                editor.pair,
                editor.route,
                editor.mid,
                editor.direction
            ])
            .to_string(),
        ),
        (
            "header_unknown",
            header_text.replacen('{', "{\"extra\":1,", 1),
        ),
        (
            "header_duplicate",
            header_text.replacen('{', "{\"v\":6,", 1),
        ),
        ("header_float", header_text.replace("\"v\":6", "\"v\":6.0")),
        (
            "header_string",
            header_text.replace("\"v\":6", "\"v\":\"6\""),
        ),
        (
            "header_version_5",
            header_text.replace("\"v\":6", "\"v\":5"),
        ),
        (
            "header_version_4",
            header_text.replace("\"v\":6", "\"v\":4"),
        ),
        (
            "header_version_1",
            header_text.replace("\"v\":6", "\"v\":1"),
        ),
        (
            "header_version_7",
            header_text.replace("\"v\":6", "\"v\":7"),
        ),
        ("header_null", header_text.replace("\"v\":6", "\"v\":null")),
        (
            "header_algorithm",
            header_text.replace("\"dir\"", "\"none\""),
        ),
        (
            "header_encryption",
            header_text.replace("A256GCM", "A128GCM"),
        ),
        ("header_missing", header_text.replace("\"v\":6,", "")),
        (
            "header_limit",
            format!("{}{}", header_text, " ".repeat(MAX_HEADER)),
        ),
    ] {
        let mut changed = parts.clone();
        changed[0] = B64.encode(text.as_bytes());
        check(
            name,
            decode_chunk(&key, &editor, &changed.join(".")).is_err(),
        );
        if !matches!(name, "header_algorithm" | "header_encryption") {
            check(
                &format!("authenticated_{name}"),
                decode_chunk(&key, &editor, &seal(text.as_bytes(), good.as_bytes())).is_err(),
            );
            check(
                &format!("section_{name}"),
                decode_section(
                    &key,
                    &editor,
                    &seal(text.as_bytes(), &padded(section_json, 1_024, b' ')),
                )
                .is_err(),
            );
        }
    }
    check(
        "header_sealed_accepted",
        decode_chunk(
            &key,
            &editor,
            &seal(header_text.as_bytes(), good.as_bytes()),
        )
        .is_ok(),
    );
    for i in [0, 2, 3, 4] {
        let mut changed = parts.clone();
        changed[i].push('=');
        check(
            &format!("padding_{i}"),
            decode_chunk(&key, &editor, &changed.join(".")).is_err(),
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
            decode_chunk(&key, &editor, &changed.join(".")).is_err(),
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
        check(
            name,
            decode_chunk(&key, &editor, &changed.join(".")).is_err(),
        );
    }
    check(
        "segments_short",
        decode_chunk(&key, &editor, &parts[..4].join(".")).is_err(),
    );
    check(
        "segments_extra",
        decode_chunk(&key, &editor, &(envelope.clone() + ".")).is_err(),
    );
    check(
        "wire_limit",
        decode_chunk(&key, &editor, &"A".repeat(MAX_WIRE + 1)).is_err(),
    );
    for (name, value) in [
        ("id_upper", "A".repeat(32)),
        ("id_short", "a".repeat(31)),
        ("id_nonhex", "g".repeat(32)),
    ] {
        let mut bad = editor.clone();
        bad.mid = value;
        check(name, encode_chunk(&key, &bad, &chunk).is_err());
        check(
            &format!("section_{name}"),
            encode_section(&key, &bad, &section).is_err(),
        );
    }
    let mut other = editor.clone();
    other.direction = "other".into();
    check(
        "invalid_direction",
        encode_chunk(&key, &other, &chunk).is_err(),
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
    let names: Vec<String> = cases().into_iter().map(|(name, _)| name).collect();
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "duplicate check names");
    let workers = std::thread::available_parallelism().map_or(1, usize::from);
    let reversed = |name: &String| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "contract"])
            .env("STRAPS_COUNTERFACTUAL", name)
            .output()
            .unwrap();
        if output.status.success() {
            return Some(format!("counterfactual did not fail: {name}"));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        (!stdout.contains(&format!("{name}\n"))).then(|| format!("wrong failure: {name}: {stdout}"))
    };
    let failures: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|worker| {
                let names = &names;
                scope.spawn(move || {
                    names
                        .iter()
                        .skip(worker)
                        .step_by(workers)
                        .filter_map(reversed)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    });
    assert!(failures.is_empty(), "{failures:?}");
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

#[test]
fn kotlin_v6() {
    let Some(path) = std::env::var_os("KOTLIN_V6") else {
        println!("kotlin_v6 skipped: KOTLIN_V6 not set");
        return;
    };
    let vector: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let envelope = vector["envelope"].as_str().unwrap();
    let context: Context = serde_json::from_value(vector["context"].clone()).unwrap();
    let decoded = decode_chunk(
        &key_from_hex(vector["key"].as_str().unwrap()).unwrap(),
        &context,
        envelope,
    )
    .unwrap();
    let protected: serde_json::Value =
        serde_json::from_slice(&B64.decode(envelope.split('.').next().unwrap()).unwrap()).unwrap();
    let valid = protected["v"] == 6
        && context.direction == "app-to-editor"
        && serde_json::to_value(decoded).unwrap() == vector["chunk"];
    let mutation = std::env::var("STRAPS_COUNTERFACTUAL").unwrap_or_default();
    assert!(
        if mutation == "kotlin_v6" {
            !valid
        } else {
            valid
        },
        "kotlin_v6"
    );
}

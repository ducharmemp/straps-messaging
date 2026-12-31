use serde::Deserialize;
use std::io::{self, Read};
use straps_message_client::{
    Chunk, Context, Section, decode_chunk, decode_section,
    document::origin,
    encode_chunk, encode_section, key_from_hex, pack,
    pairing::{AppRun, AppSecrets, HttpSlots, SAS_MODULUS, Timing, app_session, decode_code},
    records,
    test_support::vector::known_answer,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodeRequest {
    key: String,
    context: Context,
    chunk: Chunk,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodeSectionRequest {
    key: String,
    context: Context,
    section: Section,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackRequest {
    records: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordsRequest {
    data: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecodeRequest {
    key: String,
    context: Context,
    envelope: String,
}

fn request() -> Result<String, Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().take(1_048_577).read_to_string(&mut input)?;
    if input.len() > 1_048_576 {
        return Err("request too large".into());
    }
    if !input.trim_start().starts_with('{') {
        return Err("invalid request".into());
    }
    Ok(input)
}

fn respond(value: &str, code: &str) -> Result<(), Box<dyn std::error::Error>> {
    origin(value)?;
    let code = decode_code(code)?;
    let mut slots = HttpSlots::new(value)?;
    let stdin = io::stdin();
    let result = app_session(AppRun {
        transport: &mut slots,
        origin: value,
        code,
        secrets: AppSecrets::random()?,
        timing: Timing::default(),
        modulus: SAS_MODULUS,
        output: &mut io::stderr(),
        input: &mut stdin.lock(),
    })?;
    println!(
        "{}",
        serde_json::json!({"app": result.app, "routes": result.routes, "label": result.label})
    );
    Ok(())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    match (args.get(1).map(String::as_str), args.len()) {
        (Some("pair-vector"), 2) => {
            println!("{}", serde_json::to_string_pretty(&known_answer()?)?);
            return Ok(());
        }
        (Some("pair-respond"), 4) => return respond(&args[2], &args[3]),
        (
            Some(
                "encode-chunk" | "decode-chunk" | "encode-section" | "decode-section" | "pack"
                | "records",
            ),
            2,
        ) => (),
        _ => {
            return Err(
                "expected encode-chunk, decode-chunk, encode-section, decode-section, pack, records, pair-vector or pair-respond ORIGIN CODE"
                    .into(),
            );
        }
    }
    let input = request()?;
    match args[1].as_str() {
        "encode-chunk" => {
            let request: EncodeRequest = serde_json::from_str(&input)?;
            println!(
                "{}",
                encode_chunk(
                    &key_from_hex(&request.key)?,
                    &request.context,
                    &request.chunk
                )?
            );
        }
        "decode-chunk" => {
            let request: DecodeRequest = serde_json::from_str(&input)?;
            println!(
                "{}",
                serde_json::to_string(&decode_chunk(
                    &key_from_hex(&request.key)?,
                    &request.context,
                    &request.envelope
                )?)?
            );
        }
        "encode-section" => {
            let request: EncodeSectionRequest = serde_json::from_str(&input)?;
            println!(
                "{}",
                encode_section(
                    &key_from_hex(&request.key)?,
                    &request.context,
                    &request.section
                )?
            );
        }
        "decode-section" => {
            let request: DecodeRequest = serde_json::from_str(&input)?;
            println!(
                "{}",
                serde_json::to_string(&decode_section(
                    &key_from_hex(&request.key)?,
                    &request.context,
                    &request.envelope
                )?)?
            );
        }
        "pack" => {
            let request: PackRequest = serde_json::from_str(&input)?;
            println!("{}", serde_json::to_string(&pack(&request.records)?)?);
        }
        "records" => {
            let request: RecordsRequest = serde_json::from_str(&input)?;
            println!("{}", serde_json::to_string(&records(&request.data)?)?);
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

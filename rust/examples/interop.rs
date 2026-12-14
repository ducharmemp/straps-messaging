use serde::Deserialize;
use std::io::{self, Read};
use straps_message_client::{
    Context, Payload, Roster, decode, decode_roster,
    document::origin,
    encode, encode_roster, key_from_hex,
    pairing::{AppRun, AppSecrets, HttpSlots, SAS_MODULUS, Timing, app_session, decode_code},
    test_support::vector::known_answer,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodeRequest {
    key: String,
    context: Context,
    payload: Payload,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodeRosterRequest {
    key: String,
    context: Context,
    roster: Roster,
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
        (Some("encode" | "decode" | "encode-roster" | "decode-roster"), 2) => (),
        _ => {
            return Err(
                "expected encode, decode, encode-roster, decode-roster, pair-vector or pair-respond ORIGIN CODE"
                    .into(),
            );
        }
    }
    let input = request()?;
    match args[1].as_str() {
        "encode" => {
            let request: EncodeRequest = serde_json::from_str(&input)?;
            println!(
                "{}",
                encode(
                    &key_from_hex(&request.key)?,
                    &request.context,
                    &request.payload
                )?
            );
        }
        "decode" => {
            let request: DecodeRequest = serde_json::from_str(&input)?;
            println!(
                "{}",
                serde_json::to_string(&decode(
                    &key_from_hex(&request.key)?,
                    &request.context,
                    &request.envelope
                )?)?
            );
        }
        "encode-roster" => {
            let request: EncodeRosterRequest = serde_json::from_str(&input)?;
            println!(
                "{}",
                encode_roster(
                    &key_from_hex(&request.key)?,
                    &request.context,
                    &request.roster
                )?
            );
        }
        "decode-roster" => {
            let request: DecodeRequest = serde_json::from_str(&input)?;
            println!(
                "{}",
                serde_json::to_string(&decode_roster(
                    &key_from_hex(&request.key)?,
                    &request.context,
                    &request.envelope
                )?)?
            );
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

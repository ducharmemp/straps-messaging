use serde::Deserialize;
use std::io::{self, Read};
use straps_message_protocol::{Context, Payload, decode, encode, key_from_hex};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodeRequest {
    key: String,
    context: Context,
    payload: Payload,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecodeRequest {
    key: String,
    context: Context,
    envelope: String,
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 2 {
        return Err("expected encode or decode".into());
    }
    let mut input = String::new();
    io::stdin().take(1_048_577).read_to_string(&mut input)?;
    if input.len() > 1_048_576 {
        return Err("request too large".into());
    }
    if !input.trim_start().starts_with('{') {
        return Err("invalid request".into());
    }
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
        _ => return Err("expected encode or decode".into()),
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

//! Signs a release, as `TONO_LITE_UPDATE_KEY` checks it. The 32-byte seed is
//! hex in the environment, never on the command line:
//!
//!   TONO_LITE_RELEASE_SEED=.. sign key
//!   TONO_LITE_RELEASE_SEED=.. sign release BUILD VERSION URL SHA256 MINIMUM_BUILD

use base64::{Engine, engine::general_purpose::STANDARD};
use segue_client::canonical::canonical_json;
use segue_client::{envelope::RELEASE_SIG_CONTEXT, seal};
use serde_json::json;

fn seed() -> Option<[u8; 32]> {
    let text = std::env::var("TONO_LITE_RELEASE_SEED").ok()?;
    let bytes: Option<Vec<u8>> = (0..text.trim().len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect();
    bytes?.try_into().ok()
}

fn main() {
    let seed = seed().expect("TONO_LITE_RELEASE_SEED is 64 hex digits");
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["key"] => println!("{}", STANDARD.encode(seal::public_key(&seed))),
        ["release", build, version, url, sha256, minimum] => {
            let body = json!({
                "build": build.parse::<u64>().expect("a build number"),
                "version": version,
                "url": url,
                "sha256": sha256,
                "minimumBuild": minimum.parse::<u64>().expect("a build number"),
            });
            let signed = seal::envelope(
                RELEASE_SIG_CONTEXT,
                &seed,
                tono_lite_release::KEY_ID,
                canonical_json(&body).as_bytes(),
            );
            println!("{}", String::from_utf8(signed).expect("JSON"));
        }
        _ => panic!("usage: sign key | sign release BUILD VERSION URL SHA256 MINIMUM_BUILD"),
    }
}

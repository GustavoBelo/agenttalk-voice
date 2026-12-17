use agenttalk_voice::config::Config;
use agenttalk_voice::events::{Emitter, spawn_control_reader};
use agenttalk_voice::gateway::{self, TokenStore};
use agenttalk_voice::keyring::SecretToolStore;
use agenttalk_voice::session::{SessionError, run_session_with_control};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;
use std::env;
use std::io::{self, BufReader};
use std::process;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_help() {
    println!(
        "agenttalk-voice {VERSION}\n\n\
         USAGE:\n  agenttalk-voice [OPTIONS]\n\n\
         OPTIONS:\n\
         --config <PATH>              JSON configuration file\n\
         --events <text|jsonl>        Output format (default: text)\n\
         --voice-mode <MODE>          auto, live, or local-cascade\n\
         --engine <ENGINE>            auto, gemini-live, gpt-live-subscription, or local-cascade\n\
         --output-rate <HZ>           Output playback sample rate (16000 or 24000)\n\
         --gateway-url <URL>          AgentTalk gateway base URL\n\
         --gateway-protocol <PROTO>   http, mcp, or mock\n\
         --auth-mode <MODE>           none, bearer, or oauth\n\
         --channel <NAME>             Gateway channel name (default: voice)\n\
         --session-id <ID>            Optional existing gateway session ID\n\
         --allow-insecure-loopback    Allow http:// on loopback addresses\n\
         --allow-insecure-tailnet     Allow http:// on Tailscale 100.64.0.0/10 addresses\n\
         --device <NAME>              Audio device for both input and output\n\
         --input-device <NAME>        Audio input device name\n\
         --output-device <NAME>       Audio output device name\n\
         --threshold <UINT>           Minimum speech RMS amplitude\n\
         --speaker-guard              Suppress microphone while speaking\n\
         --audio-backend <BACKEND>    adapter or mock\n\
         --stt-provider <PROVIDER>    faster-whisper, router, or mock\n\
         --stt-location <LOC>         auto, this-device, omarchy, or mac\n\
         --stt-prompt <TEXT>          Optional initial prompt for whisper-http\n\
         --whisper-model <NAME>       Local faster-whisper model name\n\
         --language <CODE>            Transcription language code\n\
         --tts-provider <PROVIDER>    edge-tts, piper, or mock\n\
         --tts-voice <NAME>           General TTS voice name\n\
         --piper-model <PATH>         Local Piper .onnx model for general TTS\n\
         --private-piper-model <PATH> Local Piper .onnx model for personal TTS\n\
         --python <BIN>               Python executable for audio/speech adapter\n\
         --adapter <PATH>             Path to adapter/device.py\n\
         --version                    Print version and exit\n\
         --help, -h                   Print this help message"
    );
}

fn next_arg(args: &[String], i: &mut usize, flag_name: &str) -> Result<String, String> {
    if *i + 1 >= args.len() {
        return Err(format!("missing value for {flag_name}"));
    }
    *i += 1;
    Ok(args[*i].clone())
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    let mut cfg_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--version" => {
                println!("agenttalk-voice {VERSION}");
                return;
            }
            "--config" => match next_arg(&args, &mut i, "--config") {
                Ok(v) => cfg_path = Some(v),
                Err(e) => {
                    eprintln!("agenttalk-voice: {e}");
                    process::exit(2);
                }
            },
            _ => {}
        }
        i += 1;
    }

    let mut cfg = match Config::load(cfg_path.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("agenttalk-voice: {e}");
            process::exit(2);
        }
    };

    let mut idx = 0;
    while idx < args.len() {
        let arg = args[idx].clone();
        let res: Result<(), String> = match arg.as_str() {
            "--config" => next_arg(&args, &mut idx, "--config").map(|_| ()),
            "--events" => next_arg(&args, &mut idx, "--events").map(|v| cfg.events = v),
            "--voice-mode" => next_arg(&args, &mut idx, "--voice-mode").map(|v| cfg.voice.mode = v),
            "--engine" => {
                next_arg(&args, &mut idx, "--engine").map(|v| cfg.voice.engine_preference = v)
            }
            "--output-rate" => next_arg(&args, &mut idx, "--output-rate").and_then(|v| {
                let n: u32 = v
                    .parse()
                    .map_err(|_| format!("invalid --output-rate value: {v}"))?;
                cfg.voice.output_sample_rate = Some(n);
                Ok(())
            }),
            "--gateway-url" => {
                next_arg(&args, &mut idx, "--gateway-url").map(|v| cfg.gateway.url = v)
            }
            "--gateway-protocol" => {
                next_arg(&args, &mut idx, "--gateway-protocol").map(|v| cfg.gateway.protocol = v)
            }
            "--auth-mode" => {
                next_arg(&args, &mut idx, "--auth-mode").map(|v| cfg.gateway.auth.mode = v)
            }
            "--channel" => next_arg(&args, &mut idx, "--channel").map(|v| cfg.gateway.channel = v),
            "--session-id" => {
                next_arg(&args, &mut idx, "--session-id").map(|v| cfg.gateway.session_id = v)
            }
            "--allow-insecure-loopback" => {
                cfg.gateway.allow_insecure_loopback = true;
                Ok(())
            }
            "--allow-insecure-tailnet" => {
                cfg.gateway.allow_insecure_tailnet = true;
                Ok(())
            }
            "--device" => next_arg(&args, &mut idx, "--device").map(|v| cfg.audio.device = v),
            "--input-device" => {
                next_arg(&args, &mut idx, "--input-device").map(|v| cfg.audio.input_device = v)
            }
            "--output-device" => {
                next_arg(&args, &mut idx, "--output-device").map(|v| cfg.audio.output_device = v)
            }
            "--threshold" => next_arg(&args, &mut idx, "--threshold").and_then(|v| {
                let n: u16 = v
                    .parse()
                    .map_err(|_| format!("invalid --threshold value: {v}"))?;
                if n > 32767 {
                    return Err("threshold must be <= 32767".into());
                }
                cfg.audio.threshold = n;
                Ok(())
            }),
            "--speaker-guard" => {
                cfg.audio.speaker_guard = true;
                Ok(())
            }
            "--audio-backend" => {
                next_arg(&args, &mut idx, "--audio-backend").map(|v| cfg.audio.backend = v)
            }
            "--stt-provider" => {
                next_arg(&args, &mut idx, "--stt-provider").map(|v| cfg.stt.provider = v)
            }
            "--stt-location" => {
                next_arg(&args, &mut idx, "--stt-location").map(|v| cfg.stt.location = v)
            }
            "--stt-prompt" => next_arg(&args, &mut idx, "--stt-prompt").map(|v| cfg.stt.prompt = v),
            "--whisper-model" => {
                next_arg(&args, &mut idx, "--whisper-model").map(|v| cfg.stt.model = v)
            }
            "--language" => next_arg(&args, &mut idx, "--language").map(|v| cfg.stt.language = v),
            "--tts-provider" => {
                next_arg(&args, &mut idx, "--tts-provider").map(|v| cfg.tts.provider = v)
            }
            "--tts-voice" => next_arg(&args, &mut idx, "--tts-voice").map(|v| cfg.tts.voice = v),
            "--piper-model" => {
                next_arg(&args, &mut idx, "--piper-model").map(|v| cfg.tts.piper_model = v)
            }
            "--private-piper-model" => next_arg(&args, &mut idx, "--private-piper-model")
                .map(|v| cfg.tts.private_piper_model = v),
            "--python" => next_arg(&args, &mut idx, "--python").map(|v| cfg.adapter.python_bin = v),
            "--adapter" => {
                next_arg(&args, &mut idx, "--adapter").map(|v| cfg.adapter.script_path = v)
            }
            other => Err(format!("unknown option: {other}")),
        };
        if let Err(e) = res {
            eprintln!("agenttalk-voice: {e}");
            process::exit(2);
        }
        idx += 1;
    }

    let emitter = Emitter::stdout(&cfg.events);
    if let Err(e) = cfg.validate() {
        emitter.error(&e);
        process::exit(2);
    }

    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGINT, SIGTERM, SIGHUP] {
        let _ = flag::register(sig, Arc::clone(&stop));
    }

    let store: Option<Arc<dyn TokenStore>> =
        if cfg.gateway.auth.remember && !cfg.gateway.url.is_empty() {
            Some(Arc::new(SecretToolStore::new(
                &cfg.gateway.auth.keyring_service,
                &cfg.gateway.url,
            )))
        } else {
            None
        };

    let gw = match gateway::new_client(cfg.gateway.clone(), store) {
        Ok(c) => c,
        Err(e) => {
            emitter.error(&e);
            process::exit(1);
        }
    };

    let control_rx = spawn_control_reader(BufReader::new(io::stdin()));

    if let Err(err) = run_session_with_control(stop, cfg, gw, emitter.clone(), Some(control_rx)) {
        match err {
            SessionError::Auth {
                message,
                authorize_url,
            } => {
                if !authorize_url.is_empty() {
                    if emitter.authorize(&authorize_url, &message).is_err() {
                        emitter.error(&message);
                    }
                } else {
                    emitter.error(&message);
                }
            }
            SessionError::Message(msg) => emitter.error(&msg),
        }
        process::exit(1);
    }
}

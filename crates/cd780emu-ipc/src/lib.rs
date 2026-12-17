//! `cd780emu-ipc` — Local JSON-RPC over TCP (and Unix socket on POSIX) + PCM audio stream
//! for external emulator integration (MMC-like commands, sector+sub reads, hotswap).

use parking_lot::Mutex;
use cd780emu_core::{DriveSimulator, RAW_SECTOR_BYTES};
use cd780emu_readers::open_disc_image;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

pub const DEFAULT_IPC_ADDR: &str = "127.0.0.1:19750";

#[derive(Debug, Deserialize)]
struct RpcRequest {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct RpcResponse {
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Background IPC server exposing 780Emu drive commands & PCM tap to external emulators.
pub struct IpcServer {
    running: Arc<AtomicBool>,
    pub addr: String,
}

impl IpcServer {
    pub fn start(
        addr: impl Into<String>,
        drive: Arc<Mutex<DriveSimulator>>,
        pcm_tap: Arc<Mutex<VecDeque<f32>>>,
    ) -> std::io::Result<Self> {
        let addr = addr.into();
        let listener = TcpListener::bind(&addr)?;
        listener.set_nonblocking(true)?;

        let running = Arc::new(AtomicBool::new(true));
        let running_clone = running.clone();

        thread::spawn(move || {
            while running_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let d = drive.clone();
                        let t = pcm_tap.clone();
                        thread::spawn(move || handle_client(stream, d, t));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(e) => {
                        log::warn!("IPC accept error: {e}");
                        break;
                    }
                }
            }
        });

        Ok(Self { running, addr })
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_client(
    mut stream: TcpStream,
    drive: Arc<Mutex<DriveSimulator>>,
    pcm_tap: Arc<Mutex<VecDeque<f32>>>,
) {
    let Ok(reader_stream) = stream.try_clone() else { return };
    let reader = BufReader::new(reader_stream);

    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<RpcRequest>(&line) {
            Ok(req) => dispatch_rpc(req, &drive, &pcm_tap),
            Err(e) => RpcResponse {
                id: Value::Null,
                result: None,
                error: Some(format!("Invalid JSON-RPC: {e}")),
            },
        };
        if let Ok(encoded) = serde_json::to_string(&resp) {
            let _ = writeln!(stream, "{encoded}");
        }
    }
}

fn dispatch_rpc(
    req: RpcRequest,
    drive: &Arc<Mutex<DriveSimulator>>,
    pcm_tap: &Arc<Mutex<VecDeque<f32>>>,
) -> RpcResponse {
    let id = req.id.unwrap_or(Value::Null);
    let res: Result<Value, String> = match req.method.as_str() {
        "get_status" => {
            let d = drive.lock();
            Ok(json!(d.telemetry()))
        }
        "get_toc" => {
            let d = drive.lock();
            Ok(json!(d.active_toc))
        }
        "play" => {
            drive.lock().play();
            Ok(json!({ "ok": true }))
        }
        "pause" => {
            drive.lock().pause();
            Ok(json!({ "ok": true }))
        }
        "stop" => {
            drive.lock().stop();
            Ok(json!({ "ok": true }))
        }
        "eject" => {
            drive.lock().eject();
            Ok(json!({ "ok": true }))
        }
        "seek_lba" => {
            let lba = req.params.get("lba").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            drive.lock().seek_lba(lba);
            Ok(json!({ "ok": true, "lba": lba }))
        }
        "load_disc" | "hotswap_disc" => {
            let path_str = req
                .params
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let preserve = req.method == "hotswap_disc"
                || req
                    .params
                    .get("preserve_toc")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            match open_disc_image(&PathBuf::from(path_str)) {
                Ok(img) => {
                    let mut d = drive.lock();
                    let prev = d.settings.hotswap_preserve_toc;
                    d.settings.hotswap_preserve_toc = preserve;
                    d.load_disc(img, path_str);
                    d.settings.hotswap_preserve_toc = prev;
                    Ok(json!({ "ok": true }))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "read_sector" => {
            let lba = req.params.get("lba").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let mut buf = [0u8; RAW_SECTOR_BYTES];
            let mut d = drive.lock();
            match d.read_raw_sector(lba, &mut buf) {
                Ok(()) => Ok(json!({
                    "lba": lba,
                    "bytes_hex": encode_hex(&buf),
                })),
                Err(e) => Err(e.to_string()),
            }
        }
        "read_pcm_frames" => {
            let max_samples = req
                .params
                .get("max_samples")
                .and_then(|v| v.as_u64())
                .unwrap_or(2048) as usize;
            let mut tap = pcm_tap.lock();
            let take = max_samples.min(tap.len());
            let samples: Vec<f32> = tap.drain(..take).collect();
            Ok(json!({ "samples": samples }))
        }
        other => Err(format!("Unknown method '{other}'")),
    };

    match res {
        Ok(result) => RpcResponse {
            id,
            result: Some(result),
            error: None,
        },
        Err(e) => RpcResponse {
            id,
            result: None,
            error: Some(e),
        },
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

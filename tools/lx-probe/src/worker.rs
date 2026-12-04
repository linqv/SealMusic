use std::{
    io::{self, BufRead, Read, Write},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig, general_purpose::STANDARD},
};
use rquickjs::{CatchResultExt, Context, Ctx, Error, Function, Object, Runtime, TypedArray};
use serde_json::json;

use crate::FRAME_LIMIT;

const BASE64_DECODE: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub(super) fn js_error(message: &str) -> Error {
    Error::new_from_js_message("lx", "host", message)
}

fn bytes_from<'js>(
    ctx: Ctx<'js>,
    text: String,
    encoding: String,
) -> rquickjs::Result<TypedArray<'js, u8>> {
    let bytes = match encoding.to_ascii_lowercase().as_str() {
        "utf8" | "utf-8" => text.into_bytes(),
        "utf16le" | "utf-16le" | "ucs2" | "ucs-2" => {
            text.encode_utf16().flat_map(u16::to_le_bytes).collect()
        }
        "ascii" | "latin1" | "binary" => text.encode_utf16().map(|c| c as u8).collect(),
        "base64" | "base64url" => {
            let mut compact: Vec<u8> = text
                .bytes()
                .take_while(|b| *b != b'=')
                .filter_map(|b| match b {
                    b'-' => Some(b'+'),
                    b'_' => Some(b'/'),
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'+' => Some(b),
                    _ => None,
                })
                .collect();
            if compact.len() % 4 == 1 {
                compact.pop();
            }
            BASE64_DECODE.decode(compact).map_err(|_| js_error("invalid base64"))?
        }
        "hex" => text
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map_while(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect(),
        _ => return Err(js_error("unsupported lx.utils.buffer.from encoding")),
    };
    TypedArray::new_copy(ctx, bytes)
}

fn bytes_to_string(array: TypedArray<u8>, encoding: String) -> rquickjs::Result<String> {
    // The view is used synchronously here. No JavaScript runs while it is borrowed.
    let bytes = unsafe { array.as_bytes() }.ok_or_else(|| js_error("detached Uint8Array"))?;
    match encoding.to_ascii_lowercase().as_str() {
        "utf8" | "utf-8" => Ok(String::from_utf8_lossy(bytes).into_owned()),
        "utf16le" | "utf-16le" | "ucs2" | "ucs-2" => Ok(String::from_utf16_lossy(
            &bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect::<Vec<_>>(),
        )),
        "latin1" | "binary" => Ok(bytes.iter().map(|b| char::from(*b)).collect()),
        "ascii" => Ok(bytes.iter().map(|b| char::from(b & 127)).collect()),
        "base64url" => Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)),
        "base64" => Ok(STANDARD.encode(bytes)),
        "hex" => Ok(bytes.iter().map(|b| format!("{b:02x}")).collect()),
        _ => Err(js_error("unsupported lx.utils.buffer.bufToString encoding")),
    }
}

fn emit(frame: String) -> rquickjs::Result<()> {
    if frame.len() > FRAME_LIMIT {
        return Err(js_error("oversize IPC frame"));
    }
    if frame.contains(['\n', '\r']) {
        return Err(js_error("invalid IPC frame"));
    }
    writeln!(io::stdout().lock(), "{frame}").map_err(|_| js_error("closed IPC channel"))
}

const TURN_TIMEOUT: Duration = Duration::from_secs(2);
const WATCHDOG_STACK_BYTES: usize = 256 * 1024;

#[derive(Default)]
struct WatchdogState {
    armed_until: Option<Instant>,
    shutdown: bool,
}

#[derive(Default)]
struct Deadline {
    expired: AtomicBool,
    state: Mutex<WatchdogState>,
    cv: Condvar,
}

impl Deadline {
    fn arm(&self) {
        self.expired.store(false, Ordering::Release);
        let mut state = self.state.lock().unwrap();
        state.armed_until = Some(Instant::now() + TURN_TIMEOUT);
        self.cv.notify_one();
    }

    fn disarm(&self) {
        let mut state = self.state.lock().unwrap();
        state.armed_until = None;
        self.cv.notify_one();
    }

    fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
        state.armed_until = None;
        state.shutdown = true;
        self.cv.notify_one();
    }

    fn is_expired(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }

    fn watch(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.shutdown {
            let Some(until) = state.armed_until else {
                state = self.cv.wait(state).unwrap();
                continue;
            };
            match until.checked_duration_since(Instant::now()) {
                None => {
                    state.armed_until = None;
                    self.expired.store(true, Ordering::Release);
                }
                Some(rem) => {
                    let (next, _) = self.cv.wait_timeout(state, rem).unwrap();
                    state = next;
                }
            }
        }
    }
}

struct TurnGuard<'a>(&'a Deadline);

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.0.disarm();
    }
}

fn drive<'js>(ctx: Ctx<'js>, deadline: &Deadline) -> Result<()> {
    let install: Function = ctx.eval(include_str!("bridge.js"))?;
    let dispatch: Function = install.call((
        Function::new(ctx.clone(), emit)?,
        Function::new(ctx.clone(), bytes_from)?,
        Function::new(ctx.clone(), bytes_to_string)?,
        super::utils::native(ctx.clone())?,
    ))?;
    let mut input = io::stdin().lock();
    let mut frame = String::new();
    let mut phase = 0_u64;
    loop {
        frame.clear();
        let size = input.by_ref().take(FRAME_LIMIT as u64 + 2).read_line(&mut frame)?;
        if size == 0 {
            return Ok(());
        }
        ensure!(size <= FRAME_LIMIT + 1 && frame.ends_with('\n'), "invalid IPC frame");
        deadline.arm();
        let _guard = TurnGuard(deadline);
        let msg: Object = ctx.json_parse(frame.as_bytes())?.get()?;
        let event: String = msg.get("event")?;
        if event != "callback" {
            phase = msg.get("id")?;
        }
        let result = (|| -> rquickjs::Result<()> {
            dispatch.call::<_, ()>((msg.clone(),))?;
            if event == "init" {
                ctx.eval::<(), _>(msg.get::<_, String>("script")?)?;
            }
            while ctx.execute_pending_job() {
                if deadline.is_expired() {
                    return Err(js_error("script execution deadline exceeded"));
                }
            }
            let flush = Object::new(ctx.clone())?;
            flush.set("event", "flush")?;
            dispatch.call::<_, ()>((flush,))?;
            Ok(())
        })()
        .catch(&ctx);
        drop(_guard);
        if let Err(error) = result {
            emit(json!({"event":"error","id":phase,"error":error.to_string().chars().take(512).collect::<String>()}).to_string())?;
            return Ok(());
        }
    }
}

pub fn run() -> Result<()> {
    let runtime = Runtime::new()?;
    runtime.set_memory_limit(48 * 1024 * 1024);
    runtime.set_max_stack_size(1024 * 1024);
    let deadline = Arc::new(Deadline::default());
    let watcher = Arc::clone(&deadline);
    let watchdog = thread::Builder::new()
        .name("lx-watchdog".into())
        .stack_size(WATCHDOG_STACK_BYTES)
        .spawn(move || watcher.watch())?;
    let limit = Arc::clone(&deadline);
    runtime.set_interrupt_handler(Some(Box::new(move || limit.is_expired())));
    let context = Context::full(&runtime)?;
    let result = context.with(|ctx| drive(ctx, &deadline));
    deadline.shutdown();
    let _ = watchdog.join();
    result
}

use anyhow::{anyhow, Context, Result};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use reqwest::{Client, Proxy};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    io::{Read, Write},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tokio::{sync::Mutex as AsyncMutex, time::sleep};
use tracing::{error, info, warn};

const MAX_TG_TEXT: usize = 3700;
const DEFAULT_TIMEOUT: u64 = 30;
const MAX_TIMEOUT: u64 = 120;
const IDLE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone)]
struct App {
    http: Client,
    token: String,
    allowed: Arc<Vec<i64>>,
    sessions: Arc<AsyncMutex<HashMap<i64, Arc<Session>>>>,
}

struct Session {
    writer: Mutex<Box<dyn Write + Send>>,
    output: Arc<Mutex<String>>,
    transcript: Mutex<String>,
    terminal_message_id: Mutex<Option<i64>>,
    chat_id: i64,
    _master: Mutex<Box<dyn MasterPty + Send>>,
    _child: Mutex<Box<dyn portable_pty::Child + Send>>,
    last_used: Mutex<Instant>,
    busy: Mutex<bool>,
}

#[derive(Deserialize)]
struct TgResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}
#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Message>,
    callback_query: Option<Callback>,
}
#[derive(Deserialize)]
struct Message {
    message_id: i64,
    chat: Chat,
    from: Option<User>,
    text: Option<String>,
}
#[derive(Deserialize)]
struct Chat {
    id: i64,
}
#[derive(Deserialize)]
struct User {
    id: i64,
}
#[derive(Deserialize)]
struct Callback {
    id: String,
    from: User,
    message: Option<Message>,
    data: Option<String>,
}

impl App {
    async fn api(&self, method: &str, body: Value) -> Result<Value> {
        let url = format!("https://api.telegram.org/bot{}/{}", self.token, method);
        let response = self.http.post(url).json(&body).send().await.context("Telegram request failed")?;
        let status = response.status();
        let parsed: TgResponse<Value> = response.json().await.context("Invalid Telegram response")?;
        if !status.is_success() || !parsed.ok {
            return Err(anyhow!("Telegram API error: {}", parsed.description.unwrap_or_else(|| status.to_string())));
        }
        Ok(parsed.result.unwrap_or(Value::Null))
    }

    async fn send(&self, chat: i64, text: &str, keyboard: bool) -> Result<i64> {
        let mut body = json!({"chat_id": chat, "text": text, "disable_web_page_preview": true});
        if keyboard {
            body["reply_markup"] = control_keyboard();
        }
        let result = self.api("sendMessage", body).await?;
        Ok(result.get("message_id").and_then(Value::as_i64).unwrap_or_default())
    }

    async fn delete_user_message(&self, chat_id: i64, message_id: i64) {
        // Telegram allows bots to delete messages in private chats (subject to its time limit).
        // Deletion is best-effort: a failure must never prevent command execution.
        if let Err(error) = self.api(
            "deleteMessage",
            json!({"chat_id": chat_id, "message_id": message_id}),
        ).await {
            warn!(chat_id, message_id, error = %error, "could not delete user's command message");
        }
    }

    async fn edit_terminal(&self, session: &Session, status: Option<&str>) -> Result<()> {
        let message_id = *session.terminal_message_id.lock().unwrap();
        let Some(message_id) = message_id else { return Ok(()); };

        let mut display = session.transcript.lock().unwrap().clone();
        display.push_str(&session.output.lock().unwrap());
        if let Some(status) = status {
            display.push_str("\n");
            display.push_str(status);
        }
        if display.trim().is_empty() {
            display = "AMO terminal ready\nAMO_PROMPT$ ".to_string();
        }
        display = tail_chars(&display, MAX_TG_TEXT);
        let html = format!("<pre>{}</pre>", html_escape(&display));
        self.api(
            "editMessageText",
            json!({
                "chat_id": session.chat_id,
                "message_id": message_id,
                "text": html,
                "parse_mode": "HTML",
                "disable_web_page_preview": true,
                "reply_markup": control_keyboard()
            }),
        ).await?;
        Ok(())
    }

    async fn answer_cb(&self, id: &str, text: &str) {
        let _ = self.api("answerCallbackQuery", json!({"callback_query_id": id, "text": text})).await;
    }

    fn allowed(&self, id: i64) -> bool {
        self.allowed.contains(&id)
    }

    async fn session(&self, uid: i64, chat_id: i64) -> Result<Arc<Session>> {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get(&uid) {
            *session.last_used.lock().unwrap() = Instant::now();
            return Ok(session.clone());
        }
        let session = create_session(chat_id)?;
        sessions.insert(uid, session.clone());
        Ok(session)
    }

    async fn drop_session(&self, uid: i64) -> Option<Arc<Session>> {
        self.sessions.lock().await.remove(&uid)
    }

    async fn handle_message(&self, message: Message) -> Result<()> {
        let uid = match message.from { Some(user) => user.id, None => return Ok(()) };
        if !self.allowed(uid) {
            warn!(user_id = uid, "unauthorized Telegram user");
            return Ok(());
        }
        let chat = message.chat.id;
        let message_id = message.message_id;
        let text = message.text.unwrap_or_default();
        let trimmed = text.trim();

        // Keep the chat clean: remove the user's command after capturing its contents.
        // This is intentionally best-effort so a Telegram permission/API issue does not
        // stop the terminal from receiving the command.
        self.delete_user_message(chat, message_id).await;

        match trimmed {
            "/start" | "/help" => {
                self.send(chat, "amo-telegram terminal\n/terminal - open terminal\n/new - restart shell\n/status - session status\n/cancel - send Ctrl+C\n/clear - clear terminal history\n/exit - close shell\n\nSend commands directly. The terminal screen is edited in-place.", true).await?;
            }
            "/terminal" | "/new" => {
                if let Some(old) = self.drop_session(uid).await {
                    let _ = self.api("editMessageText", json!({"chat_id": old.chat_id, "message_id": *old.terminal_message_id.lock().unwrap(), "text": "<pre>Session closed.</pre>", "parse_mode": "HTML"})).await;
                }
                let session = self.session(uid, chat).await?;
                let message_id = self.send(chat, "Connecting to Bash PTY...", true).await?;
                *session.terminal_message_id.lock().unwrap() = Some(message_id);
                sleep(Duration::from_millis(250)).await;
                self.edit_terminal(&session, Some("\n[PTY CONNECTED]")).await?;
            }
            "/exit" => {
                if let Some(session) = self.drop_session(uid).await {
                    if let Some(message_id) = *session.terminal_message_id.lock().unwrap() {
                        let _ = self.api("editMessageText", json!({"chat_id": chat, "message_id": message_id, "text": "<pre>Session closed.</pre>"})).await;
                    }
                } else {
                    self.send(chat, "No active terminal session.", false).await?;
                }
            }
            "/status" => {
                let sessions = self.sessions.lock().await;
                let message = if sessions.contains_key(&uid) { "PTY session active." } else { "No active session. Use /terminal." };
                self.send(chat, message, true).await?;
            }
            "/cancel" => {
                if let Some(session) = self.sessions.lock().await.get(&uid).cloned() {
                    let mut writer = session.writer.lock().unwrap();
                    writer.write_all(&[3])?;
                    writer.flush()?;
                    drop(writer);
                    self.edit_terminal(&session, Some("[CTRL+C SENT]")).await?;
                } else {
                    self.send(chat, "No active session.", false).await?;
                }
            }
            "/clear" => {
                if let Some(session) = self.sessions.lock().await.get(&uid).cloned() {
                    session.transcript.lock().unwrap().clear();
                    session.output.lock().unwrap().clear();
                    self.edit_terminal(&session, None).await?;
                }
            }
            _ => {
                if trimmed.is_empty() { return Ok(()); }
                let session = self.session(uid, chat).await?;
                if session.terminal_message_id.lock().unwrap().is_none() {
                    let message_id = self.send(chat, "Connecting to Bash PTY...", true).await?;
                    *session.terminal_message_id.lock().unwrap() = Some(message_id);
                }
                {
                    let mut busy = session.busy.lock().unwrap();
                    if *busy {
                        self.edit_terminal(&session, Some("[BUSY: use /cancel]")).await?;
                        return Ok(());
                    }
                    *busy = true;
                }
                *session.last_used.lock().unwrap() = Instant::now();
                session.output.lock().unwrap().clear();
                {
                    let mut writer = session.writer.lock().unwrap();
                    writer.write_all(text.as_bytes())?;
                    writer.write_all(b"\n")?;
                    writer.flush()?;
                }

                let timeout = timeout_from_command(trimmed);
                let deadline = Instant::now() + Duration::from_secs(timeout);
                let mut previous = String::new();
                let mut stable = 0;
                let mut last_edit = Instant::now();
                let mut timed_out = false;
                loop {
                    sleep(Duration::from_millis(250)).await;
                    let current = session.output.lock().unwrap().clone();
                    if current == previous { stable += 1; } else { stable = 0; previous = current; }
                    if last_edit.elapsed() >= Duration::from_millis(900) {
                        let _ = self.edit_terminal(&session, Some("[RUNNING]")).await;
                        last_edit = Instant::now();
                    }
                    if stable >= 5 { break; }
                    if Instant::now() >= deadline {
                        let mut writer = session.writer.lock().unwrap();
                        let _ = writer.write_all(&[3]);
                        let _ = writer.flush();
                        timed_out = true;
                        break;
                    }
                }
                *session.busy.lock().unwrap() = false;
                let output = session.output.lock().unwrap().clone();
                let clean = strip_ansi(&output);
                {
                    let mut transcript = session.transcript.lock().unwrap();
                    transcript.push_str(&clean);
                    if !transcript.ends_with('\n') { transcript.push('\n'); }
                    if timed_out { transcript.push_str("[TIMEOUT: Ctrl+C sent]\n"); }
                }
                session.output.lock().unwrap().clear();
                self.edit_terminal(&session, None).await?;
            }
        }
        Ok(())
    }
}

fn timeout_from_command(command: &str) -> u64 {
    if let Some(value) = command.strip_prefix("/timeout ") {
        value.trim().parse::<u64>().unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT)
    } else {
        DEFAULT_TIMEOUT
    }
}

fn create_session(chat_id: i64) -> Result<Arc<Session>> {
    let pty = native_pty_system();
    let pair = pty.openpty(PtySize { rows: 32, cols: 100, pixel_width: 0, pixel_height: 0 })?;
    let mut command = CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    command.env("TERM", "xterm-256color");
    command.env("PS1", "AMO_PROMPT$ ");
    command.env("HISTCONTROL", "ignoreboth");
    let child = pair.slave.spawn_command(command)?;
    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    let output = Arc::new(Mutex::new(String::new()));
    let reader_output = output.clone();
    thread::Builder::new().name("amo-pty-reader".into()).spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let text = String::from_utf8_lossy(&buffer[..count]);
                    let mut output = reader_output.lock().unwrap();
                    output.push_str(&text);
                    if output.len() > 100_000 {
                        let drain = output.len() - 80_000;
                        output.drain(..drain);
                    }
                }
                Err(_) => break,
            }
        }
    })?;
    Ok(Arc::new(Session {
        writer: Mutex::new(writer),
        output,
        transcript: Mutex::new(String::new()),
        terminal_message_id: Mutex::new(None),
        chat_id,
        _master: Mutex::new(pair.master),
        _child: Mutex::new(child),
        last_used: Mutex::new(Instant::now()),
        busy: Mutex::new(false),
    }))
}

fn control_keyboard() -> Value {
    json!({"inline_keyboard":[
        [{"text":"CTRL+C","callback_data":"key:3"},{"text":"CTRL+D","callback_data":"key:4"},{"text":"CTRL+Z","callback_data":"key:26"},{"text":"ESC","callback_data":"key:27"}],
        [{"text":"CTRL+L","callback_data":"key:12"},{"text":"CTRL+A","callback_data":"key:1"},{"text":"CTRL+E","callback_data":"key:5"},{"text":"TAB","callback_data":"key:9"}],
        [{"text":"CTRL+U","callback_data":"key:21"},{"text":"CTRL+K","callback_data":"key:11"},{"text":"↑","callback_data":"key:up"},{"text":"↓","callback_data":"key:down"}],
        [{"text":"←","callback_data":"key:left"},{"text":"→","callback_data":"key:right"},{"text":"/cancel","callback_data":"cancel"},{"text":"/exit","callback_data":"exit"}]
    ]})
}

fn handle_key_bytes(key: &str) -> Vec<u8> {
    match key {
        "up" => b"\x1b[A".to_vec(),
        "down" => b"\x1b[B".to_vec(),
        "left" => b"\x1b[D".to_vec(),
        "right" => b"\x1b[C".to_vec(),
        _ => vec![key.parse::<u8>().unwrap_or(0)],
    }
}

fn strip_ansi(input: &str) -> String {
    let mut output = String::new();
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if let Some(next) = chars.next() {
                if next == '[' {
                    while let Some(c) = chars.next() {
                        if ('@'..='~').contains(&c) { break; }
                    }
                } else if next == ']' {
                    while let Some(c) = chars.next() {
                        if c == '\x07' { break; }
                        if c == '\x1b' && chars.peek() == Some(&'\\') { chars.next(); break; }
                    }
                }
            }
            continue;
        }
        if ch == '\r' { continue; }
        if ch == '\0' { continue; }
        output.push(ch);
    }
    output
}

fn html_escape(input: &str) -> String {
    input.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn tail_chars(input: &str, max_chars: usize) -> String {
    let count = input.chars().count();
    if count <= max_chars { return input.to_string(); }
    input.chars().skip(count - max_chars).collect()
}

async fn handle_callback(app: &App, callback: Callback) -> Result<()> {
    app.answer_cb(&callback.id, "OK").await;
    if !app.allowed(callback.from.id) { return Ok(()); }
    let data = callback.data.unwrap_or_default();
    let uid = callback.from.id;
    if data == "cancel" {
        if let Some(session) = app.sessions.lock().await.get(&uid).cloned() {
            let mut writer = session.writer.lock().unwrap();
            writer.write_all(&[3])?;
            writer.flush()?;
            drop(writer);
            app.edit_terminal(&session, Some("[CTRL+C SENT]")).await?;
        }
        return Ok(());
    }
    if data == "exit" {
        if let Some(session) = app.drop_session(uid).await {
            if let Some(message_id) = *session.terminal_message_id.lock().unwrap() {
                let _ = app.api("editMessageText", json!({"chat_id": session.chat_id, "message_id": message_id, "text": "<pre>Session closed.</pre>", "parse_mode": "HTML"})).await;
            }
        }
        return Ok(());
    }
    if let Some(key) = data.strip_prefix("key:") {
        if let Some(session) = app.sessions.lock().await.get(&uid).cloned() {
            let bytes = handle_key_bytes(key);
            let mut writer = session.writer.lock().unwrap();
            writer.write_all(&bytes)?;
            writer.flush()?;
            drop(writer);
            app.edit_terminal(&session, None).await?;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt().with_env_filter(env::var("RUST_LOG").unwrap_or_else(|_| "info".into())).init();
    let token = env::var("BOT_TOKEN").context("BOT_TOKEN missing")?;
    let proxy = env::var("SOCKS5_PROXY").context("SOCKS5_PROXY missing (example socks5h://127.0.0.1:1080)")?;
    let allowed_ids = env::var("ALLOWED_USER_IDS").context("ALLOWED_USER_IDS missing")?
        .split(',').filter_map(|value| value.trim().parse().ok()).collect::<Vec<i64>>();
    if allowed_ids.is_empty() { return Err(anyhow!("ALLOWED_USER_IDS must contain at least one numeric Telegram user ID")); }
    let proxy = Proxy::all(proxy)?;
    let http = Client::builder().proxy(proxy).connect_timeout(Duration::from_secs(15)).timeout(Duration::from_secs(40)).build()?;
    let app = App { http, token, allowed: Arc::new(allowed_ids), sessions: Arc::new(AsyncMutex::new(HashMap::new())) };
    info!("amo-telegram started");
    let mut offset = 0i64;
    loop {
        match app.api("getUpdates", json!({"offset": offset, "timeout": 25, "allowed_updates": ["message", "callback_query"]})).await {
            Ok(value) => {
                if let Some(updates) = value.as_array() {
                    for item in updates {
                        if let Ok(update) = serde_json::from_value::<Update>(item.clone()) {
                            offset = update.update_id + 1;
                            if let Some(message) = update.message {
                                if let Err(error) = app.handle_message(message).await { error!(error = %error, "message handler failed"); }
                            }
                            if let Some(callback) = update.callback_query {
                                if let Err(error) = handle_callback(&app, callback).await { error!(error = %error, "callback handler failed"); }
                            }
                        }
                    }
                }
            }
            Err(error) => { warn!(error = %error, "poll failed; retrying"); sleep(Duration::from_secs(3)).await; }
        }
        let mut sessions = app.sessions.lock().await;
        sessions.retain(|_, session| Instant::now().duration_since(*session.last_used.lock().unwrap()) < IDLE_TTL);
    }
}

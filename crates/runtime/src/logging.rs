//! Structured rotating JSONL file logger + compact stderr output with strict redaction.
use serde_json::{Map, Value};
use silian_protocol::AdminLogQuery;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};

#[derive(Clone, Debug)]
pub struct LoggingInitConfig {
    pub dir: Option<PathBuf>,
    pub level: String,
    pub max_file_bytes: u64,
    pub max_files: usize,
    pub wire_debug: bool,
}

impl Default for LoggingInitConfig {
    fn default() -> Self {
        Self {
            dir: None,
            level: "info".into(),
            max_file_bytes: 20 * 1024 * 1024,
            max_files: 7,
            wire_debug: false,
        }
    }
}

fn parse_level(raw: &str) -> Level {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trace" => Level::TRACE,
        "debug" => Level::DEBUG,
        "warn" | "warning" => Level::WARN,
        "error" => Level::ERROR,
        _ => Level::INFO,
    }
}

fn level_rank(l: &Level) -> u8 {
    match *l {
        Level::ERROR => 1,
        Level::WARN => 2,
        Level::INFO => 3,
        Level::DEBUG => 4,
        Level::TRACE => 5,
    }
}

fn rank_to_level_str(rank: u8) -> &'static str {
    match rank {
        1 => "error",
        2 => "warn",
        4 => "debug",
        5 => "trace",
        _ => "info",
    }
}

static RUNTIME_LEVEL_RANK: AtomicU8 = AtomicU8::new(3); // INFO
static RUNTIME_WIRE_DEBUG: AtomicBool = AtomicBool::new(false);
static WIRE_DEBUG_META: OnceLock<Mutex<Option<(PathBuf, u64, usize)>>> = OnceLock::new();

/// Record the startup-locked log directory & rotation bounds for `model-wire.jsonl`
/// if not already initialized via `init_logging`.
pub fn set_wire_debug_dir_if_unset(dir: Option<&Path>, max_file_bytes: u64, max_files: usize) {
    let Some(dir) = dir else {
        return;
    };
    let lock = WIRE_DEBUG_META.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock()
        && guard.is_none()
    {
        *guard = Some((dir.join("model-wire.jsonl"), max_file_bytes, max_files));
    }
}

/// Atomically hot-switch the active tracing default level and `wire_debug` toggle without restart.
pub fn update_runtime_logging(level: &str, wire_debug: bool) {
    let parsed = parse_level(level);
    RUNTIME_LEVEL_RANK.store(level_rank(&parsed), Ordering::SeqCst);
    RUNTIME_WIRE_DEBUG.store(wire_debug, Ordering::SeqCst);
    let meta = WIRE_DEBUG_META
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if wire_debug {
        if let Some((path, max_bytes, max_files)) = meta {
            silian_model::configure_wire_debug(Some(path), max_bytes, max_files);
        }
    } else {
        silian_model::configure_wire_debug(None, 0, 1);
    }
}

/// Return the currently active runtime `(level, wire_debug)` pair.
pub fn current_runtime_logging() -> (String, bool) {
    let lvl = rank_to_level_str(RUNTIME_LEVEL_RANK.load(Ordering::SeqCst)).to_owned();
    let wd = RUNTIME_WIRE_DEBUG.load(Ordering::SeqCst);
    (lvl, wd)
}

fn is_non_secret_token_metric_key(low: &str) -> bool {
    matches!(
        low,
        "prompt_tokens"
            | "completion_tokens"
            | "total_tokens"
            | "input_tokens"
            | "output_tokens"
            | "cached_tokens"
            | "reasoning_tokens"
            | "max_tokens"
            | "max_output_tokens"
            | "max_context_tokens"
            | "max_completion_tokens"
            | "estimated_input_tokens"
            | "token_count"
    )
}

fn is_sensitive_key(key: &str) -> bool {
    let low = key.to_ascii_lowercase();
    if is_non_secret_token_metric_key(&low) {
        return false;
    }
    low.contains("api_key")
        || low.contains("token")
        || low.contains("authorization")
        || low.contains("cookie")
        || low.contains("secret")
        || low.contains("password")
}

fn sanitize_string_value(val: &str) -> String {
    let low = val.to_ascii_lowercase();
    if low.contains("bearer ")
        || low.contains("sk-")
        || low.contains("silian_admin_token")
        || low.contains("silian_onebot_token")
    {
        "[REDACTED]".into()
    } else {
        val.to_owned()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Thread-safe rotating JSONL file writer (`0600` permissions on Unix).
pub struct RotatingJsonlWriter {
    path: PathBuf,
    max_file_bytes: u64,
    max_files: usize,
    lock: Mutex<()>,
}

impl RotatingJsonlWriter {
    pub fn new(path: PathBuf, max_file_bytes: u64, max_files: usize) -> std::io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        Ok(Self {
            path,
            max_file_bytes: max_file_bytes.max(1024),
            max_files: max_files.clamp(1, 30),
            lock: Mutex::new(()),
        })
    }

    pub fn write_line(&self, line: &str) -> std::io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let incoming = (line.len() + 1) as u64;
        if let Ok(meta) = fs::metadata(&self.path)
            && meta.len().saturating_add(incoming) > self.max_file_bytes
        {
            self.rotate_locked();
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        writeln!(file, "{line}")?;
        Ok(())
    }

    fn rotate_locked(&self) {
        let oldest = PathBuf::from(format!("{}.{}", self.path.display(), self.max_files));
        let _ = fs::remove_file(&oldest);
        for idx in (1..self.max_files).rev() {
            let src = PathBuf::from(format!("{}.{}", self.path.display(), idx));
            let dst = PathBuf::from(format!("{}.{}", self.path.display(), idx + 1));
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        let first = PathBuf::from(format!("{}.1", self.path.display()));
        if self.path.exists() {
            let _ = fs::rename(&self.path, &first);
        }
    }
}

struct JsonFieldVisitor {
    message: Option<String>,
    fields: Map<String, Value>,
}

impl JsonFieldVisitor {
    fn new() -> Self {
        Self {
            message: None,
            fields: Map::new(),
        }
    }

    fn record_entry(&mut self, name: &str, val: Value) {
        if is_sensitive_key(name) {
            self.fields
                .insert(name.to_owned(), Value::String("[REDACTED]".into()));
            return;
        }
        let clean = match val {
            Value::String(s) => Value::String(sanitize_string_value(&s)),
            other => other,
        };
        if name == "message" {
            self.message = clean.as_str().map(str::to_owned);
        } else {
            self.fields.insert(name.to_owned(), clean);
        }
    }
}

impl Visit for JsonFieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let s = format!("{value:?}");
        let trimmed = s
            .strip_prefix('"')
            .and_then(|x| x.strip_suffix('"'))
            .unwrap_or(&s);
        self.record_entry(field.name(), Value::String(trimmed.to_owned()));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_entry(field.name(), Value::String(value.to_owned()));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_entry(field.name(), Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_entry(field.name(), Value::Number(value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_entry(field.name(), Value::Bool(value));
    }
}

struct FilterSpec {
    default_level: Level,
    targets: BTreeMap<String, Level>,
}

impl FilterSpec {
    fn parse(default_level: &str, rust_log: Option<&str>) -> Self {
        let mut spec = Self {
            default_level: parse_level(default_level),
            targets: BTreeMap::new(),
        };
        if let Some(raw) = rust_log {
            for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if let Some((target, lvl)) = part.split_once('=') {
                    spec.targets
                        .insert(target.trim().to_owned(), parse_level(lvl));
                } else {
                    spec.default_level = parse_level(part);
                }
            }
        }
        spec
    }

    fn allows(&self, target: &str, level: &Level) -> bool {
        let mut effective_rank = RUNTIME_LEVEL_RANK.load(Ordering::Relaxed);
        if effective_rank == 0 {
            effective_rank = level_rank(&self.default_level);
        }
        let mut best_len = 0usize;
        for (prefix, lvl) in &self.targets {
            if target.starts_with(prefix) && prefix.len() > best_len {
                effective_rank = level_rank(lvl);
                best_len = prefix.len();
            }
        }
        level_rank(level) <= effective_rank
    }
}

pub struct SilianSubscriber {
    filter: FilterSpec,
    writer: Option<Arc<RotatingJsonlWriter>>,
    next_span_id: AtomicU64,
}

impl SilianSubscriber {
    pub fn new(
        level: &str,
        rust_log: Option<&str>,
        writer: Option<Arc<RotatingJsonlWriter>>,
    ) -> Self {
        Self {
            filter: FilterSpec::parse(level, rust_log),
            writer,
            next_span_id: AtomicU64::new(1),
        }
    }
}

impl Subscriber for SilianSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.filter.allows(metadata.target(), metadata.level())
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_span_id.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}
    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        if !self.filter.allows(meta.target(), meta.level()) {
            return;
        }
        let mut visitor = JsonFieldVisitor::new();
        event.record(&mut visitor);
        let ts = now_ms();
        let level_str = meta.level().as_str();
        let target = meta.target();
        let message = visitor.message.unwrap_or_default();

        // Compact human-readable line to stderr for journald.
        let mut kv_parts = Vec::with_capacity(visitor.fields.len());
        for (k, v) in &visitor.fields {
            kv_parts.push(format!("{k}={v}"));
        }
        if kv_parts.is_empty() {
            eprintln!("[{ts}] {level_str} {target}: {message}");
        } else {
            eprintln!(
                "[{ts}] {level_str} {target}: {message} {}",
                kv_parts.join(" ")
            );
        }

        // Structured JSONL line to rotating log file.
        if let Some(writer) = &self.writer {
            let mut obj = Map::new();
            obj.insert("ts".into(), Value::Number(ts.into()));
            obj.insert("level".into(), Value::String(level_str.to_owned()));
            obj.insert("target".into(), Value::String(target.to_owned()));
            obj.insert("message".into(), Value::String(message));
            for (k, v) in visitor.fields {
                obj.insert(k, v);
            }
            if let Ok(line) = serde_json::to_string(&Value::Object(obj)) {
                let _ = writer.write_line(&line);
            }
        }
    }
}

static LOG_INIT: OnceLock<()> = OnceLock::new();

/// Initialize global tracing subscriber (stderr + optional rotating JSONL file) and optional wire debug logger.
pub fn init_logging(cfg: &LoggingInitConfig) -> std::io::Result<()> {
    let writer = if let Some(dir) = &cfg.dir {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        let log_path = dir.join("silian.log");
        Some(Arc::new(RotatingJsonlWriter::new(
            log_path,
            cfg.max_file_bytes,
            cfg.max_files,
        )?))
    } else {
        None
    };

    if cfg.wire_debug
        && let Some(dir) = &cfg.dir
    {
        silian_model::configure_wire_debug(
            Some(dir.join("model-wire.jsonl")),
            cfg.max_file_bytes,
            cfg.max_files,
        );
    }

    let rust_log = std::env::var("RUST_LOG").ok();
    let subscriber = SilianSubscriber::new(&cfg.level, rust_log.as_deref(), writer);
    let initial_rank = level_rank(&subscriber.filter.default_level);
    RUNTIME_LEVEL_RANK.store(initial_rank, Ordering::SeqCst);
    RUNTIME_WIRE_DEBUG.store(cfg.wire_debug, Ordering::SeqCst);
    if let Some(dir) = &cfg.dir {
        let lock = WIRE_DEBUG_META.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = lock.lock() {
            *guard = Some((
                dir.join("model-wire.jsonl"),
                cfg.max_file_bytes,
                cfg.max_files,
            ));
        }
    }
    let _ = LOG_INIT.get_or_init(|| {
        let _ = tracing::subscriber::set_global_default(subscriber);
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "unknown".into());
            let raw_msg = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            let safe_msg = sanitize_string_value(raw_msg);
            tracing::error!(
                event = "panic",
                location = %location,
                message = %safe_msg,
                "unhandled thread panic captured"
            );
            prev_hook(info);
        }));
    });
    Ok(())
}

/// Read recent structured JSONL log entries from `<log_dir>/silian.log` (and `.1` if needed) with filters.
pub fn read_filtered_logs(log_dir: Option<&Path>, query: &AdminLogQuery) -> Value {
    let Some(dir) = log_dir else {
        return serde_json::json!({ "logs": [], "note": "file logging directory not configured" });
    };
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let level_filter = query
        .level
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_uppercase());
    let module_filter = query
        .module
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let q_filter = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());

    let mut files = vec![dir.join("silian.log")];
    let prev = dir.join("silian.log.1");
    if prev.exists() {
        files.push(prev);
    }
    let mut matched: Vec<Value> = Vec::new();
    for path in files {
        let Ok(f) = File::open(&path) else { continue };
        let reader = BufReader::new(f);
        let lines: Vec<String> = reader.lines().map_while(Result::ok).collect();
        for line in lines.into_iter().rev() {
            if matched.len() >= limit {
                break;
            }
            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(ref lf) = level_filter
                && val
                    .get("level")
                    .and_then(Value::as_str)
                    .map(|s| s.to_ascii_uppercase())
                    .as_deref()
                    != Some(lf.as_str())
            {
                continue;
            }
            if let Some(ref mf) = module_filter
                && !val
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains(mf.as_str())
            {
                continue;
            }
            if let Some(ref qf) = q_filter
                && !line.to_ascii_lowercase().contains(qf.as_str())
            {
                continue;
            }
            matched.push(val);
        }
        if matched.len() >= limit {
            break;
        }
    }
    serde_json::json!({ "logs": matched })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_key_redaction_preserves_token_telemetry_and_blocks_secrets() {
        for allowed in [
            "prompt_tokens",
            "completion_tokens",
            "total_tokens",
            "input_tokens",
            "output_tokens",
            "cached_tokens",
            "reasoning_tokens",
            "max_tokens",
            "max_output_tokens",
            "max_context_tokens",
            "max_completion_tokens",
            "estimated_input_tokens",
            "token_count",
            "PROMPT_TOKENS",
        ] {
            assert!(
                !is_sensitive_key(allowed),
                "telemetry field '{allowed}' must NOT be redacted"
            );
        }

        for secret in [
            "token",
            "api_token",
            "access_token",
            "auth_token",
            "admin_token",
            "session_token",
            "bearer_token",
            "refresh_token",
            "webui_token",
            "bot_token",
            "onebot_token",
            "auth_tokens",
            "api_key",
            "x_api_key",
            "secret",
            "client_secret",
            "password",
            "cookie",
            "authorization",
            "prompt_tokens_secret",
        ] {
            assert!(
                is_sensitive_key(secret),
                "sensitive field '{secret}' MUST be redacted"
            );
        }
    }

    #[test]
    fn subscriber_keeps_token_usage_visible_while_redacting_secret_tokens_and_values() {
        let dir = std::env::temp_dir().join(format!(
            "silian-logging-unit-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let log_path = dir.join("silian.log");
        let Ok(writer) = RotatingJsonlWriter::new(log_path.clone(), 64 * 1024, 2) else {
            return;
        };
        let sub = SilianSubscriber::new("info", None, Some(Arc::new(writer)));
        let prompt_tok = Some(1420u64);
        let completion_tok = Some(88u64);

        tracing::subscriber::with_default(sub, || {
            tracing::info!(
                prompt_tokens = ?prompt_tok,
                completion_tokens = ?completion_tok,
                total_tokens = 1508u64,
                max_output_tokens = 1024u32,
                max_context_tokens = 32768u32,
                estimated_input_tokens = 1350u32,
                cached_tokens = 600u64,
                reasoning_tokens = 42u64,
                token = "tok-plain-secret",
                api_token = "tok-api-secret",
                access_token = "tok-access-secret",
                admin_token = "tok-admin-secret",
                refresh_token = "tok-refresh-secret",
                bot_token = "tok-bot-secret",
                api_key = "sk-live-secret-1234",
                authorization = "Bearer top-secret-bearer",
                note = "Bearer inline-bearer-leak",
                "role call completed"
            );
        });

        let raw = fs::read_to_string(&log_path).unwrap_or_default();
        let entry: Value = serde_json::from_str(raw.trim()).unwrap_or(Value::Null);
        assert_eq!(
            entry.get("prompt_tokens"),
            Some(&Value::String("Some(1420)".into()))
        );
        assert_eq!(
            entry.get("completion_tokens"),
            Some(&Value::String("Some(88)".into()))
        );
        assert_eq!(entry.get("total_tokens"), Some(&Value::Number(1508.into())));
        assert_eq!(
            entry.get("max_output_tokens"),
            Some(&Value::Number(1024.into()))
        );
        assert_eq!(
            entry.get("max_context_tokens"),
            Some(&Value::Number(32768.into()))
        );
        assert_eq!(
            entry.get("estimated_input_tokens"),
            Some(&Value::Number(1350.into()))
        );
        assert_eq!(entry.get("cached_tokens"), Some(&Value::Number(600.into())));
        assert_eq!(
            entry.get("reasoning_tokens"),
            Some(&Value::Number(42.into()))
        );

        for secret_key in [
            "token",
            "api_token",
            "access_token",
            "admin_token",
            "refresh_token",
            "bot_token",
            "api_key",
            "authorization",
            "note",
        ] {
            assert_eq!(
                entry.get(secret_key),
                Some(&Value::String("[REDACTED]".into())),
                "field {secret_key} must be redacted"
            );
        }
        assert!(!raw.contains("tok-plain-secret"));
        assert!(!raw.contains("sk-live-secret-1234"));
        assert!(!raw.contains("inline-bearer-leak"));

        let _ = fs::remove_dir_all(dir);
    }
}

use std::io::IsTerminal;

use mr_core::config::Config;
use mr_core::model::{Combo, Provider};
use mr_core::secret::looks_like_a_credential;
use serde::Serialize;

pub const DEFAULT_RELAY_URL: &str = "http://127.0.0.1:20900";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Success = 0,
    Failure = 1,
    Usage = 2,
    Validation = 3,
    NotFound = 4,
}

impl Exit {
    pub const fn code(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone)]
pub struct CliError {
    pub exit: Exit,
    pub message: String,
    pub details: Vec<String>,
}

impl CliError {
    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::Failure,
            message: message.into(),
            details: Vec::new(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::Usage,
            message: message.into(),
            details: Vec::new(),
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::Validation,
            message: message.into(),
            details: Vec::new(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::NotFound,
            message: message.into(),
            details: Vec::new(),
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.details.push(detail.into());
        self
    }

    pub fn with_details(mut self, details: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.details.extend(details.into_iter().map(Into::into));
        self
    }

    pub fn render(&self) -> String {
        let mut out = format!("error: {}", self.message);
        for detail in &self.details {
            out.push_str("\n  ");
            out.push_str(detail);
        }
        out
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render())
    }
}

impl From<mr_core::Error> for CliError {
    fn from(e: mr_core::Error) -> Self {
        use mr_core::Error;
        let (exit, message) = match &e {
            Error::NotFound(what) => (Exit::NotFound, what.clone()),
            Error::Config(_) => (Exit::Validation, bare(e.to_string(), "config error: ")),
            Error::Json(_) | Error::Toml(_) => (Exit::Validation, e.to_string()),
            other => (Exit::Failure, other.to_string()),
        };
        CliError {
            exit,
            message,
            details: Vec::new(),
        }
    }
}

fn bare(full: String, prefix: &str) -> String {
    full.strip_prefix(prefix).map(str::to_owned).unwrap_or(full)
}

pub fn use_color() -> bool {
    std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
}

pub fn paint(enabled: bool, code: &str, text: &str) -> String {
    if enabled {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub fn mask(secret: &str) -> String {
    const MASKED: &str = "••••";
    if secret.is_empty() || !secret.is_ascii() || secret.len() <= 8 {
        return MASKED.to_owned();
    }
    format!("{}…{}", &secret[..3], &secret[secret.len() - 4..])
}

pub fn confirm_secret(secret: &str, _label: &str) -> String {
    format!("stored: {}", mask(secret))
}

pub fn redact_text(text: &str) -> String {
    const DELIMS: [char; 9] = [' ', '\t', '\n', '\r', '"', '\'', '=', ',', ';'];
    let text: std::borrow::Cow<'_, str> = if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        std::borrow::Cow::Owned(
            text.chars()
                .filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let mut out = String::with_capacity(text.len());
    for chunk in text.split_inclusive(|c: char| DELIMS.contains(&c)) {
        let cut = chunk
            .char_indices()
            .rev()
            .find(|(_, c)| !DELIMS.contains(c))
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        let (core, tail) = chunk.split_at(cut);
        if looks_like_a_credential(core) {
            out.push_str(&mask(core));
        } else {
            out.push_str(core);
        }
        out.push_str(tail);
    }
    out
}

#[derive(Debug, Default)]
pub struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new<S: Into<String>>(headers: impl IntoIterator<Item = S>) -> Self {
        Self {
            headers: headers.into_iter().map(Into::into).collect(),
            rows: Vec::new(),
        }
    }

    pub fn row<S: Into<String>>(&mut self, cells: impl IntoIterator<Item = S>) -> &mut Self {
        self.rows.push(cells.into_iter().map(Into::into).collect());
        self
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn render(&self) -> String {
        let cols = self
            .headers
            .len()
            .max(self.rows.iter().map(Vec::len).max().unwrap_or(0))
            .max(1);
        let mut widths: Vec<usize> = self.headers.iter().map(|h| h.chars().count()).collect();
        widths.resize(cols, 6);
        for row in &self.rows {
            for (i, cell) in row.iter().enumerate().take(cols) {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
        let border = |l: &str, m: &str, r: &str| -> String {
            let mut s = String::from(l);
            for (i, w) in widths.iter().enumerate() {
                if i > 0 {
                    s.push_str(m);
                }
                for _ in 0..w + 2 {
                    s.push('─');
                }
            }
            s.push_str(r);
            s.push('\n');
            s
        };
        let cells_line = |cells: &[String]| -> String {
            let mut s = String::from("│");
            for (i, w) in widths.iter().enumerate() {
                let cell = cells.get(i).map(String::as_str).unwrap_or("");
                s.push(' ');
                s.push_str(cell);
                for _ in 0..w.saturating_sub(cell.chars().count()) {
                    s.push(' ');
                }
                s.push(' ');
                if i + 1 < cols {
                    s.push('│');
                }
            }
            s.push_str("│\n");
            s
        };
        let mut out = String::new();
        out.push_str(&border("┌", "┬", "┐"));
        out.push_str(&cells_line(&self.headers));
        out.push_str(&border("├", "┼", "┤"));
        if self.rows.is_empty() {
            let none: Vec<String> = vec!["(none)".to_owned()];
            out.push_str(&cells_line(&none));
        }
        for row in &self.rows {
            out.push_str(&cells_line(row));
        }
        out.push_str(&border("└", "┴", "┘"));
        out
    }

    pub fn print(&self) {
        print!("{}", self.render());
    }
}

pub fn parse_choice<T, F>(
    what: &str,
    raw: &str,
    choices: &[String],
    permissive: F,
) -> Result<T, CliError>
where
    T: serde::de::DeserializeOwned,
    F: FnOnce(&str) -> Option<T>,
{
    let norm = raw.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    if let Ok(quoted) = serde_json::to_string(&norm) {
        if let Ok(v) = serde_json::from_str::<T>(&quoted) {
            return Ok(v);
        }
    }
    if let Some(v) = permissive(&norm) {
        return Ok(v);
    }
    Err(CliError::usage(format!(
        "invalid {what} `{raw}`: expected one of {}",
        choices.join(", ")
    )))
}

pub fn serde_label<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "<unknown>".to_owned())
}

pub fn all_labels<T: Serialize>(all: &[T]) -> Vec<String> {
    all.iter().map(serde_label).collect()
}

fn missing_provider_error(cfg: &Config, id: &str) -> CliError {
    let mut e = CliError::not_found(format!("no provider with id `{id}`"));
    if !cfg.providers.is_empty() {
        let ids: Vec<&str> = cfg.providers.iter().map(|p| p.id.as_str()).collect();
        e = e.with_detail(format!("known providers: {}", ids.join(", ")));
    } else {
        e = e.with_detail("no providers are configured yet; try `mr provider list`");
    }
    e
}

pub fn require_provider<'a>(cfg: &'a Config, id: &str) -> Result<&'a Provider, CliError> {
    cfg.provider(id)
        .ok_or_else(|| missing_provider_error(cfg, id))
}

pub fn require_provider_mut<'a>(
    cfg: &'a mut Config,
    id: &str,
) -> Result<&'a mut Provider, CliError> {
    let Some(position) = cfg.providers.iter().position(|p| p.id.as_str() == id) else {
        return Err(missing_provider_error(cfg, id));
    };
    Ok(&mut cfg.providers[position])
}

pub fn require_combo<'a>(cfg: &'a Config, id_or_name: &str) -> Result<&'a Combo, CliError> {
    cfg.combo(id_or_name).ok_or_else(|| {
        let mut e = CliError::not_found(format!("no combo `{id_or_name}`"));
        if !cfg.combos.is_empty() {
            let names: Vec<&str> = cfg.combos.iter().map(|c| c.name.as_str()).collect();
            e = e.with_detail(format!("known combos: {}", names.join(", ")));
        } else {
            e = e.with_detail(
                "no combos exist yet; try `mr combo add <name> --step provider/model`",
            );
        }
        e
    })
}

pub fn configured_relay_url(cfg: &Config) -> Option<String> {
    let host = cfg.relay.host.trim();
    if host.is_empty() || cfg.relay.port == 0 {
        return None;
    }
    Some(format!("http://{host}:{}", cfg.relay.port))
}

pub fn resolve_relay_url(flag: Option<&str>, env: Option<String>, cfg: &Config) -> String {
    if let Some(flag) = flag.map(str::trim).filter(|s| !s.is_empty()) {
        return flag.trim_end_matches('/').to_owned();
    }
    if let Some(env) = env.map(|v| v.trim().to_owned()).filter(|s| !s.is_empty()) {
        return env.trim_end_matches('/').to_owned();
    }
    configured_relay_url(cfg).unwrap_or_else(|| DEFAULT_RELAY_URL.to_owned())
}

pub fn print_json<T: Serialize>(value: &T) -> Result<(), CliError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| CliError::failure(format!("cannot serialise output: {e}")))?;
    println!("{text}");
    Ok(())
}

pub fn say(line: impl AsRef<str>) {
    println!("{}", line.as_ref());
}

pub fn warn(line: impl AsRef<str>) {
    eprintln!("warning: {}", line.as_ref());
}

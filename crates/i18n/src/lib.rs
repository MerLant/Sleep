//! TOML-backed i18n registry.
//!
//! Built-in translation packs live in `crates/i18n/locales/<lang>.toml` and are
//! discovered automatically at build time. Additional or override `.toml` packs
//! can be loaded at runtime via [`load_dir`].
//!
//! Adding a new language requires only creating a new `<lang>.toml` file — no
//! Rust code changes are needed.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::path::Path;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

include!(concat!(env!("OUT_DIR"), "/locales.rs"));

/// Base/fallback language tag.
pub const DEFAULT_LOCALE: &str = "en";

/// Metadata for a registered locale pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocaleInfo {
    pub code: String,
    pub name: String,
}

struct Pack {
    info: LocaleInfo,
    messages: BTreeMap<String, String>,
}

struct Registry {
    packs: BTreeMap<String, Pack>,
    active: String,
    /// Merged `DEFAULT_LOCALE` + `active` catalog for fast plugin snapshots.
    snapshot: Arc<BTreeMap<String, String>>,
}

impl Registry {
    fn new() -> Self {
        let mut reg = Self {
            packs: BTreeMap::new(),
            active: DEFAULT_LOCALE.to_owned(),
            snapshot: Arc::default(),
        };
        for &(code, source) in BUILTIN {
            if let Ok(pack) = parse_pack(code, source) {
                reg.packs.insert(pack.info.code.clone(), pack);
            }
        }
        reg.rebuild_snapshot();
        reg
    }

    fn rebuild_snapshot(&mut self) {
        let mut merged = self
            .packs
            .get(DEFAULT_LOCALE)
            .map(|p| p.messages.clone())
            .unwrap_or_default();
        if self.active != DEFAULT_LOCALE
            && let Some(pack) = self.packs.get(&self.active)
        {
            for (k, v) in &pack.messages {
                merged.insert(k.clone(), v.clone());
            }
        }
        self.snapshot = Arc::new(merged);
    }

    fn resolve(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if self.packs.contains_key(&lower) {
            return Some(lower);
        }
        let primary = trimmed.split(['-', '_', '.', '@']).next()?.to_ascii_lowercase();
        self.packs.contains_key(&primary).then_some(primary)
    }

    fn lookup<'a>(&'a self, locale: &str, key: &'a str) -> &'a str {
        if let Some(value) = self.packs.get(locale).and_then(|p| p.messages.get(key)) {
            return value;
        }
        if locale != DEFAULT_LOCALE
            && let Some(value) = self.packs.get(DEFAULT_LOCALE).and_then(|p| p.messages.get(key))
        {
            return value;
        }
        key
    }
}

static REGISTRY: LazyLock<RwLock<Registry>> = LazyLock::new(|| RwLock::new(Registry::new()));

fn parse_pack(default_code: &str, source: &str) -> Result<Pack, toml::de::Error> {
    let value: toml::Value = toml::from_str(source)?;
    let mut code = default_code.to_ascii_lowercase();
    let mut name = code.clone();
    let mut messages = BTreeMap::new();

    if let Some(table) = value.as_table() {
        if let Some(meta) = table.get("_meta").and_then(toml::Value::as_table) {
            if let Some(c) = meta.get("code").and_then(toml::Value::as_str) {
                code = c.to_ascii_lowercase();
            }
            if let Some(n) = meta.get("name").and_then(toml::Value::as_str) {
                name = n.to_owned();
            }
        }
        flatten(table, "", &mut messages);
    }
    Ok(Pack { info: LocaleInfo { code, name }, messages })
}

fn flatten(table: &toml::map::Map<String, toml::Value>, prefix: &str, out: &mut BTreeMap<String, String>) {
    for (k, v) in table {
        if prefix.is_empty() && k == "_meta" {
            continue;
        }
        let full = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            toml::Value::String(s) => {
                out.insert(full, s.clone());
            }
            toml::Value::Table(sub) => flatten(sub, &full, out),
            _ => {}
        }
    }
}

/// Substitutes `{name}` placeholders in `template`.
pub fn format_args(template: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = template.to_owned();
    for (name, value) in args {
        let placeholder = format!("{{{name}}}");
        if out.contains(&placeholder) {
            out = out.replace(&placeholder, &value.to_string());
        }
    }
    out
}

/// Lists all available locales (English first, then sorted by code).
pub fn available() -> Vec<LocaleInfo> {
    let reg = REGISTRY.read().unwrap_or_else(PoisonError::into_inner);
    let mut list: Vec<_> = reg.packs.values().map(|p| p.info.clone()).collect();
    list.sort_by(|a, b| (a.code != DEFAULT_LOCALE, &a.code).cmp(&(b.code != DEFAULT_LOCALE, &b.code)));
    list
}

/// Active locale code (defaults to `"en"`).
pub fn locale() -> String {
    REGISTRY.read().unwrap_or_else(PoisonError::into_inner).active.clone()
}

/// Sets the active locale if it exists in the registry; otherwise falls back to `"en"`.
/// Returns `true` if the requested locale was found.
pub fn set_locale(code: &str) -> bool {
    let mut reg = REGISTRY.write().unwrap_or_else(PoisonError::into_inner);
    let (resolved, found) = match reg.resolve(code) {
        Some(c) => (c, true),
        None => (DEFAULT_LOCALE.to_owned(), false),
    };
    if reg.active != resolved {
        reg.active = resolved;
        reg.rebuild_snapshot();
    }
    found
}

/// Detects a registered locale from the environment, falling back to `"en"`.
pub fn system_locale() -> String {
    let reg = REGISTRY.read().unwrap_or_else(PoisonError::into_inner);
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(var)
            && let Some(resolved) = reg.resolve(&value)
        {
            return resolved;
        }
    }
    DEFAULT_LOCALE.to_owned()
}

/// Loads or overrides `.toml` locale packs from `dir`. Returns the number of packs loaded.
pub fn load_dir(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    let mut loaded = 0;
    let mut reg = REGISTRY.write().unwrap_or_else(PoisonError::into_inner);
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        let Ok(source) = fs::read_to_string(&path) else { continue };
        if let Ok(pack) = parse_pack(stem, &source) {
            if let Some(existing) = reg.packs.get_mut(&pack.info.code) {
                existing.info.name = pack.info.name;
                existing.messages.extend(pack.messages);
            } else {
                reg.packs.insert(pack.info.code.clone(), pack);
            }
            loaded += 1;
        }
    }
    if loaded > 0 {
        reg.rebuild_snapshot();
    }
    loaded
}

/// Translates `key` in the active locale, falling back to `"en"` and then to `key`.
pub fn t(key: &str) -> String {
    let reg = REGISTRY.read().unwrap_or_else(PoisonError::into_inner);
    reg.lookup(&reg.active, key).to_owned()
}

/// Translates `key` for an explicit `locale`.
pub fn t_for(locale: &str, key: &str) -> String {
    let reg = REGISTRY.read().unwrap_or_else(PoisonError::into_inner);
    let resolved = reg.resolve(locale);
    reg.lookup(resolved.as_deref().unwrap_or(DEFAULT_LOCALE), key).to_owned()
}

/// Translates `key` in the active locale and substitutes `{name}` placeholders.
pub fn tf(key: &str, args: &[(&str, &dyn Display)]) -> String {
    format_args(&t(key), args)
}

/// Translates `key` for an explicit `locale` and substitutes `{name}` placeholders.
pub fn tf_for(locale: &str, key: &str, args: &[(&str, &dyn Display)]) -> String {
    format_args(&t_for(locale, key), args)
}

/// Returns a cheap shared snapshot of the active locale (merged over `"en"`).
pub fn snapshot() -> Arc<BTreeMap<String, String>> {
    REGISTRY.read().unwrap_or_else(PoisonError::into_inner).snapshot.clone()
}

/// Returns all raw messages registered for `locale` (for validation tests).
pub fn messages_of(locale: &str) -> Option<BTreeMap<String, String>> {
    REGISTRY.read().unwrap_or_else(PoisonError::into_inner).packs.get(locale).map(|p| p.messages.clone())
}

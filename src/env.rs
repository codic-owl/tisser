//! Separate private runtime configuration from explicitly public build values.
//! Never mutate the process environment or pass a private map to a renderer.
use anyhow::{Context, Result, ensure};
use minijinja::value::{Enumerator, Object, Value};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
    sync::{Arc, Mutex},
};

pub const PUBLIC_FILE: &str = ".env.public";
pub const PUBLIC_LOCAL_FILE: &str = ".env.public.local";
const MAX_ENV_BYTES: u64 = 1024 * 1024;
const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_PUBLIC_KEYS: usize = 1024;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnvConfig {
    /// Declare public keys whose values may be supplied by deployment environment.
    pub public: Vec<String>,
}
impl EnvConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.public.len() <= MAX_PUBLIC_KEYS && self.public.iter().all(|k| valid_public_key(k)),
            "env.public must contain PUBLIC_ identifiers (at most 1024)"
        );
        ensure!(
            self.public.iter().collect::<BTreeSet<_>>().len() == self.public.len(),
            "duplicate env.public declaration"
        );
        Ok(())
    }
}

fn read_optional(root: &Path, name: &str) -> Result<Option<String>> {
    let path = root.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("inspect {name}")),
    };
    ensure!(
        metadata.file_type().is_file() && metadata.len() <= MAX_ENV_BYTES,
        "{name} must be a regular file no larger than 1 MiB"
    );
    let file = fs::File::open(&path).with_context(|| format!("open {name}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_ENV_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {name}"))?;
    ensure!(bytes.len() as u64 <= MAX_ENV_BYTES, "{name} exceeds 1 MiB");
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| anyhow::anyhow!("{name} must be UTF-8"))
}

/// A server-only value. No Serialize, Display, Deref or automatic conversion
/// into template values. Extract its raw text deliberately for a server API.
///
/// ```compile_fail
/// let secret = tisser::env::SecretString::new("server-only");
/// let public_data = serde_json::json!({"password": secret});
/// ```
#[derive(Clone)]
pub struct SecretString(String);
impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
    pub fn into_secret(self) -> String {
        self.0
    }
}
impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

/// Explicitly load server-only dotenv files into an isolated map. Process
/// values win .env.local, which wins .env. No Debug/Serialize implementation,
/// no template access, and no process-global mutation.
pub struct BackendEnv {
    files: BTreeMap<String, String>,
}
impl BackendEnv {
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        let mut files = BTreeMap::new();
        for name in [".env", ".env.local"] {
            if let Some(text) = read_optional(root.as_ref(), name)? {
                for item in dotenvy::from_read_iter(text.as_bytes()) {
                    // dotenvy's syntax error can include a complete secret line.
                    let (key, value) = item.map_err(|_| {
                        anyhow::anyhow!("invalid syntax in {name} (value redacted)")
                    })?;
                    files.insert(key, value);
                }
            }
        }
        Ok(Self { files })
    }

    /// Preferred typed accessor: not serializable or implicitly printable.
    pub fn get_secret(&self, key: &str) -> Result<Option<SecretString>> {
        self.get(key).map(|value| value.map(SecretString::new))
    }
    pub fn require_secret(&self, key: &str) -> Result<SecretString> {
        self.get_secret(key)?
            .with_context(|| format!("required server environment variable {key} is missing"))
    }

    /// Legacy raw server-only accessor. Prefer get_secret in new code.
    pub fn get(&self, key: &str) -> Result<Option<String>> {
        match std::env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(self.files.get(key).cloned()),
            Err(_) => Err(anyhow::anyhow!("environment value is not valid UTF-8")),
        }
    }

    /// Legacy raw server-only accessor. Prefer require_secret in new code.
    pub fn require(&self, key: &str) -> Result<String> {
        self.get(key)?
            .with_context(|| format!("required server environment variable {key} is missing"))
    }
}

/// A deliberately small, literal dotenv grammar. In public files no shell or
/// dotenv substitution is ever performed. Single quotes allow literal dollar
/// signs; unquoted/double-quoted dollar expressions are rejected.
fn public_values(text: &str, name: &str) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let error = || {
            anyhow::anyhow!(
                "invalid public environment declaration in {name}:{} (value omitted)",
                line_no + 1
            )
        };
        let (key, raw) = line.split_once('=').ok_or_else(error)?;
        let key = key.trim();
        ensure!(
            valid_public_key(key),
            "public environment keys must be PUBLIC_ identifiers in {name}:{}",
            line_no + 1
        );
        let raw = raw.trim();
        let value = if let Some(rest) = raw.strip_prefix('\'') {
            let end = rest.find('\'').ok_or_else(error)?;
            let tail = rest[end + 1..].trim();
            ensure!(
                tail.is_empty() || tail.starts_with('#'),
                "invalid quoted public value in {name}:{}",
                line_no + 1
            );
            rest[..end].to_owned()
        } else if raw.starts_with('"') {
            let mut parser = serde_json::Deserializer::from_str(raw).into_iter::<String>();
            let value = parser.next().ok_or_else(error)?.map_err(|_| error())?;
            let end = parser.byte_offset();
            let tail = raw[end..].trim();
            ensure!(
                (tail.is_empty() || tail.starts_with('#')) && !raw[..end].contains('$'),
                "public interpolation is disabled in {name}:{}",
                line_no + 1
            );
            value
        } else {
            let value = if raw.starts_with('#') {
                ""
            } else {
                raw.char_indices()
                    .find(|(i, c)| *c == '#' && *i > 0 && raw[..*i].ends_with(char::is_whitespace))
                    .map_or(raw, |(i, _)| raw[..i].trim_end())
            };
            ensure!(
                !value.contains('$'),
                "public interpolation is disabled in {name}:{}",
                line_no + 1
            );
            value.to_owned()
        };
        ensure!(
            value.len() <= MAX_VALUE_BYTES && !value.contains('\0'),
            "public value exceeds supported limits in {name}:{}",
            line_no + 1
        );
        ensure!(
            result.insert(key.to_owned(), value).is_none(),
            "duplicate public declaration in {name}:{}",
            line_no + 1
        );
    }
    ensure!(
        result.len() <= MAX_PUBLIC_KEYS,
        "too many public environment keys in {name}"
    );
    Ok(result)
}

fn valid_public_key(key: &str) -> bool {
    key.strip_prefix("PUBLIC_").is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

pub(crate) type EnvDeps = BTreeMap<String, Option<String>>;

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub(crate) struct PublicEnv {
    declared: BTreeSet<String>,
    values: BTreeMap<String, String>,
}
impl PublicEnv {
    pub(crate) fn load(root: &Path, config: &EnvConfig) -> Result<Self> {
        Self::load_with(root, config, |key| match std::env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(anyhow::anyhow!(
                "public deployment value is not valid UTF-8"
            )),
        })
    }
    fn load_with(
        root: &Path,
        config: &EnvConfig,
        lookup: impl Fn(&str) -> Result<Option<String>>,
    ) -> Result<Self> {
        config.validate()?;
        let mut values = read_optional(root, PUBLIC_FILE)?
            .map(|v| public_values(&v, PUBLIC_FILE))
            .transpose()?
            .unwrap_or_default();
        let declared: BTreeSet<String> = config
            .public
            .iter()
            .cloned()
            .chain(values.keys().cloned())
            .collect();
        ensure!(
            declared.len() <= MAX_PUBLIC_KEYS,
            "too many public declarations"
        );
        if let Some(local) = read_optional(root, PUBLIC_LOCAL_FILE)? {
            for (key, value) in public_values(&local, PUBLIC_LOCAL_FILE)? {
                ensure!(
                    declared.contains(&key),
                    "{PUBLIC_LOCAL_FILE} cannot introduce undeclared public keys"
                );
                values.insert(key, value);
            }
        }
        for key in &declared {
            if let Some(value) = lookup(key)? {
                ensure!(
                    value.len() <= MAX_VALUE_BYTES && !value.contains('\0'),
                    "public deployment value exceeds supported limits"
                );
                values.insert(key.clone(), value);
            }
        }
        Ok(Self { declared, values })
    }

    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }
    #[cfg(any(feature = "javascript", test))]
    pub(crate) fn declared(&self, key: &str) -> bool {
        self.declared.contains(key)
    }
    #[cfg(feature = "javascript")]
    pub(crate) fn public_values(&self) -> &BTreeMap<String, String> {
        &self.values
    }
    pub(crate) fn fingerprint(&self, key: &str) -> Option<String> {
        if key.is_empty() {
            // Enumeration/stringification observes the entire public map.
            Some(
                blake3::hash(&serde_json::to_vec(&self.values).expect("public map serialization"))
                    .to_hex()
                    .to_string(),
            )
        } else {
            self.get(key)
                .map(|v| blake3::hash(v.as_bytes()).to_hex().to_string())
        }
    }
    pub(crate) fn matches(&self, deps: &EnvDeps) -> bool {
        deps.iter()
            .all(|(key, hash)| self.fingerprint(key) == *hash)
    }
    pub(crate) fn template(self: &Arc<Self>) -> (Value, Arc<Mutex<BTreeSet<String>>>) {
        let used = Arc::new(Mutex::new(BTreeSet::new()));
        let value = Value::from_object(TrackedPublic {
            public: self.clone(),
            used: used.clone(),
        });
        (value, used)
    }
    pub(crate) fn dependencies(&self, used: &Mutex<BTreeSet<String>>) -> EnvDeps {
        used.lock()
            .expect("public environment dependency lock")
            .iter()
            .map(|k| (k.clone(), self.fingerprint(k)))
            .collect()
    }
}

#[derive(Debug)]
struct TrackedPublic {
    public: Arc<PublicEnv>,
    used: Arc<Mutex<BTreeSet<String>>>,
}
impl Object for TrackedPublic {
    fn get_value_by_str(self: &Arc<Self>, key: &str) -> Option<Value> {
        self.used
            .lock()
            .expect("public environment dependency lock")
            .insert(key.to_owned());
        self.public.get(key).map(Value::from)
    }
    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        self.get_value_by_str(key.as_str()?)
    }
    fn enumerate(self: &Arc<Self>) -> Enumerator {
        self.used
            .lock()
            .expect("public environment dependency lock")
            .insert(String::new());
        let keys: Vec<_> = self
            .public
            .values
            .keys()
            .cloned()
            .map(Value::from)
            .collect();
        Enumerator::Iter(Box::new(keys.into_iter()))
    }
}

/// Root-level environment source files are never exportable. Detect components
/// rather than just extensions, including nested directories.
pub(crate) fn protected_path(path: &str) -> bool {
    path.split(['/', '\\']).any(|part| {
        let part = part.to_ascii_lowercase();
        part == ".env" || part.starts_with(".env.") || part == ".envrc"
    })
}
pub(crate) fn protected_uri(path: &str) -> bool {
    protected_path(&percent_encoding::percent_decode_str(path).decode_utf8_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_declarations_override_without_private_expansion() {
        let t = tempfile::tempdir().unwrap();
        fs::write(
            t.path().join(".env"),
            "PRIVATE_TOKEN=private-test-value\nPUBLIC_PRIVATE_ONLY=private-test-value\n",
        )
        .unwrap();
        fs::write(
            t.path().join(PUBLIC_FILE),
            "PUBLIC_A=default\nPUBLIC_LITERAL='$PRIVATE_TOKEN'\n",
        )
        .unwrap();
        fs::write(t.path().join(PUBLIC_LOCAL_FILE), "PUBLIC_A=local\n").unwrap();
        let env = PublicEnv::load_with(t.path(), &EnvConfig::default(), |k| {
            Ok((k == "PUBLIC_A").then(|| "deploy".to_owned()))
        })
        .unwrap();
        assert_eq!(env.get("PUBLIC_A"), Some("deploy"));
        assert_eq!(env.get("PUBLIC_LITERAL"), Some("$PRIVATE_TOKEN"));
        assert!(!env.declared("PUBLIC_PRIVATE_ONLY"));
        assert!(env.get("PRIVATE_TOKEN").is_none());
        assert_eq!(
            BackendEnv::load(t.path()).unwrap().files["PRIVATE_TOKEN"],
            "private-test-value"
        );
        fs::write(t.path().join(PUBLIC_FILE), "PUBLIC_A=$PRIVATE_TOKEN").unwrap();
        assert!(PublicEnv::load(t.path(), &EnvConfig::default()).is_err());
    }
}

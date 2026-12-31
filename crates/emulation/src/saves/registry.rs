//! The Windows registry backend of the save engine, reading and writing
//! through `heronite_platform::registry`.

use heronite_platform::registry::{self, Hive, KeyTree, TypedValue};
use heronite_saves::engine::registry::{normalize_key_path, RegistryBackend, RegistryData, RegistryHive, RegistryKey, RegistryValue};

/// Reads and writes the Windows registry for the save engine.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowsRegistry;

impl WindowsRegistry {
    pub fn new() -> Self {
        Self
    }
}

fn platform_hive(hive: RegistryHive) -> Hive {
    match hive {
        RegistryHive::CurrentUser => Hive::CurrentUser,
        RegistryHive::LocalMachine => Hive::LocalMachine,
    }
}

fn from_typed(value: TypedValue) -> RegistryData {
    match value {
        TypedValue::Sz(text) => RegistryData::Sz(text),
        TypedValue::ExpandSz(text) => RegistryData::ExpandSz(text),
        TypedValue::MultiSz(items) => RegistryData::MultiSz(items),
        TypedValue::Dword(number) => RegistryData::Dword(number),
        TypedValue::Qword(number) => RegistryData::Qword(number),
        TypedValue::Binary(bytes) => RegistryData::Binary(bytes),
        TypedValue::Other { kind, bytes } => RegistryData::Other { kind, data: bytes },
    }
}

fn to_typed(value: &RegistryData) -> TypedValue {
    match value {
        RegistryData::Sz(text) => TypedValue::Sz(text.clone()),
        RegistryData::ExpandSz(text) => TypedValue::ExpandSz(text.clone()),
        RegistryData::MultiSz(items) => TypedValue::MultiSz(items.clone()),
        RegistryData::Dword(number) => TypedValue::Dword(*number),
        RegistryData::Qword(number) => TypedValue::Qword(*number),
        RegistryData::Binary(bytes) => TypedValue::Binary(bytes.clone()),
        RegistryData::Other { kind, data } => TypedValue::Other { kind: *kind, bytes: data.clone() },
    }
}

impl RegistryBackend for WindowsRegistry {
    fn read_key(&self, hive: RegistryHive, path: &str) -> Result<Option<Vec<RegistryKey>>, String> {
        let norm = normalize_key_path(path).ok_or_else(|| format!("invalid registry key path '{path}'"))?;
        let tree = registry::read_tree(platform_hive(hive), &norm).map_err(|e| format!("reading {}: {e}", hive.display_path(&norm)))?;
        let Some(tree) = tree else { return Ok(None) };
        let mut keys = Vec::with_capacity(tree.len());
        for entry in tree {
            let key_path = if entry.path.is_empty() { norm.clone() } else { format!("{norm}\\{}", entry.path) };
            let values = entry.values.into_iter().map(|(name, data)| RegistryValue { name, data: from_typed(data) }).collect();
            keys.push(RegistryKey { path: key_path, values });
        }
        Ok(Some(keys))
    }

    fn write_key(&self, hive: RegistryHive, path: &str, keys: Option<&[RegistryKey]>) -> Result<(), String> {
        let norm = normalize_key_path(path).ok_or_else(|| format!("invalid registry key path '{path}'"))?;
        let mut tree = Vec::new();
        if let Some(keys) = keys {
            for key in keys {
                let key_path = normalize_key_path(&key.path).ok_or_else(|| format!("invalid registry key path '{}'", key.path))?;
                let rel = if key_path.eq_ignore_ascii_case(&norm) {
                    String::new()
                } else {
                    let prefix = key_path.get(..norm.len()).unwrap_or("");
                    let rest = key_path.get(norm.len()..).unwrap_or("");
                    if prefix.eq_ignore_ascii_case(&norm) {
                        rest.strip_prefix('\\').map(str::to_owned).ok_or_else(|| format!("registry key {key_path} is outside {norm}"))?
                    } else {
                        return Err(format!("registry key {key_path} is outside {norm}"));
                    }
                };
                let values = key.values.iter().map(|v| (v.name.clone(), to_typed(&v.data))).collect();
                tree.push(KeyTree { path: rel, values });
            }
        }
        let payload = if keys.is_some() { Some(tree.as_slice()) } else { None };
        registry::write_tree(platform_hive(hive), &norm, payload).map_err(|e| format!("writing {}: {e}", hive.display_path(&norm)))
    }
}

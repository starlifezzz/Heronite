//! Reading and writing values of the Windows registry.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteKeyW, RegDeleteTreeW, RegEnumKeyExW, RegEnumValueW, RegGetValueW,
    RegOpenKeyExW, RegSetKeyValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE,
    KEY_READ, KEY_WRITE, REG_BINARY, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_QWORD, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hive {
    CurrentUser,
    LocalMachine,
}

fn root(hive: Hive) -> HKEY {
    match hive {
        Hive::CurrentUser => HKEY_CURRENT_USER,
        Hive::LocalMachine => HKEY_LOCAL_MACHINE,
    }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain([0]).collect()
}

/// A value of the registry, as [`values`] reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Dword(u32),
    Other,
}

struct Open(HKEY);

impl Open {
    fn new(hive: Hive, key: &str, access: u32) -> Option<Self> {
        let key = wide(key);
        let mut open: HKEY = std::ptr::null_mut();
        // SAFETY: `key` is NUL-terminated; `open` receives the handle on success.
        (unsafe { RegOpenKeyExW(root(hive), key.as_ptr(), 0, access, &mut open) } == 0).then_some(Self(open))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: the key was opened by `Open::new` and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The number value `name` (a `REG_DWORD`) of the key `key`.
pub fn dword(hive: Hive, key: &str, name: &str) -> Option<u32> {
    let (key, name) = (wide(key), wide(name));
    let mut value = 0u32;
    let mut bytes = std::mem::size_of::<u32>() as u32;
    // SAFETY: the strings are NUL-terminated; `value` holds `bytes` bytes.
    let r = unsafe {
        RegGetValueW(
            root(hive),
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut bytes,
        )
    };
    (r == 0).then_some(value)
}

/// The text value `name` of the key `key` (`Software\Valve\Steam`).
pub fn string(hive: Hive, key: &str, name: &str) -> Option<String> {
    let root = root(hive);
    let (key, name) = (wide(key), wide(name));
    let mut buf = vec![0u16; 1024];
    loop {
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: the strings are NUL-terminated; `buf` holds `bytes` bytes.
        let r = unsafe {
            RegGetValueW(root, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut bytes)
        };
        match r {
            0 => {
                let len = (bytes as usize / 2).min(buf.len());
                let text = &buf[..len];
                let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
                return Some(String::from_utf16_lossy(&text[..end]));
            }
            // ERROR_MORE_DATA: `bytes` now says how much it needs.
            234 if (bytes as usize) / 2 > buf.len() => buf.resize(bytes as usize / 2 + 1, 0),
            _ => return None,
        }
    }
}

/// The binary value `name` (a `REG_BINARY`) of the key `key`: a monitor's
/// `EDID` under `SYSTEM\CurrentControlSet\Enum\DISPLAY\..\Device Parameters`.
pub fn binary(hive: Hive, key: &str, name: &str) -> Option<Vec<u8>> {
    let root = root(hive);
    let (key, name) = (wide(key), wide(name));
    let mut buf = vec![0u8; 512];
    loop {
        let mut bytes = buf.len() as u32;
        // SAFETY: the strings are NUL-terminated; `buf` holds `bytes` bytes.
        let r = unsafe {
            RegGetValueW(root, key.as_ptr(), name.as_ptr(), RRF_RT_REG_BINARY, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut bytes)
        };
        match r {
            0 => {
                buf.truncate(bytes as usize);
                return Some(buf);
            }
            // ERROR_MORE_DATA: `bytes` now says how much it needs.
            234 if bytes as usize > buf.len() => buf.resize(bytes as usize, 0),
            _ => return None,
        }
    }
}

/// The names of the keys directly under `key`, in the registry's order; empty
/// when `key` is missing or cannot be read.
pub fn subkeys(hive: Hive, key: &str) -> Vec<String> {
    let key = wide(key);
    let mut open: HKEY = std::ptr::null_mut();
    // SAFETY: `key` is NUL-terminated; `open` receives the handle on success.
    if unsafe { RegOpenKeyExW(root(hive), key.as_ptr(), 0, KEY_ENUMERATE_SUB_KEYS, &mut open) } != 0 {
        return Vec::new();
    }
    let mut names = Vec::new();
    // A key name has at most 255 characters, plus the NUL.
    let mut buf = [0u16; 256];
    for index in 0.. {
        let mut len = buf.len() as u32;
        // SAFETY: `open` is an open key; `buf` holds `len` characters.
        let r = unsafe {
            RegEnumKeyExW(
                open,
                index,
                buf.as_mut_ptr(),
                &mut len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if r != 0 {
            break;
        }
        names.push(String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]));
    }
    // SAFETY: `open` was opened above and is not used afterwards.
    unsafe { RegCloseKey(open) };
    names
}

/// Every value of the key `key` with its name (`""` is the default value),
/// in the registry's order; `None` when `key` is missing or cannot be read.
pub fn values(hive: Hive, key: &str) -> Option<Vec<(String, Value)>> {
    let open = Open::new(hive, key, KEY_QUERY_VALUE)?;
    let mut out = Vec::new();
    // A value name has at most 16383 characters, plus the NUL.
    let mut name = vec![0u16; 16384];
    let mut data = vec![0u8; 1024];
    let mut index = 0;
    loop {
        let mut name_len = name.len() as u32;
        let mut data_len = data.len() as u32;
        let mut kind = 0u32;
        // SAFETY: `open` is an open key; `name` holds `name_len` characters and `data` `data_len` bytes.
        let r = unsafe {
            RegEnumValueW(open.0, index, name.as_mut_ptr(), &mut name_len, std::ptr::null(), &mut kind, data.as_mut_ptr(), &mut data_len)
        };
        match r {
            0 => {}
            // ERROR_MORE_DATA: `data_len` now says how much the value needs.
            234 if data_len as usize > data.len() => {
                data.resize(data_len as usize, 0);
                continue;
            }
            // ERROR_NO_MORE_ITEMS, or the key went away meanwhile.
            _ => break,
        }
        let bytes = &data[..(data_len as usize).min(data.len())];
        let value = match kind {
            REG_SZ | REG_EXPAND_SZ => {
                let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
                let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
                Value::Str(String::from_utf16_lossy(&units[..end]))
            }
            REG_DWORD => bytes.first_chunk::<4>().map_or(Value::Other, |b| Value::Dword(u32::from_le_bytes(*b))),
            _ => Value::Other,
        };
        out.push((String::from_utf16_lossy(&name[..(name_len as usize).min(name.len())]), value));
        index += 1;
    }
    Some(out)
}

/// Sets the text value `name` of the key `key`, creating the key if needed.
pub fn set_string(hive: Hive, key: &str, name: &str, value: &str) -> std::io::Result<()> {
    let (key, name, data) = (wide(key), wide(name), wide(value));
    let bytes = (data.len() * 2) as u32;
    // SAFETY: the strings are NUL-terminated; `data` holds `bytes` bytes, its NUL included.
    let r = unsafe { RegSetKeyValueW(root(hive), key.as_ptr(), name.as_ptr(), REG_SZ, data.as_ptr().cast(), bytes) };
    result(r)
}

/// Removes the value `name` of the key `key`; fine when it is not there.
pub fn delete_value(hive: Hive, key: &str, name: &str) -> std::io::Result<()> {
    let (key, name) = (wide(key), wide(name));
    // SAFETY: both strings are NUL-terminated.
    let r = unsafe { RegDeleteKeyValueW(root(hive), key.as_ptr(), name.as_ptr()) };
    match r {
        // ERROR_FILE_NOT_FOUND: no such key or value.
        2 => Ok(()),
        r => result(r),
    }
}

fn result(code: u32) -> std::io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(code as i32))
    }
}

/// A value read with its full registry type, as [`read_tree`] reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypedValue {
    Sz(String),
    ExpandSz(String),
    MultiSz(Vec<String>),
    Dword(u32),
    Qword(u64),
    Binary(Vec<u8>),
    Other { kind: u32, bytes: Vec<u8> },
}

/// One key of a subtree read by [`read_tree`]: its path below the queried
/// root (`""` for the root key) and its values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyTree {
    pub path: String,
    pub values: Vec<(String, TypedValue)>,
}

fn utf16_units(bytes: &[u8]) -> Vec<u16> {
    bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect()
}

fn decode_utf16_sz(bytes: &[u8]) -> String {
    let units = utf16_units(bytes);
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn decode_multi_sz(bytes: &[u8]) -> Vec<String> {
    let units = utf16_units(bytes);
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &c) in units.iter().enumerate() {
        if c == 0 {
            if i > start {
                out.push(String::from_utf16_lossy(&units[start..i]));
            }
            start = i + 1;
        }
    }
    if start < units.len() {
        out.push(String::from_utf16_lossy(&units[start..]));
    }
    out
}

fn decode_typed(kind: u32, bytes: &[u8]) -> TypedValue {
    match kind {
        REG_SZ => TypedValue::Sz(decode_utf16_sz(bytes)),
        REG_EXPAND_SZ => TypedValue::ExpandSz(decode_utf16_sz(bytes)),
        REG_MULTI_SZ => TypedValue::MultiSz(decode_multi_sz(bytes)),
        REG_DWORD if bytes.len() >= 4 => TypedValue::Dword(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
        REG_QWORD if bytes.len() >= 8 => {
            TypedValue::Qword(u64::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]]))
        }
        REG_BINARY => TypedValue::Binary(bytes.to_vec()),
        _ => TypedValue::Other { kind, bytes: bytes.to_vec() },
    }
}

fn wide_string_data(text: &str) -> Vec<u8> {
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let mut out = Vec::with_capacity(units.len() * 2);
    for unit in units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn multi_sz_data(values: &[String]) -> Vec<u8> {
    let mut units: Vec<u16> = Vec::new();
    for value in values {
        units.extend(value.encode_utf16());
        units.push(0);
    }
    units.push(0);
    if values.is_empty() {
        units.push(0);
    }
    let mut out = Vec::with_capacity(units.len() * 2);
    for unit in units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn encode_typed(value: &TypedValue) -> (u32, Vec<u8>) {
    match value {
        TypedValue::Sz(text) => (REG_SZ, wide_string_data(text)),
        TypedValue::ExpandSz(text) => (REG_EXPAND_SZ, wide_string_data(text)),
        TypedValue::MultiSz(values) => (REG_MULTI_SZ, multi_sz_data(values)),
        TypedValue::Dword(number) => (REG_DWORD, number.to_le_bytes().to_vec()),
        TypedValue::Qword(number) => (REG_QWORD, number.to_le_bytes().to_vec()),
        TypedValue::Binary(bytes) => (REG_BINARY, bytes.clone()),
        TypedValue::Other { kind, bytes } => (*kind, bytes.clone()),
    }
}

fn validate_relative_key(path: &str) -> std::io::Result<()> {
    if path.is_empty() {
        return Ok(());
    }
    if path.starts_with('\\') || path.ends_with('\\') {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("invalid registry key path '{path}'")));
    }
    for part in path.split('\\') {
        if part.is_empty() || part == "." || part == ".." || part.chars().any(char::is_control) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("invalid registry key path '{path}'")));
        }
    }
    Ok(())
}

fn validate_key(key: &str) -> std::io::Result<()> {
    if key.is_empty() || key.chars().any(char::is_control) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid registry key path"));
    }
    validate_relative_key(key)
}

fn enum_subkeys(open: HKEY) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    let mut buf = [0u16; 256];
    for index in 0.. {
        let mut len = buf.len() as u32;
        // SAFETY: `open` is an open key; `buf` holds `len` characters.
        let r = unsafe {
            RegEnumKeyExW(
                open,
                index,
                buf.as_mut_ptr(),
                &mut len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        match r {
            0 => names.push(String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])),
            // ERROR_NO_MORE_ITEMS
            259 => break,
            r => return Err(std::io::Error::from_raw_os_error(r as i32)),
        }
    }
    Ok(names)
}

fn enum_typed_values(open: HKEY) -> std::io::Result<Vec<(String, TypedValue)>> {
    let mut out = Vec::new();
    let mut name = vec![0u16; 16384];
    let mut data = vec![0u8; 1024];
    let mut index = 0u32;
    loop {
        let mut name_len = name.len() as u32;
        let mut data_len = data.len() as u32;
        let mut kind = 0u32;
        // SAFETY: `open` is an open key; `name` and `data` hold their lengths.
        let r = unsafe {
            RegEnumValueW(open, index, name.as_mut_ptr(), &mut name_len, std::ptr::null(), &mut kind, data.as_mut_ptr(), &mut data_len)
        };
        match r {
            0 => {}
            // ERROR_MORE_DATA: grow the buffer that was too small.
            234 => {
                let mut grew = false;
                if name_len as usize >= name.len() {
                    name.resize(name_len as usize + 1, 0);
                    grew = true;
                }
                if data_len as usize > data.len() {
                    data.resize(data_len as usize, 0);
                    grew = true;
                }
                if !grew {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "registry value could not be read"));
                }
                continue;
            }
            // ERROR_NO_MORE_ITEMS
            259 => break,
            r => return Err(std::io::Error::from_raw_os_error(r as i32)),
        }
        let name_text = String::from_utf16_lossy(&name[..(name_len as usize).min(name.len())]);
        let bytes = &data[..(data_len as usize).min(data.len())];
        out.push((name_text, decode_typed(kind, bytes)));
        index += 1;
    }
    Ok(out)
}

fn collect_tree(open: HKEY, prefix: &str, out: &mut Vec<KeyTree>, depth: usize) -> std::io::Result<()> {
    if depth > 512 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "registry key tree is too deep"));
    }
    let values = enum_typed_values(open)?;
    out.push(KeyTree { path: prefix.to_owned(), values });
    for name in enum_subkeys(open)? {
        let name_w = wide(&name);
        let mut child: HKEY = std::ptr::null_mut();
        // SAFETY: `open` is an open key and `name_w` is NUL-terminated.
        let r = unsafe { RegOpenKeyExW(open, name_w.as_ptr(), 0, KEY_READ, &mut child) };
        if r == 2 || r == 3 {
            continue;
        }
        if r != 0 {
            return Err(std::io::Error::from_raw_os_error(r as i32));
        }
        let child = Open(child);
        let path = if prefix.is_empty() { name } else { format!("{prefix}\\{name}") };
        collect_tree(child.0, &path, out, depth + 1)?;
    }
    Ok(())
}

/// Reads `key` and all its subkeys with their typed values, or `None` when
/// the key does not exist.
pub fn read_tree(hive: Hive, key: &str) -> std::io::Result<Option<Vec<KeyTree>>> {
    validate_key(key)?;
    let key_w = wide(key);
    let mut open: HKEY = std::ptr::null_mut();
    // SAFETY: `key_w` is NUL-terminated; `open` receives the handle on success.
    let r = unsafe { RegOpenKeyExW(root(hive), key_w.as_ptr(), 0, KEY_READ, &mut open) };
    match r {
        0 => {}
        2 | 3 => return Ok(None),
        r => return Err(std::io::Error::from_raw_os_error(r as i32)),
    }
    let open = Open(open);
    let mut out = Vec::new();
    collect_tree(open.0, "", &mut out, 0)?;
    Ok(Some(out))
}

fn delete_tree(hive: Hive, key: &str) -> std::io::Result<()> {
    let key_w = wide(key);
    // SAFETY: `key_w` is NUL-terminated.
    let r = unsafe { RegDeleteTreeW(root(hive), key_w.as_ptr()) };
    match r {
        0 => {}
        2 | 3 => return Ok(()),
        r => return Err(std::io::Error::from_raw_os_error(r as i32)),
    }
    // SAFETY: `key_w` is NUL-terminated; the key has just been emptied.
    let d = unsafe { RegDeleteKeyW(root(hive), key_w.as_ptr()) };
    match d {
        0 | 2 | 3 => Ok(()),
        d => Err(std::io::Error::from_raw_os_error(d as i32)),
    }
}

fn create_key(hive: Hive, key: &str) -> std::io::Result<Open> {
    let key_w = wide(key);
    let mut out: HKEY = std::ptr::null_mut();
    let mut disposition: u32 = 0;
    // SAFETY: `key_w` is NUL-terminated; `out` receives the handle on success.
    let r = unsafe {
        RegCreateKeyExW(root(hive), key_w.as_ptr(), 0, std::ptr::null(), 0, KEY_WRITE, std::ptr::null(), &mut out, &mut disposition)
    };
    if r == 0 {
        Ok(Open(out))
    } else {
        Err(std::io::Error::from_raw_os_error(r as i32))
    }
}

fn set_typed_value(open: &Open, name: &str, value: &TypedValue) -> std::io::Result<()> {
    let name_w = wide(name);
    let (kind, data) = encode_typed(value);
    let len =
        u32::try_from(data.len()).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "registry value is too large"))?;
    let ptr = if data.is_empty() { std::ptr::null() } else { data.as_ptr() };
    // SAFETY: `open` is an open key, `name_w` is NUL-terminated and `data` holds `len` bytes.
    let r = unsafe { RegSetValueExW(open.0, name_w.as_ptr(), 0, kind, ptr, len) };
    result(r)
}

/// Replaces the subtree at `key` with `keys` (paths relative to `key`,
/// `""` for the root key), creating the key as needed; `None` deletes the
/// subtree and is fine when it does not exist.
pub fn write_tree(hive: Hive, key: &str, keys: Option<&[KeyTree]>) -> std::io::Result<()> {
    validate_key(key)?;
    let Some(keys) = keys else { return delete_tree(hive, key) };
    for entry in keys {
        validate_relative_key(&entry.path)?;
    }
    delete_tree(hive, key)?;
    let root_key = create_key(hive, key)?;
    for entry in keys {
        let target = if entry.path.is_empty() { None } else { Some(create_key(hive, &format!("{key}\\{}", entry.path))?) };
        let open = target.as_ref().unwrap_or(&root_key);
        for (name, value) in &entry.values {
            set_typed_value(open, name, value)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_value_every_windows_has() {
        let root = string(Hive::LocalMachine, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "SystemRoot").unwrap();
        assert!(root.to_lowercase().ends_with("windows"), "{root}");
        assert_eq!(string(Hive::CurrentUser, r"Software\Heronite\Missing", "Nothing"), None);
        let build = dword(Hive::LocalMachine, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentMajorVersionNumber");
        assert!(build.is_some_and(|v| v >= 10), "{build:?}");
    }

    #[test]
    fn writes_and_removes_a_value() {
        let key = format!(r"Software\Heronite\Tests\{}", std::process::id());
        set_string(Hive::CurrentUser, &key, "Value", r#""C:\Program Files\x.exe" --flag"#).unwrap();
        assert_eq!(string(Hive::CurrentUser, &key, "Value").as_deref(), Some(r#""C:\Program Files\x.exe" --flag"#));
        delete_value(Hive::CurrentUser, &key, "Value").unwrap();
        assert_eq!(string(Hive::CurrentUser, &key, "Value"), None);
        delete_value(Hive::CurrentUser, &key, "Value").unwrap();
        // SAFETY: a test key of this process, under HKCU\Software\Heronite.
        let tree = wide(r"Software\Heronite");
        unsafe { windows_sys::Win32::System::Registry::RegDeleteTreeW(HKEY_CURRENT_USER, tree.as_ptr()) };
    }

    #[test]
    fn reads_and_writes_a_key_tree() {
        let key = format!(r"Software\HeroniteSavesTest{}\tree", std::process::id());
        let _ = write_tree(Hive::CurrentUser, &key, None);
        assert_eq!(read_tree(Hive::CurrentUser, &key).unwrap(), None);
        let tree = vec![
            KeyTree {
                path: String::new(),
                values: vec![(String::new(), TypedValue::Sz("root".into())), ("Number".into(), TypedValue::Dword(42))],
            },
            KeyTree {
                path: r"Sub\Child".into(),
                values: vec![
                    ("Multi".into(), TypedValue::MultiSz(vec!["a".into(), "b".into()])),
                    ("Big".into(), TypedValue::Qword(0x0102_0304_0506_0708)),
                    ("Raw".into(), TypedValue::Binary(vec![1, 2, 3])),
                ],
            },
        ];
        write_tree(Hive::CurrentUser, &key, Some(&tree)).unwrap();
        let read = read_tree(Hive::CurrentUser, &key).unwrap().expect("the written key exists");
        let value_of = |path: &str, name: &str| {
            read.iter().find(|k| k.path == path).and_then(|k| k.values.iter().find(|(n, _)| n == name)).map(|(_, v)| v.clone())
        };
        assert_eq!(value_of("", ""), Some(TypedValue::Sz("root".into())));
        assert_eq!(value_of("", "Number"), Some(TypedValue::Dword(42)));
        assert_eq!(value_of(r"Sub\Child", "Multi"), Some(TypedValue::MultiSz(vec!["a".into(), "b".into()])));
        assert_eq!(value_of(r"Sub\Child", "Big"), Some(TypedValue::Qword(0x0102_0304_0506_0708)));
        assert_eq!(value_of(r"Sub\Child", "Raw"), Some(TypedValue::Binary(vec![1, 2, 3])));

        let replaced = vec![KeyTree { path: String::new(), values: vec![("Only".into(), TypedValue::ExpandSz("%SystemRoot%".into()))] }];
        write_tree(Hive::CurrentUser, &key, Some(&replaced)).unwrap();
        assert_eq!(read_tree(Hive::CurrentUser, &key).unwrap(), Some(replaced));

        write_tree(Hive::CurrentUser, &key, None).unwrap();
        assert_eq!(read_tree(Hive::CurrentUser, &key).unwrap(), None);
        let bad = vec![KeyTree { path: r"..\escape".into(), values: Vec::new() }];
        assert!(write_tree(Hive::CurrentUser, &key, Some(&bad)).is_err());
        if let Some((parent, _)) = key.rsplit_once('\\') {
            let _ = delete_tree(Hive::CurrentUser, parent);
        }
    }
}

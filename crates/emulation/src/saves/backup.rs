//! Backing up one game: scan its saves, copy them into a dated backup
//! folder with a `manifest.json`, record the last backup.

pub use heronite_saves::engine::backup::*;

use heronite_i18n::{tr, trn};

/// The desktop notification `(title, body)` for a finished backup.
pub fn notification(result: &SavesBackupResult, title: &str) -> Option<(String, String)> {
    if !result.ran {
        return None;
    }
    let body = match &result.backup_path {
        Some(p) => tr!("Saved {name} to {path}", name = title, path = p),
        None => tr!("Saved a backup for {name}", name = title),
    };
    let body = if result.warnings.is_empty() {
        body
    } else {
        let missing = trn!(result.warnings.len(), "{n} file could not be copied", "{n} files could not be copied");
        format!("{body} · {missing}")
    };
    Some(("Heronite".into(), body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_mentions_files_that_could_not_be_copied() {
        let ok = SavesBackupResult { ran: true, backup_path: Some("/b/1".into()), ..Default::default() };
        assert_eq!(notification(&ok, "Game"), Some(("Heronite".into(), "Saved Game to /b/1".into())));

        let partial = SavesBackupResult { warnings: vec!["/x: denied".into()], ..ok.clone() };
        let (_, body) = notification(&partial, "Game").unwrap();
        assert!(body.starts_with("Saved Game to /b/1"), "{body}");
        assert!(body.contains("1 file could not be copied"), "{body}");

        let partial_two = SavesBackupResult { warnings: vec!["/x: denied".into(), "/y: denied".into()], ..ok.clone() };
        let (_, body) = notification(&partial_two, "Game").unwrap();
        assert!(body.contains("2 files could not be copied"), "{body}");
    }
}

use super::{EditorSettings, SETTINGS_FILE_MAX_BYTES, SETTINGS_SCHEMA_VERSION};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn parse_settings_text_with_known_recovery(
    text: &str,
) -> anyhow::Result<(EditorSettings, bool)> {
    match parse_settings_text(text) {
        Ok(settings) => Ok(settings),
        Err(error) => {
            if let Ok(Some(recovered_text)) = recover_invalid_line_numbers_setting(text)
                && let Ok((settings, _)) = parse_settings_text(&recovered_text)
            {
                return Ok((settings, true));
            }

            Err(error)
        }
    }
}

pub(super) fn parse_settings_text(text: &str) -> anyhow::Result<(EditorSettings, bool)> {
    let source_version = settings_schema_version_from_toml(text)?;
    let mut settings: EditorSettings = toml::from_str(text)?;
    let settings_changed = settings.sanitize();
    let should_save_migration = settings.apply_migrations(source_version) || settings_changed;
    Ok((settings, should_save_migration))
}

const SETTINGS_SALVAGE_MAX_NESTED_CHECKS: usize = 4096;
// Dropping one positional argument would change what the command does.
const SETTINGS_POSITIONAL_LIST_KEYS: &[&str] = &["terminal_shell_args"];

/// Parses valid TOML while leaving out the entries the settings do not accept, and
/// returns the labels of those entries.
pub(super) fn parse_settings_text_ignoring_invalid_entries(
    text: &str,
) -> anyhow::Result<(EditorSettings, Vec<String>)> {
    let mut table: toml::Table = toml::from_str(text)?;
    let mut salvage = SettingsSalvage {
        checks_left: SETTINGS_SALVAGE_MAX_NESTED_CHECKS,
        ignored: Vec::new(),
    };

    let keys: Vec<String> = table.keys().cloned().collect();
    let mut invalid = Vec::new();
    find_invalid_settings_items(
        &keys,
        0,
        &mut |keys| settings_accept_table(settings_table_subset(&table, keys)),
        &mut invalid,
    );
    for index in invalid {
        let key = &keys[index];
        let Some(value) = table.remove(key) else {
            continue;
        };
        let accepts =
            |value| settings_accept_table(toml::Table::from_iter([(key.to_owned(), value)]));
        if let Some(value) = salvage.value(value, key, &accepts) {
            table.insert(key.to_owned(), value);
        }
    }
    // Both spellings of the aliased setting count as a duplicate field.
    if table.contains_key("vim_keybindings") && table.remove("vim_mode").is_some() {
        salvage.ignored.push("vim_mode".to_owned());
    }

    let (settings, _) = parse_settings_text(&toml::to_string(&table)?)?;
    Ok((settings, salvage.ignored))
}

fn settings_accept_table(table: toml::Table) -> bool {
    table.try_into::<EditorSettings>().is_ok()
}

fn settings_table_subset(table: &toml::Table, keys: &[String]) -> toml::Table {
    keys.iter()
        .filter_map(|key| Some((key.clone(), table.get(key)?.clone())))
        .collect()
}

/// Collects the indexes of the items that are not accepted on their own, halving the
/// list so that accepted items are not checked one by one.
fn find_invalid_settings_items<T>(
    items: &[T],
    offset: usize,
    accepts: &mut dyn FnMut(&[T]) -> bool,
    invalid: &mut Vec<usize>,
) {
    if items.is_empty() || accepts(items) {
        return;
    }
    if items.len() == 1 {
        invalid.push(offset);
        return;
    }
    let middle = items.len() / 2;
    find_invalid_settings_items(&items[..middle], offset, accepts, invalid);
    find_invalid_settings_items(&items[middle..], offset + middle, accepts, invalid);
}

struct SettingsSalvage {
    checks_left: usize,
    ignored: Vec<String>,
}

impl SettingsSalvage {
    fn check(&mut self, accepts: &dyn Fn(toml::Value) -> bool, value: toml::Value) -> bool {
        if self.checks_left == 0 {
            return false;
        }
        self.checks_left -= 1;
        accepts(value)
    }

    /// Returns the accepted part of a rejected value, or `None` to use its default.
    fn value(
        &mut self,
        value: toml::Value,
        label: &str,
        accepts: &dyn Fn(toml::Value) -> bool,
    ) -> Option<toml::Value> {
        let ignored_before = self.ignored.len();
        let salvaged = match value {
            toml::Value::Array(items) if !SETTINGS_POSITIONAL_LIST_KEYS.contains(&label) => {
                self.array(items, label, accepts)
            }
            toml::Value::Table(table) => self.table(table, label, accepts),
            _ => None,
        };
        let salvaged = salvaged.filter(|value| self.check(accepts, value.clone()));
        if self.checks_left == 0 {
            self.ignored.truncate(ignored_before);
        }
        if self.ignored.len() == ignored_before {
            self.ignored.push(label.to_owned());
            return None;
        }
        salvaged
    }

    fn array(
        &mut self,
        items: Vec<toml::Value>,
        label: &str,
        accepts: &dyn Fn(toml::Value) -> bool,
    ) -> Option<toml::Value> {
        // Fixed-size arrays, such as colors, are only valid as a whole.
        if !self.check(accepts, toml::Value::Array(Vec::new())) {
            return None;
        }
        let mut invalid = Vec::new();
        find_invalid_settings_items(
            &items,
            0,
            &mut |items| self.check(accepts, toml::Value::Array(items.to_vec())),
            &mut invalid,
        );
        self.ignored.extend(
            invalid
                .iter()
                .map(|index| format!("{label} (item {})", index + 1)),
        );
        let kept: Vec<_> = items
            .into_iter()
            .enumerate()
            .filter(|(index, _)| invalid.binary_search(index).is_err())
            .map(|(_, item)| item)
            .collect();
        (!kept.is_empty()).then_some(toml::Value::Array(kept))
    }

    fn table(
        &mut self,
        mut table: toml::Table,
        label: &str,
        accepts: &dyn Fn(toml::Value) -> bool,
    ) -> Option<toml::Value> {
        let keys: Vec<String> = table.keys().cloned().collect();
        if !self.check(accepts, toml::Value::Table(toml::Table::new())) {
            // Some keys are required, so check each one with the others in place.
            for key in keys {
                let ignored_before = self.ignored.len();
                let accepts_key = |value| {
                    let mut table = table.clone();
                    table.insert(key.clone(), value);
                    accepts(toml::Value::Table(table))
                };
                let value = table.get(&key)?.clone();
                if let Some(value) = self.value(value, &format!("{label}.{key}"), &accepts_key) {
                    table.insert(key, value);
                    return Some(toml::Value::Table(table));
                }
                self.ignored.truncate(ignored_before);
            }
            return None;
        }

        let mut invalid = Vec::new();
        find_invalid_settings_items(
            &keys,
            0,
            &mut |keys| {
                let table = settings_table_subset(&table, keys);
                self.check(accepts, toml::Value::Table(table))
            },
            &mut invalid,
        );
        for index in invalid {
            let key = &keys[index];
            let Some(value) = table.remove(key) else {
                continue;
            };
            let accepts_key = |value| {
                let table = toml::Table::from_iter([(key.to_owned(), value)]);
                accepts(toml::Value::Table(table))
            };
            if let Some(value) = self.value(value, &format!("{label}.{key}"), &accepts_key) {
                table.insert(key.to_owned(), value);
            }
        }
        (!table.is_empty()).then_some(toml::Value::Table(table))
    }
}

pub(super) fn recover_invalid_line_numbers_setting(text: &str) -> anyhow::Result<Option<String>> {
    let mut value: toml::Value = toml::from_str(text)?;
    let Some(table) = value.as_table_mut() else {
        return Ok(None);
    };
    let Some(line_numbers) = table.get("line_numbers") else {
        return Ok(None);
    };
    if line_numbers
        .as_str()
        .is_some_and(|value| matches!(value, "on" | "off" | "relative" | "interval"))
    {
        return Ok(None);
    }

    table.remove("line_numbers");
    Ok(Some(toml::to_string_pretty(&value)?))
}

pub(super) fn read_settings_text_with_limit(path: &Path) -> anyhow::Result<String> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    let is_file = metadata.is_file();
    let file_len = metadata.len();
    if is_file && file_len > SETTINGS_FILE_MAX_BYTES {
        anyhow::bail!(
            "{} exceeds settings file limit of {SETTINGS_FILE_MAX_BYTES} bytes",
            path.display()
        );
    }

    let read_limit = SETTINGS_FILE_MAX_BYTES.saturating_add(1);
    let mut reader = file.take(read_limit);
    let initial_capacity = if is_file && file_len > 0 {
        usize::try_from(file_len.min(SETTINGS_FILE_MAX_BYTES))
            .unwrap_or(0)
            .saturating_add(1)
    } else {
        0
    };
    let mut bytes = Vec::with_capacity(initial_capacity);
    reader.read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > SETTINGS_FILE_MAX_BYTES {
        anyhow::bail!(
            "{} exceeds settings file limit of {SETTINGS_FILE_MAX_BYTES} bytes",
            path.display()
        );
    }

    String::from_utf8(bytes).map_err(Into::into)
}

pub(super) fn settings_read_error_is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

#[derive(Default, Deserialize)]
struct SettingsSchemaVersionToml {
    #[serde(
        default,
        deserialize_with = "deserialize_optional_settings_schema_version"
    )]
    schema_version: Option<i64>,
}

fn deserialize_optional_settings_schema_version<'de, D>(
    deserializer: D,
) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct SchemaVersionVisitor;

    impl<'de> serde::de::Visitor<'de> for SchemaVersionVisitor {
        type Value = Option<i64>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an integer schema version")
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(Some(value))
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(i64::try_from(value).ok())
        }

        fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }

    deserializer.deserialize_any(SchemaVersionVisitor)
}

pub(super) fn settings_schema_version_from_toml(text: &str) -> anyhow::Result<u32> {
    let version = settings_schema_version_raw_from_toml(text)?;
    anyhow::ensure!(
        version <= SETTINGS_SCHEMA_VERSION,
        "settings schema_version {version} is newer than supported version {SETTINGS_SCHEMA_VERSION}"
    );
    Ok(version)
}

fn settings_schema_version_raw_from_toml(text: &str) -> anyhow::Result<u32> {
    let schema = toml::from_str::<SettingsSchemaVersionToml>(text)?;
    let Some(version) = schema.schema_version else {
        return Ok(SETTINGS_SCHEMA_VERSION);
    };
    u32::try_from(version)
        .map_err(|_| anyhow::anyhow!("settings schema_version must be between 0 and {}", u32::MAX))
}

pub(super) fn settings_schema_version_newer_than_supported(text: &str) -> Option<u32> {
    let version = settings_schema_version_raw_from_toml(text).ok()?;
    (version > SETTINGS_SCHEMA_VERSION).then_some(version)
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    // Keep a symlinked settings file (dotfiles) a symlink and write its target.
    let target = std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
        .then(|| std::fs::canonicalize(path))
        .transpose()?;
    let path = target.as_deref().unwrap_or(path);
    let temp = temporary_path(path);
    let result = (|| -> anyhow::Result<()> {
        let mut file = File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }

    result
}

pub(super) fn quarantine_corrupt_settings(path: &Path) -> anyhow::Result<PathBuf> {
    let quarantine = corrupt_settings_path(path);
    fs::rename(path, &quarantine)?;
    Ok(quarantine)
}

/// Copies the settings file next to itself before a later save can rewrite it. An
/// earlier copy with the same text is reused.
pub(super) fn backup_settings_file(
    path: &Path,
    text: &str,
    reason: &str,
) -> anyhow::Result<PathBuf> {
    if let Some(backup) = existing_settings_backup(path, text, reason) {
        return Ok(backup);
    }
    let backup = settings_backup_path(path, reason);
    let copied = fs::copy(path, &backup)
        .map_err(anyhow::Error::from)
        .and_then(|_| {
            File::options().write(true).open(&backup)?.sync_all()?;
            anyhow::ensure!(
                settings_backup_matches(&backup, text),
                "settings file changed while it was copied"
            );
            Ok(())
        });
    if let Err(error) = copied {
        let _ = fs::remove_file(&backup);
        return Err(error);
    }
    Ok(backup)
}

fn existing_settings_backup(path: &Path, text: &str, reason: &str) -> Option<PathBuf> {
    let prefix = format!("{}.{reason}.", settings_file_name(path));
    fs::read_dir(path.parent()?)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .map(|entry| entry.path())
        .find(|backup| settings_backup_matches(backup, text))
}

fn settings_backup_matches(backup: &Path, text: &str) -> bool {
    fs::symlink_metadata(backup)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() == text.len() as u64)
        && fs::read(backup).is_ok_and(|bytes| bytes == text.as_bytes())
}

fn settings_file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("settings.toml")
}

pub(super) fn corrupt_settings_path(path: &Path) -> PathBuf {
    settings_backup_path(path, "corrupt")
}

fn settings_backup_path(path: &Path, reason: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let file_name = settings_file_name(path);
    path.with_file_name(format!(
        "{file_name}.{reason}.{}.{}",
        std::process::id(),
        unique
    ))
}

pub(super) fn temporary_path(path: &Path) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("settings.toml");
    path.with_file_name(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        unique
    ))
}

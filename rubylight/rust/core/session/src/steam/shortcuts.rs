//! Non-Steam shortcuts parsed from Steam's binary `userdata/*/config/shortcuts.vdf`.
use super::{Game, MAX_STEAM_TEXT, Vdf, on_this_pc, vdf::parse_binary};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// IEEE 802.3 CRC-32, used by Steam for legacy shortcut IDs when `appid` is absent.
pub(super) fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Steam's legacy 32-bit shortcut ID when `shortcuts.vdf` omits `appid` or writes `0`.
pub(super) fn legacy_shortcut_appid(exe_raw: &str, app_name: &str) -> u32 {
    let mut input = Vec::with_capacity(exe_raw.len() + app_name.len());
    input.extend_from_slice(exe_raw.as_bytes());
    input.extend_from_slice(app_name.as_bytes());
    crc32_ieee(&input) | 0x8000_0000
}

fn read_bytes_capped(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let too_large = |size: u64| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{size} bytes, more than the {MAX_STEAM_TEXT} this reads"),
        )
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open the link itself so metadata reveals a reparse point.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if is_reparse_point(&meta) || !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to read reparse point or non-file",
        ));
    }
    let size = meta.len();
    if size > MAX_STEAM_TEXT {
        return Err(too_large(size));
    }
    let mut data = Vec::new();
    file.take(MAX_STEAM_TEXT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_STEAM_TEXT {
        return Err(too_large(data.len() as u64));
    }
    Ok(data)
}

/// Strip surrounding quotes from a Steam shortcut path; if the path begins with a quoted
/// segment followed by arguments, extract the quoted path itself.
fn unquote_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        return rest.split('"').next().unwrap_or("").trim();
    }
    trimmed
}

fn trim_trailing_sep(mut path: String) -> String {
    while path.len() > 3 && path.ends_with('\\') {
        path.pop();
    }
    path
}

/// Validate that `raw` is a local absolute drive path on this PC (never touching UNC shares or
/// relative paths while running as SYSTEM).
fn local_absolute(raw: &str) -> Option<PathBuf> {
    let unquoted = unquote_path(raw);
    if unquoted.is_empty() || unquoted.contains('\0') {
        return None;
    }
    let local = crate::nucleus::generic::on_this_pc(unquoted)?;
    let bytes = local.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != br":\" {
        return None;
    }
    Some(PathBuf::from(trim_trailing_sep(local)))
}

pub(super) fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_type().is_symlink() || (meta.file_attributes() & 0x400) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Checks every path component from root to leaf with `symlink_metadata` BEFORE calling
/// `is_file`/`is_dir`/`canonicalize`, rejecting `..` segments and any reparse point
/// (`FILE_ATTRIBUTE_REPARSE_POINT` / symlinks / junctions).
pub(super) fn has_no_reparse_points(path: &Path) -> bool {
    let mut cur = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir => return false,
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                cur.push(comp);
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => {
                cur.push(part);
                let Ok(meta) = std::fs::symlink_metadata(&cur) else {
                    return false;
                };
                if is_reparse_point(&meta) {
                    return false;
                }
            }
        }
    }
    !cur.as_os_str().is_empty()
}

pub(super) fn is_local_file(path: &Path) -> bool {
    if !on_this_pc(path) || !has_no_reparse_points(path) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if is_reparse_point(&meta) || !meta.is_file() {
        return false;
    }
    let Ok(canon) = std::fs::canonicalize(path) else {
        return false;
    };
    on_this_pc(&canon)
}

pub(super) fn is_local_dir(path: &Path) -> bool {
    if !on_this_pc(path) || !has_no_reparse_points(path) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if is_reparse_point(&meta) || !meta.is_dir() {
        return false;
    }
    let Ok(canon) = std::fs::canonicalize(path) else {
        return false;
    };
    on_this_pc(&canon)
}

fn supported_icon_image(path: &Path) -> bool {
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "bmp"
            )
        })
}

/// Parse one `shortcuts.vdf` binary document into local, visible non-Steam [`Game`] entries.
/// Returns `None` when `data` is not a valid binary KeyValues shortcuts document.
pub(super) fn parse_shortcuts(data: &[u8], steam_root: &Path) -> Option<Vec<Game>> {
    let root = parse_binary(data)?;
    let shortcuts = match root.get("shortcuts")? {
        Vdf::Object(entries) => entries,
        Vdf::Text(_) => return None,
    };
    let mut parsed = Vec::new();
    for (_, entry) in shortcuts {
        if !matches!(entry, Vdf::Object(_)) {
            continue;
        }
        if entry
            .get("IsHidden")
            .and_then(Vdf::number)
            .is_some_and(|hidden| hidden != 0)
        {
            continue;
        }
        let Some(name_raw) = entry.get("AppName").and_then(Vdf::text) else {
            continue;
        };
        let name = name_raw.trim();
        if name.is_empty() {
            continue;
        }
        let Some(exe_raw) = entry.get("Exe").and_then(Vdf::text) else {
            continue;
        };
        let Some(exe) = local_absolute(exe_raw) else {
            continue;
        };
        if !is_local_file(&exe) {
            continue;
        }
        let appid = entry
            .get("appid")
            .and_then(Vdf::number)
            .and_then(|id| u32::try_from(id).ok())
            .filter(|&id| id != 0)
            .unwrap_or_else(|| legacy_shortcut_appid(exe_raw, name_raw));
        let start_dir = entry
            .get("StartDir")
            .and_then(Vdf::text)
            .and_then(local_absolute)
            .filter(|dir| is_local_dir(dir));
        let install_dir = start_dir.unwrap_or_else(|| {
            exe.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| exe.clone())
        });
        let last_played = entry.get("LastPlayTime").and_then(Vdf::number).unwrap_or(0);
        let icon_path = entry
            .get("icon")
            .and_then(Vdf::text)
            .and_then(local_absolute)
            .filter(|path| supported_icon_image(path) && is_local_file(path));
        parsed.push(Game {
            appid,
            name: name.to_owned(),
            app_type: "shortcut".into(),
            install_dir,
            library_path: steam_root.to_owned(),
            installed: true,
            last_played,
            history: true,
            playtime_minutes: 0,
            portrait_path: None,
            hero_path: None,
            header_path: None,
            icon_path,
            shortcut: true,
        });
    }
    Some(parsed)
}

/// Read every `userdata/<uid>/config/shortcuts.vdf` under `steam_roots`, merging non-Steam
/// shortcuts into `games` without overwriting existing Steam store apps. Returns `true` when any
/// user folder or `shortcuts.vdf` could not be read or parsed cleanly.
pub(super) fn discover_into(steam_roots: &[&PathBuf], games: &mut BTreeMap<u32, Game>) -> bool {
    let mut unreadable = false;
    for root in steam_roots {
        let userdata = root.join("userdata");
        if !is_local_dir(&userdata) {
            unreadable = true;
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&userdata) else {
            unreadable = true;
            continue;
        };
        let mut users = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => {
                    let path = entry.path();
                    if is_local_dir(&path) {
                        users.push(path);
                    }
                }
                Err(_) => unreadable = true,
            }
        }
        users.sort();
        for user in users {
            let config = user.join("config");
            match std::fs::symlink_metadata(&config) {
                Ok(meta) if !is_reparse_point(&meta) && meta.is_dir() => {
                    if !is_local_dir(&config) {
                        unreadable = true;
                        continue;
                    }
                }
                Ok(_) => {
                    unreadable = true;
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    unreadable = true;
                    continue;
                }
            }
            let file = config.join("shortcuts.vdf");
            match std::fs::symlink_metadata(&file) {
                Ok(meta) if !is_reparse_point(&meta) && meta.is_file() => {
                    if !std::fs::canonicalize(&file).is_ok_and(|canon| on_this_pc(&canon)) {
                        tracing::warn!(file = %file.display(), "Steam shortcuts.vdf rejected by local path check");
                        unreadable = true;
                        continue;
                    }
                }
                Ok(_) => {
                    tracing::warn!(file = %file.display(), "Steam shortcuts.vdf is a reparse point or non-file");
                    unreadable = true;
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(%error, file = %file.display(), "Steam shortcuts.vdf could not be inspected");
                    unreadable = true;
                    continue;
                }
            }
            let data = match read_bytes_capped(&file) {
                Ok(data) => data,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(%error, file = %file.display(), "Steam shortcuts.vdf could not be read");
                    unreadable = true;
                    continue;
                }
            };
            let Some(found) = parse_shortcuts(&data, root) else {
                tracing::warn!(file = %file.display(), "Steam shortcuts.vdf could not be parsed");
                unreadable = true;
                continue;
            };
            for mut shortcut in found {
                match games.get_mut(&shortcut.appid) {
                    Some(existing) if !existing.shortcut => continue,
                    Some(existing) => {
                        if shortcut.last_played > existing.last_played {
                            if shortcut.icon_path.is_none() {
                                shortcut.icon_path = existing.icon_path.take();
                            }
                            *existing = shortcut;
                        } else if existing.icon_path.is_none() {
                            existing.icon_path = shortcut.icon_path;
                        }
                    }
                    None => {
                        games.insert(shortcut.appid, shortcut);
                    }
                }
            }
        }
    }
    unreadable
}

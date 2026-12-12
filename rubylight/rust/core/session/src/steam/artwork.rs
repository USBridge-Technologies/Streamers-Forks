//! Local library-cache artwork lookup and Steam CDN store portrait URLs.
use super::shortcuts::{is_local_dir, is_local_file};
use std::path::{Path, PathBuf};

type Artwork = (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>);
fn flat_with_id(dirs: &[PathBuf], id: &str, suffixes: &[String]) -> Option<PathBuf> {
    for dir in dirs {
        for suffix in suffixes {
            let path = dir.join(format!("{id}{suffix}"));
            if is_local_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

/// Wide hero artwork from Steam's library cache (`library_hero`), the user's
/// custom grid (`_hero`), or falling back to Steam's landscape header artwork.
/// Rejects reparse points on target and parent components before touching files.
pub fn hero_artwork(appid: u32, library: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let (caches, grids) = artwork_dirs(library, roots);
    let id = appid.to_string();
    let flat = |dirs: &[PathBuf], suffixes: &[String]| flat_with_id(dirs, &id, suffixes);
    let nested = |names: &[String]| nested_in(&caches, &id, names);
    let hashed = |names: &[String]| hashed_in(&caches, &id, names);
    let images = |stem: &str| ["jpg", "jpeg", "png"].map(|ext| format!("{stem}.{ext}"));
    let grid = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let rungame_id = (appid >= 0x8000_0000).then(|| super::shortcut_rungameid(appid).to_string());
    let grid_any = |suffixes: &[&str]| {
        let suffixes = grid(suffixes);
        flat(&grids, &suffixes).or_else(|| {
            rungame_id
                .as_deref()
                .and_then(|gid| flat_with_id(&grids, gid, &suffixes))
        })
    };
    grid_any(&["_hero.png", "_hero.jpg", "_hero.jpeg"])
        .or_else(|| flat(&caches, &images("_library_hero_2x")))
        .or_else(|| nested(&images("library_hero_2x")))
        .or_else(|| flat(&caches, &images("_library_hero")))
        .or_else(|| nested(&images("library_hero")))
        .or_else(|| hashed(&images("library_hero")))
        .or_else(|| flat(&caches, &images("_header")))
        .or_else(|| nested(&images("header")))
        .or_else(|| hashed(&images("library_header")))
}

fn artwork_dirs(library: &Path, roots: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut caches = vec![];
    let mut grids = vec![];
    for root in std::iter::once(library).chain(roots.iter().map(PathBuf::as_path)) {
        for cache in [
            root.join("appcache").join("librarycache"),
            root.join("librarycache"),
        ] {
            if is_local_dir(&cache) {
                caches.push(cache);
            }
        }
        let userdata = root.join("userdata");
        if is_local_dir(&userdata)
            && let Ok(users) = std::fs::read_dir(&userdata)
        {
            let mut users: Vec<_> = users
                .flatten()
                .map(|u| u.path())
                .filter(|u| is_local_dir(u))
                .collect();
            users.sort();
            for user in users {
                let grid = user.join("config").join("grid");
                if is_local_dir(&grid) {
                    grids.push(grid);
                }
            }
        }
    }
    (caches, grids)
}

fn nested_in(caches: &[PathBuf], id: &str, names: &[String]) -> Option<PathBuf> {
    caches
        .iter()
        .map(|dir| dir.join(id))
        .filter(|dir| is_local_dir(dir))
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
        .find(|path| is_local_file(path))
}

fn hashed_in(caches: &[PathBuf], id: &str, names: &[String]) -> Option<PathBuf> {
    caches.iter().find_map(|dir| {
        let app_dir = dir.join(id);
        if !is_local_dir(&app_dir) {
            return None;
        }
        let mut folders: Vec<_> = std::fs::read_dir(&app_dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_local_dir(p))
            .collect();
        folders.sort();
        folders
            .iter()
            .flat_map(|folder| names.iter().map(|n| folder.join(n)))
            .find(|path| is_local_file(path))
    })
}

/// Portrait, header and icon from Steam's library cache, or the user's
/// custom grid artwork. Rejects reparse points on target and parent components
/// before touching files.
pub fn artwork(appid: u32, library: &Path, roots: &[PathBuf]) -> Artwork {
    let (caches, grids) = artwork_dirs(library, roots);
    let id = appid.to_string();
    let flat = |dirs: &[PathBuf], suffixes: &[String]| flat_with_id(dirs, &id, suffixes);
    let nested = |names: &[String]| nested_in(&caches, &id, names);
    // Current clients keep store assets under <appid>/<content hash>/.
    let hashed = |names: &[String]| hashed_in(&caches, &id, names);
    let images = |stem: &str| ["jpg", "png", "webp"].map(|ext| format!("{stem}.{ext}"));
    let grid = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let rungame_id = (appid >= 0x8000_0000).then(|| super::shortcut_rungameid(appid).to_string());
    let grid_any = |suffixes: &[&str]| {
        let suffixes = grid(suffixes);
        flat(&grids, &suffixes).or_else(|| {
            rungame_id
                .as_deref()
                .and_then(|gid| flat_with_id(&grids, gid, &suffixes))
        })
    };
    let portrait = flat(&caches, &images("_library_600x900_2x"))
        .or_else(|| nested(&images("library_600x900_2x")))
        .or_else(|| flat(&caches, &images("_library_600x900")))
        .or_else(|| nested(&images("library_600x900")))
        .or_else(|| {
            // Older hashed folders hold library_capsule, newer apps library_600x900.
            let mut names = images("library_capsule").to_vec();
            names.extend(images("library_600x900"));
            hashed(&names)
        })
        .or_else(|| grid_any(&["p.png", "p.jpg", "p.jpeg", "p.webp", "_p.png", "_p.jpg"]));
    let header = flat(&caches, &images("_header"))
        .or_else(|| nested(&images("header")))
        .or_else(|| hashed(&images("library_header")))
        .or_else(|| grid_any(&["_hero.png", "_hero.jpg", "_hero.webp"]));
    let icon = flat(&caches, &images("_icon"))
        .or_else(|| nested(&images("icon")))
        .or_else(|| grid_any(&["_icon.png", "_icon.jpg", ".png", ".jpg"]));
    (portrait, header, icon)
}

/// Steam's store portrait at its fixed CDN path. Newer apps publish it only
/// under the content-hash folder, see [`hashed_store_portrait_url`].
pub fn store_portrait_url(appid: u32) -> String {
    format!(
        "https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{appid}/library_600x900_2x.jpg"
    )
}
/// The CDN's 2x portrait in the same content-hash folder as a cached
/// `<appid>/<40 hex>/library_600x900.*` or `library_capsule.*`, as Steam
/// serves it for apps without a fixed-path portrait.
pub fn hashed_store_portrait_url(appid: u32, local: &Path) -> Option<String> {
    let hash = local.parent()?.file_name()?.to_str()?;
    let stem = local.file_stem()?.to_str()?;
    let hex = hash.len() == 40 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (hex && matches!(stem, "library_600x900" | "library_capsule")).then(|| {
        format!(
            "https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{appid}/{hash}/{stem}_2x.jpg"
        )
    })
}

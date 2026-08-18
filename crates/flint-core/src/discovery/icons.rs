//! Artwork extraction and its on-disk cache (spec §15.5).
//!
//! Icons never gate a result. Discovery stores items with no artwork, search returns them, and
//! the palette draws text immediately; this runs afterwards and fills `icon_path` in as it goes.
//! §15.5 is explicit that artwork loading must not block text rendering, and the way to
//! guarantee that is for the two to be separate passes over separate state rather than one pass
//! that is careful about ordering.
//!
//! Extraction goes through `IShellItemImageFactory`, which produces the same image Windows
//! draws in Start. One interface covers both cases that need it: an ordinary file by path, and
//! a packaged app through the `shell:AppsFolder\<AUMID>` namespace. Reading a package's declared
//! logo instead would mean resolving scale and theme qualifiers out of its manifest by hand, and
//! would still not match what the user sees elsewhere on their desktop.
//!
//! Protocol URLs have nothing local to extract. Providers whose items are URLs point at their
//! launcher's own artwork during discovery — Steam's library cache, Riot's cached `.ico`.
//!
//! The cache is regenerable and lives under the cache directory, so deleting it loses nothing.

use std::path::{Path, PathBuf};

use flint_proto::library::{LaunchTarget, LibraryItem};
use tracing::{debug, warn};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
};
use windows::core::HSTRING;

use crate::db::{self, SharedDatabase};

/// Requested artwork size.
///
/// The shell's largest icon variant is 256×256, which is what a high-DPI result row wants and
/// still only a few kilobytes as PNG.
const REQUESTED_SIZE: i32 = 256;

/// The shell namespace path that names a packaged app.
const APPS_FOLDER: &str = r"shell:AppsFolder\";

/// How many times to wait for the shell to finish extracting in the background.
const PENDING_RETRIES: u32 = 8;

/// How long to wait between those attempts.
const PENDING_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(60);

/// `E_PENDING`, the code the shell returns while it extracts on its own thread.
///
/// Spelled out rather than imported: the binding lives behind the Urlmon feature, and enabling
/// a whole area of the Windows API for one well-known constant is not a trade worth making.
const E_PENDING: windows::core::HRESULT = windows::core::HRESULT(0x8000_000A_u32 as i32);

#[derive(Debug, thiserror::Error)]
pub enum IconError {
    #[error("no artwork could be extracted")]
    NotAvailable,

    #[error("failed to write {path}")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("{operation} failed")]
    Platform { operation: &'static str },

    #[error("failed to encode the icon as a png")]
    Encode(#[source] image::ImageError),
}

/// Where extracted artwork is kept.
#[derive(Debug, Clone)]
pub struct IconCache {
    dir: PathBuf,
}

impl IconCache {
    /// Rooted at `<cache dir>/icons`. Creating the directory is deferred to the first write, so
    /// constructing this never touches the disk.
    #[must_use]
    pub fn new(cache_dir: &Path) -> Self {
        Self {
            dir: cache_dir.join("icons"),
        }
    }

    /// The cache file an item's artwork would live in.
    ///
    /// Keyed on the launch target rather than the item id: two Start menu shortcuts to the same
    /// executable share one icon, and an item whose target changes gets a new file rather than
    /// keeping stale artwork.
    #[must_use]
    pub fn path_for(&self, item: &LibraryItem) -> PathBuf {
        self.dir.join(format!("{}.png", key(item.launch.target())))
    }

    /// Extracts artwork for `item` if it does not already have some.
    ///
    /// Returns the cache path when artwork is now available, `None` when the item already had
    /// its own — a Riot `.ico`, Steam library art — and an error when nothing could be produced.
    pub fn ensure(&self, item: &LibraryItem) -> Result<Option<PathBuf>, IconError> {
        // A provider that already found real artwork beats anything extractable here.
        if item
            .icon_path
            .as_deref()
            .is_some_and(|path| Path::new(path).is_file())
        {
            return Ok(None);
        }

        let cached = self.path_for(item);
        if cached.is_file() {
            return Ok(Some(cached));
        }

        let png = extract(&item.launch)?;

        std::fs::create_dir_all(&self.dir).map_err(|source| IconError::Write {
            path: self.dir.display().to_string(),
            source,
        })?;
        std::fs::write(&cached, png).map_err(|source| IconError::Write {
            path: cached.display().to_string(),
            source,
        })?;

        Ok(Some(cached))
    }
}

/// Fills in artwork for every stored item that does not have any yet.
///
/// Runs after a scan rather than during one, and is meant for a blocking thread. The point of
/// the split is that nothing waiting on a search result is waiting on this (spec §15.5).
///
/// Returns how many items gained artwork.
pub fn refresh_missing(database: &SharedDatabase, cache: &IconCache) -> usize {
    let items = {
        let db = db::lock(database);
        match super::store::load_all(db.connection()) {
            Ok(items) => items,
            Err(error) => {
                warn!(%error, "could not read the library to extract artwork");
                return 0;
            }
        }
    };

    // The shell interfaces need an apartment, and this runs on a pool thread that does not have
    // one. Held for the whole pass rather than per item, because initialization is not free.
    let _apartment = Apartment::enter();

    let mut filled = 0;

    for item in items {
        if item.icon_path.is_some() {
            continue;
        }

        let path = match cache.ensure(&item) {
            Ok(Some(path)) => path,
            Ok(None) => continue,
            // Plenty of items have no extractable artwork — a protocol URL, a package with no
            // logo. §32: a missing icon leaves the text result perfectly usable.
            Err(error) => {
                debug!(item = %item.stable_id, %error, "no artwork for this item");
                continue;
            }
        };

        let Some(path) = path.to_str() else { continue };

        let mut db = db::lock(database);
        match super::store::set_icon_path(&mut db, &item.stable_id, path) {
            Ok(true) => filled += 1,
            // The item was removed by a scan between the read and the write.
            Ok(false) => {}
            Err(error) => warn!(item = %item.stable_id, %error, "could not record artwork"),
        }
    }

    if filled > 0 {
        debug!(filled, "extracted artwork");
    }

    filled
}

/// A stable, filesystem-safe cache key for a launch target.
///
/// FNV-1a rather than a cryptographic hash: this names a cache file, so the only property that
/// matters is that the same target always produces the same name.
fn key(target: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;

    for byte in target.to_ascii_lowercase().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }

    format!("{hash:016x}")
}

fn extract(launch: &LaunchTarget) -> Result<Vec<u8>, IconError> {
    let shell_path = match launch {
        LaunchTarget::Executable { path, .. } | LaunchTarget::Shortcut { path } => {
            if !Path::new(path).exists() {
                return Err(IconError::NotAvailable);
            }
            path.clone()
        }
        LaunchTarget::AppIdentity { app_user_model_id } => {
            format!("{APPS_FOLDER}{app_user_model_id}")
        }
        LaunchTarget::Url { .. } => return Err(IconError::NotAvailable),
    };

    shell_image_png(&shell_path)
}

/// The image Windows would draw for a shell item, as PNG.
///
/// Callers running outside [`refresh_missing`] — the tests — get their own apartment, which is
/// harmless: `CoInitializeEx` is reference counted per thread.
fn shell_image_png(shell_path: &str) -> Result<Vec<u8>, IconError> {
    let _apartment = Apartment::enter();

    let wide = HSTRING::from(shell_path);

    // SAFETY: `wide` outlives the call, and `IShellItemImageFactory` is one of the interfaces
    // the shell item is documented to support.
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(&wide, None) }.map_err(|_| IconError::NotAvailable)?;

    let size = SIZE {
        cx: REQUESTED_SIZE,
        cy: REQUESTED_SIZE,
    };

    // `ICONONLY` keeps this from returning a document thumbnail, which for an executable would
    // be a picture of its contents rather than its icon. `BIGGERSIZEOK` lets the shell hand back
    // the 256×256 variant instead of scaling a 48×48 one up.
    let mut attempts = 0;

    let bitmap = loop {
        // SAFETY: the returned bitmap is owned by this call and freed by `OwnedBitmap`.
        match unsafe { factory.GetImage(size, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK) } {
            Ok(bitmap) => break OwnedBitmap(bitmap),

            // The shell extracts on its own thread when its cache is cold and answers `E_PENDING`
            // meanwhile. Waiting is correct here: this whole pass runs behind already-visible
            // text results, so a few hundred milliseconds costs nothing the user can perceive.
            Err(error) if error.code() == E_PENDING && attempts < PENDING_RETRIES => {
                attempts += 1;
                std::thread::sleep(PENDING_RETRY_DELAY);
            }

            Err(_) => return Err(IconError::NotAvailable),
        }
    };

    bitmap_to_png(bitmap.0)
}

/// Reads a 32-bit shell bitmap into straight RGBA and encodes it.
fn bitmap_to_png(bitmap: HBITMAP) -> Result<Vec<u8>, IconError> {
    let mut info = BITMAP::default();

    // SAFETY: `info` is a correctly sized `BITMAP` for a bitmap handle.
    let read = unsafe {
        GetObjectW(
            bitmap.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(std::ptr::from_mut(&mut info).cast()),
        )
    };

    if read == 0 || info.bmWidth <= 0 || info.bmHeight == 0 {
        return Err(IconError::Platform {
            operation: "reading the icon dimensions",
        });
    }

    let width = info.bmWidth;
    let height = info.bmHeight.abs();

    let mut header = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // Negative asks for top-down rows, which is the order an encoder expects. Requesting
            // it explicitly avoids having to guess the shell bitmap's own orientation.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bgra = vec![0_u8; (width as usize) * (height as usize) * 4];

    let screen = ScreenDc::acquire();
    // SAFETY: `bgra` is exactly the size `header` describes, and `screen` is a valid DC.
    let copied = unsafe {
        GetDIBits(
            screen.0,
            bitmap,
            0,
            height as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut header,
            DIB_RGB_COLORS,
        )
    };

    if copied == 0 {
        return Err(IconError::Platform {
            operation: "reading the icon pixels",
        });
    }

    let rgba = to_straight_rgba(&bgra);

    let mut png = Vec::new();
    image::write_buffer_with_format(
        &mut std::io::Cursor::new(&mut png),
        &rgba,
        width as u32,
        height as u32,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .map_err(IconError::Encode)?;

    Ok(png)
}

/// Converts premultiplied BGRA into the straight RGBA an encoder expects.
///
/// Icons with no alpha channel at all come back fully opaque with every alpha byte zero, which
/// would encode as an entirely transparent image. Detecting that and forcing opacity is the
/// standard fix, and it cannot misfire: a genuinely all-transparent icon is not worth caching.
fn to_straight_rgba(bgra: &[u8]) -> Vec<u8> {
    let no_alpha_channel = bgra.chunks_exact(4).all(|pixel| pixel[3] == 0);
    let mut rgba = Vec::with_capacity(bgra.len());

    for pixel in bgra.chunks_exact(4) {
        let (b, g, r, a) = (pixel[0], pixel[1], pixel[2], pixel[3]);

        if no_alpha_channel {
            rgba.extend_from_slice(&[r, g, b, 255]);
            continue;
        }

        // Undo premultiplication so edges do not darken against a light background.
        let unmultiply = |channel: u8| -> u8 {
            if a == 0 {
                0
            } else {
                ((u32::from(channel) * 255) / u32::from(a)).min(255) as u8
            }
        };

        rgba.extend_from_slice(&[unmultiply(r), unmultiply(g), unmultiply(b), a]);
    }

    rgba
}

/// COM apartment for the current thread, exited on drop.
struct Apartment;

impl Apartment {
    fn enter() -> Self {
        // SAFETY: reference counted per thread, and balanced by the `Drop` below. A thread that
        // is already in an apartment returns a failure code that is safe to ignore — the
        // matching `CoUninitialize` still just decrements the count.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        Self
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the `CoInitializeEx` in `enter`.
        unsafe { CoUninitialize() };
    }
}

/// Owned GDI bitmap.
struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        // SAFETY: the handle came from `GetImage`, which transfers ownership.
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

/// Borrowed screen device context, released on drop.
struct ScreenDc(windows::Win32::Graphics::Gdi::HDC);

impl ScreenDc {
    fn acquire() -> Self {
        // SAFETY: `None` asks for the whole screen, which never needs a window handle.
        Self(unsafe { GetDC(None) })
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: balances the `GetDC` in `acquire`.
        unsafe {
            ReleaseDC(None, self.0);
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use crate::discovery::Provider;
    use flint_proto::library::ItemKind;

    fn cache(tag: &str) -> (IconCache, PathBuf) {
        let root = std::env::temp_dir().join(format!("flint-icons-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        (IconCache::new(&root), root)
    }

    fn executable(path: &str) -> LibraryItem {
        LibraryItem::new(
            "test:item",
            "test",
            ItemKind::Application,
            "Test",
            LaunchTarget::Executable {
                path: path.to_owned(),
                args: None,
                working_dir: None,
            },
        )
    }

    #[test]
    fn the_cache_key_depends_only_on_the_target() {
        let (cache, root) = cache("key");

        let one = cache.path_for(&executable(r"C:\Windows\notepad.exe"));
        let two = cache.path_for(&executable(r"c:\windows\NOTEPAD.EXE"));
        let other = cache.path_for(&executable(r"C:\Windows\explorer.exe"));

        assert_eq!(one, two, "the same file must not be extracted twice");
        assert_ne!(one, other);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The point of §15.5: constructing the cache must not touch the disk, so a slow or full
    /// cache directory cannot delay anything on the text path.
    #[test]
    fn constructing_the_cache_creates_nothing() {
        let (_cache, root) = cache("lazy");

        assert!(!root.exists());
    }

    #[test]
    fn a_real_executable_yields_a_png() {
        let (cache, root) = cache("extract");
        let notepad = executable(r"C:\Windows\notepad.exe");

        let path = cache
            .ensure(&notepad)
            .expect("notepad should have an icon")
            .expect("the item has no artwork of its own");

        let bytes = std::fs::read(&path).expect("the cache file should exist");
        assert_eq!(
            &bytes[..8],
            b"\x89PNG\r\n\x1a\n",
            "the cache should hold a png"
        );

        let decoded = image::load_from_memory(&bytes).expect("should decode");
        assert!(decoded.width() >= 16);
        assert!(decoded.width() <= REQUESTED_SIZE as u32);

        // A real icon is not blank. Encoding premultiplied pixels as straight alpha, or losing
        // the alpha channel entirely, would both show up here.
        let rgba = decoded.to_rgba8();
        assert!(
            rgba.pixels().any(|pixel| pixel[3] > 0),
            "every pixel came out transparent"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_second_call_reuses_the_cached_file() {
        let (cache, root) = cache("reuse");
        let notepad = executable(r"C:\Windows\notepad.exe");

        let first = cache
            .ensure(&notepad)
            .expect("should extract")
            .expect("path");
        let written = std::fs::metadata(&first)
            .and_then(|meta| meta.modified())
            .expect("should have a timestamp");

        let second = cache
            .ensure(&notepad)
            .expect("should hit the cache")
            .expect("path");

        assert_eq!(first, second);
        assert_eq!(
            std::fs::metadata(&second)
                .and_then(|meta| meta.modified())
                .expect("should have a timestamp"),
            written,
            "the file should not have been rewritten"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Packaged apps have no file to point at; the shell namespace is the only route to their
    /// artwork, and it is the same image Start draws.
    #[test]
    fn a_packaged_app_yields_a_png() {
        let (cache, root) = cache("packaged");

        let Some(packaged) = super::super::appx::AppxProvider::new()
            .discover()
            .expect("packages should enumerate")
            .into_iter()
            .next()
        else {
            return;
        };

        let path = cache
            .ensure(&packaged)
            .expect("a packaged app should have artwork")
            .expect("the item has no artwork of its own");

        let bytes = std::fs::read(&path).expect("the cache file should exist");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn artwork_a_provider_already_found_is_left_alone() {
        let (cache, root) = cache("provider-art");
        let mut item = executable(r"C:\Windows\notepad.exe");
        item.icon_path = Some(r"C:\Windows\notepad.exe".to_owned());

        assert_eq!(
            cache.ensure(&item).expect("should succeed"),
            None,
            "a provider's own artwork wins"
        );
        assert!(!root.exists(), "nothing should have been extracted");
    }

    #[test]
    fn a_protocol_url_has_nothing_to_extract() {
        let (cache, root) = cache("url");
        let item = LibraryItem::new(
            "steam:730",
            "steam",
            ItemKind::Game,
            "Counter-Strike 2",
            LaunchTarget::Url {
                url: "steam://rungameid/730".to_owned(),
            },
        );

        assert!(matches!(cache.ensure(&item), Err(IconError::NotAvailable)));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_file_reports_no_artwork_rather_than_failing_loudly() {
        let (cache, root) = cache("missing");
        let item = executable(r"C:\this\does\not\exist.exe");

        assert!(matches!(cache.ensure(&item), Err(IconError::NotAvailable)));

        let _ = std::fs::remove_dir_all(&root);
    }
}

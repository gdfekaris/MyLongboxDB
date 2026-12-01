//! Cover photos on screen, and readying new ones.
//!
//! Stored photos are decoded by the app's own size-limited decoder and
//! handed to GTK as plain pixels, never to GTK's image loaders, since a
//! collection file may have come from someone else.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Weak;

use adw::prelude::*;
use gtk::{gdk, glib};
use mylongbox_core::{CopyId, CoverPhoto, Database, Side};
use mylongbox_media::{
    Edit, MAX_SAVED_SIDE, Output, RgbImage, THUMBNAIL_EDGE, apply_edit, cover_fit, decode_bytes,
    decode_saved, encode, preview, read_file, upright,
};

use crate::i18n::{fill, gettext};

/// The size of a cover in the grid; comic covers are about 2:3.
pub const TILE_WIDTH: i32 = 176;
pub const TILE_HEIGHT: i32 = 266;

/// Covers kept decoded for the grid. It readies hundreds of tiles at a
/// time, well beyond those on screen, and readies them all again
/// whenever the books shown are listed afresh, as after every change to
/// a book; decoding them each time would hold up the window. A cover at
/// tile size takes about 140 KB, so this many take under 300 MB.
const CACHED: usize = 2000;

/// A cover as the grid shows it.
struct Tile {
    texture: Option<gdk::Texture>,
    /// Whether it was kept at its stored size, for a sharper screen.
    whole: bool,
    /// When it was last asked for, by the cache's count of askings.
    used: u64,
}

#[derive(Default)]
struct Cache {
    db: Weak<Database>,
    tiles: HashMap<CopyId, Tile>,
    asked: u64,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

/// Points thumbnails at the open collection, or at none.
pub fn set_database(db: Weak<Database>) {
    CACHE.with_borrow_mut(|c| {
        *c = Cache {
            db,
            ..Cache::default()
        };
    });
}

/// Drops what is cached for a copy whose photos changed.
pub fn forget(copy: CopyId) {
    CACHE.with_borrow_mut(|c| {
        c.tiles.remove(&copy);
    });
}

/// The front cover of a copy as its tile in the grid shows it, if it has
/// one: cut to the tile's shape and no larger than the tile, so that
/// every cover of a large collection can be kept ready.
pub fn tile(copy: CopyId) -> Option<gdk::Texture> {
    tile_for(copy, sharp_screen())
}

/// Whether any screen draws more than one pixel for each of the app's,
/// where a cover shrunk to the tile's size would look soft.
fn sharp_screen() -> bool {
    gdk::Display::default().is_some_and(|display| {
        display
            .monitors()
            .iter::<gdk::Monitor>()
            .flatten()
            .any(|monitor| monitor.scale() > 1.0)
    })
}

/// The tile of a copy, kept `whole` at its stored size or shrunk to the
/// tile's.
fn tile_for(copy: CopyId, whole: bool) -> Option<gdk::Texture> {
    let found = CACHE.with_borrow_mut(|c| {
        c.asked += 1;
        let asked = c.asked;
        let tile = c.tiles.get_mut(&copy).filter(|t| t.whole == whole)?;
        tile.used = asked;
        Some(tile.texture.clone())
    });
    if let Some(found) = found {
        return found;
    }
    let db = CACHE.with_borrow(|c| c.db.upgrade())?;
    let texture = db
        .photo_thumbnail(copy, Side::Front)
        .ok()
        .flatten()
        .and_then(|jpeg| tile_texture(&jpeg, whole));
    CACHE.with_borrow_mut(|c| {
        // The one asked for longest ago makes room. Finding it reads
        // every entry, which takes far less time than the decoding
        // that a cache this full has just saved.
        if c.tiles.len() >= CACHED
            && !c.tiles.contains_key(&copy)
            && let Some(oldest) = c.tiles.iter().min_by_key(|(_, t)| t.used).map(|(k, _)| *k)
        {
            c.tiles.remove(&oldest);
        }
        let used = c.asked;
        c.tiles.insert(
            copy,
            Tile {
                texture: texture.clone(),
                whole,
                used,
            },
        );
    });
    texture
}

/// Decodes a stored thumbnail for a tile of the grid.
fn tile_texture(jpeg: &[u8], whole: bool) -> Option<gdk::Texture> {
    let image = decode_saved(jpeg, THUMBNAIL_EDGE).ok()?;
    if whole {
        return texture_of(&image);
    }
    let (width, height) = (
        u32::try_from(TILE_WIDTH).ok()?,
        u32::try_from(TILE_HEIGHT).ok()?,
    );
    texture_of(&cover_fit(&image, width, height))
}

/// The thumbnail of either side of a copy, whole, if it has one.
pub fn thumbnail_of(copy: CopyId, side: Side) -> Option<gdk::Texture> {
    let db = CACHE.with_borrow(|c| c.db.upgrade())?;
    db.photo_thumbnail(copy, side)
        .ok()
        .flatten()
        .and_then(|jpeg| thumbnail_texture(&jpeg))
}

/// Decodes a stored full-size photo for display, or `None` if it cannot
/// be read or is not one the app could have saved.
pub fn texture(jpeg: &[u8]) -> Option<gdk::Texture> {
    texture_of(&decode_saved(jpeg, MAX_SAVED_SIDE).ok()?)
}

/// Decodes a stored thumbnail for display, like [`texture`], held to the
/// thumbnail's own size, since so many are kept at once.
pub fn thumbnail_texture(jpeg: &[u8]) -> Option<gdk::Texture> {
    texture_of(&decode_saved(jpeg, THUMBNAIL_EDGE).ok()?)
}

/// Hands pixels to GTK to show.
pub fn texture_of(image: &RgbImage) -> Option<gdk::Texture> {
    let (width, height) = image.dimensions();
    let stride = usize::try_from(width).ok()?.checked_mul(3)?;
    let texture = gdk::MemoryTexture::new(
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        gdk::MemoryFormat::R8g8b8,
        &glib::Bytes::from(image.as_raw().as_slice()),
        stride,
    );
    Some(texture.upcast())
}

/// The longest edge of the picture the editor shows.
const PREVIEW_EDGE: u32 = 1200;

/// A photo read and ready for the editor.
pub struct Loaded {
    /// Upright and in sRGB, at full size.
    pub full: RgbImage,
    pub preview: RgbImage,
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The pixels would flood any log.
        f.debug_struct("Loaded")
            .field("full", &self.full.dimensions())
            .finish_non_exhaustive()
    }
}

/// Reads a photo file and readies it for editing. Slow for large
/// photos, so it runs away from the window.
pub fn load(path: &Path) -> Result<Loaded, String> {
    let bytes = read_file(path).map_err(|e| e.to_string())?;
    let full = confined(move || Ok(upright(decode_bytes(&bytes).map_err(|e| e.to_string())?)))?;
    let preview = preview(&full, PREVIEW_EDGE);
    Ok(Loaded { full, preview })
}

/// Readies a photo already in the collection for editing again, decoded
/// the way a photo file is. Slow for large photos, so it runs away from
/// the window.
pub fn load_saved(jpeg: &[u8]) -> Result<Loaded, String> {
    let bytes = jpeg.to_vec();
    let full = confined(move || Ok(upright(decode_bytes(&bytes).map_err(|e| e.to_string())?)))?;
    let preview = preview(&full, PREVIEW_EDGE);
    Ok(Loaded { full, preview })
}

/// Decodes on a thread of its own that can reach no files, sockets, or
/// other descriptors, so a photo crafted to take over a decoder finds
/// nothing within reach of that thread. The decoders are the code most
/// exposed to files from elsewhere, and partly written in C.
fn confined<T: Send + 'static>(
    decode: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    // Looked up before the thread starts: a translation is read from a
    // file, which the confined thread may not be able to open.
    // Translators: {reason} says why the photo thread could not lock itself
    // down, in English.
    let unsafe_text = gettext("the photo could not be read safely: {reason}");
    let thread = std::thread::Builder::new()
        .name("photo".into())
        .spawn(move || {
            let _decoders = mylongbox_media::load_decoders();
            match mylongbox_sandbox::confine_thread() {
                Ok(mylongbox_sandbox::Enforced::Fully) => {}
                // The filter still holds where Landlock does not.
                Ok(level) => eprintln!("mylongboxdb: photo thread file limits: {level:?}"),
                Err(why) => return Err(fill(&unsafe_text, &[("reason", &why.to_string())])),
            }
            decode()
        })
        .map_err(|e| e.to_string())?;
    thread
        .join()
        .unwrap_or_else(|_| Err(gettext("the photo could not be read")))
}

/// Applies the editor's changes to the full photo and makes the JPEGs
/// the collection keeps. Also slow, so also away from the window.
pub fn finish(full: &RgbImage, edit: &Edit, output: Output) -> Result<CoverPhoto, String> {
    let saved = if edit.is_identity() {
        encode(full, output)
    } else {
        encode(&apply_edit(full, edit), output)
    }
    .map_err(|e| e.to_string())?;
    Ok(CoverPhoto {
        full_jpeg: saved.full,
        thumb_jpeg: saved.thumbnail,
        width: saved.width,
        height: saved.height,
        sha256: saved.sha256,
    })
}

/// Makes the JPEGs the collection keeps from a photo file's bytes,
/// decoded with the same limits as a photo picked by hand. Slow, so it
/// runs away from the window.
pub fn prepare(bytes: &[u8], output: Output) -> Result<CoverPhoto, String> {
    let bytes = bytes.to_vec();
    let full = confined(move || Ok(upright(decode_bytes(&bytes).map_err(|e| e.to_string())?)))?;
    finish(&full, &Edit::default(), output)
}

/// What stands in for a missing photo: a card naming the missing side.
/// A `small` one, for the grid, shows only a short line.
pub fn placeholder(text: &str, small: bool) -> gtk::Box {
    let icon = gtk::Image::builder()
        .icon_name("image-missing-symbolic")
        .pixel_size(if small { 32 } else { 48 })
        .css_classes(["dim-label"])
        .build();
    let label = gtk::Label::builder()
        .label(text)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .max_width_chars(14)
        .css_classes(if small {
            ["caption", "dim-label"]
        } else {
            ["caption-heading", "dim-label"]
        })
        .build();
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .valign(gtk::Align::Center)
        .vexpand(true)
        .hexpand(true)
        .margin_start(8)
        .margin_end(8)
        .build();
    content.append(&icon);
    content.append(&label);
    content
}

/// A photo shown whole within its frame, inside something, such as a
/// button, that already says what it is to screen readers.
pub fn picture(texture: &gdk::Texture, fit: gtk::ContentFit) -> gtk::Picture {
    gtk::Picture::builder()
        .accessible_role(gtk::AccessibleRole::Presentation)
        .paintable(texture)
        .content_fit(fit)
        .can_shrink(true)
        .hexpand(true)
        .vexpand(true)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mylongbox_media::Crop;
    use std::rc::Rc;

    fn photo_of(width: u32, height: u32) -> CoverPhoto {
        let image = image_of(width, height);
        let saved = encode(&image, Output::default()).unwrap();
        CoverPhoto {
            full_jpeg: saved.full,
            thumb_jpeg: saved.thumbnail,
            width: saved.width,
            height: saved.height,
            sha256: saved.sha256,
        }
    }

    fn image_of(width: u32, height: u32) -> mylongbox_media::RgbImage {
        mylongbox_media::RgbImage::from_pixel(width, height, mylongbox_media::Rgb([200, 40, 40]))
    }

    /// Makes `n` copies of one book.
    fn copies(db: &Database, n: usize) -> Vec<CopyId> {
        use mylongbox_core::{
            Category, CopyFields, EditionFields, IssueFields, IssueNumber, SeriesFields,
        };
        let series = db
            .create_series(&SeriesFields::new("X-Men", Category::Comic))
            .unwrap();
        let issue = db
            .create_issue(
                series,
                &IssueFields::new(Some(IssueNumber::new("1").unwrap())),
            )
            .unwrap();
        let edition = db.create_edition(issue, &EditionFields::default()).unwrap();
        (0..n)
            .map(|_| db.create_copy(edition, &CopyFields::default()).unwrap())
            .collect()
    }

    #[test]
    fn stored_photos_become_textures_of_their_size() {
        let photo = photo_of(200, 300);
        let shown = texture(&photo.full_jpeg).unwrap();
        assert_eq!((shown.width(), shown.height()), (200, 300));
        assert!(texture(b"\xFF\xD8\xFF not really a JPEG").is_none());
        assert!(texture(b"").is_none());
    }

    #[test]
    fn tiles_are_cached_until_forgotten() {
        let db = Rc::new(Database::open_in_memory().unwrap());
        let copy = copies(&db, 1)[0];
        set_database(Rc::downgrade(&db));
        assert!(tile(copy).is_none());
        db.set_photo(copy, Side::Front, &photo_of(400, 600))
            .unwrap();
        assert!(tile(copy).is_none(), "the empty answer is cached");
        forget(copy);
        let texture = tile(copy).unwrap();
        assert_eq!((texture.width(), texture.height()), (176, 266));
        // Another photo is not seen until the copy is forgotten.
        db.set_photo(copy, Side::Front, &photo_of(900, 300))
            .unwrap();
        assert_eq!(tile(copy).unwrap(), texture, "the same texture again");

        // Closing the collection leaves nothing to show.
        set_database(Weak::new());
        assert!(tile(copy).is_none());
    }

    #[test]
    fn tiles_are_cut_to_the_grid_or_kept_whole() {
        let db = Rc::new(Database::open_in_memory().unwrap());
        let copies = copies(&db, 3);
        set_database(Rc::downgrade(&db));
        // Upright, sideways, and smaller than a tile.
        db.set_photo(copies[0], Side::Front, &photo_of(400, 600))
            .unwrap();
        db.set_photo(copies[1], Side::Front, &photo_of(900, 300))
            .unwrap();
        db.set_photo(copies[2], Side::Front, &photo_of(100, 150))
            .unwrap();
        let size = |copy, whole| {
            let texture = tile_for(copy, whole).unwrap();
            (texture.width(), texture.height())
        };
        assert_eq!(size(copies[0], false), (176, 266));
        assert_eq!(size(copies[1], false), (320, 107), "too short to cut");
        assert_eq!(size(copies[2], false), (100, 150), "never enlarged");
        // A sharper screen is given the stored thumbnail, and each kind
        // takes the other's place in the cache.
        assert_eq!(size(copies[0], true), (213, 320));
        assert_eq!(size(copies[0], false), (176, 266));
        CACHE.with_borrow(|c| assert_eq!(c.tiles.len(), 3));

        // The book's page shows either side whole.
        let front = thumbnail_of(copies[0], Side::Front).unwrap();
        assert_eq!((front.width(), front.height()), (213, 320));
        assert!(thumbnail_of(copies[0], Side::Back).is_none());
        set_database(Weak::new());
    }

    #[test]
    fn the_cache_drops_the_cover_asked_for_longest_ago() {
        let db = Rc::new(Database::open_in_memory().unwrap());
        let copies = copies(&db, CACHED + 2);
        set_database(Rc::downgrade(&db));
        for copy in &copies[..CACHED] {
            tile(*copy);
        }
        // The first is asked for again, so the second is now the oldest.
        tile(copies[0]);
        tile(copies[CACHED]);
        CACHE.with_borrow(|c| {
            assert_eq!(c.tiles.len(), CACHED);
            assert!(c.tiles.contains_key(&copies[0]));
            assert!(!c.tiles.contains_key(&copies[1]));
            assert!(c.tiles.contains_key(&copies[CACHED]));
        });
        tile(copies[CACHED + 1]);
        CACHE.with_borrow(|c| {
            assert_eq!(c.tiles.len(), CACHED);
            assert!(c.tiles.contains_key(&copies[0]));
            assert!(!c.tiles.contains_key(&copies[2]));
        });
        // One already kept takes no other's place.
        tile(copies[5]);
        CACHE.with_borrow(|c| assert_eq!(c.tiles.len(), CACHED));
        set_database(Weak::new());
    }

    #[test]
    fn photo_files_are_prepared_for_keeping() {
        let dir = std::env::temp_dir().join("mylongbox-covers-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cover.png");
        image_of(1000, 3000).save(&path).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.full.dimensions(), (1000, 3000));
        assert_eq!(loaded.preview.dimensions(), (400, 1200));
        let photo = finish(&loaded.full, &Edit::default(), Output::default()).unwrap();
        assert_eq!((photo.width, photo.height), (533, 1600));
        assert!(photo.full_jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
        let thumbnail = thumbnail_texture(&photo.thumb_jpeg).unwrap();
        assert!(thumbnail_texture(&photo.full_jpeg).is_none(), "too large");
        assert_eq!((thumbnail.width(), thumbnail.height()), (107, 320));

        // The edit is applied to the full photo: turned, then halved.
        let mut edit = Edit::default();
        edit.turn_right();
        edit.crop = Crop {
            left: 0.0,
            top: 0.0,
            right: 0.5,
            bottom: 1.0,
        };
        let photo = finish(&loaded.full, &edit, Output::default()).unwrap();
        assert_eq!((photo.width, photo.height), (1500, 1000));

        std::fs::write(&path, b"not a photo").unwrap();
        assert_eq!(
            load(&path).unwrap_err(),
            "this is not a JPEG, PNG, WebP, or HEIC photo"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_saved_photo_opens_again_for_editing() {
        let saved = photo_of(1000, 1500);
        let loaded = load_saved(&saved.full_jpeg).unwrap();
        assert_eq!(
            loaded.full.dimensions(),
            (saved.width, saved.height),
            "edited at the size it was saved"
        );
        let mut edit = Edit::default();
        edit.turn_right();
        let again = finish(&loaded.full, &edit, Output::default()).unwrap();
        assert_eq!((again.width, again.height), (saved.height, saved.width));
        assert_ne!(again.sha256, saved.sha256);
        assert!(load_saved(b"not a photo").is_err());
    }
}

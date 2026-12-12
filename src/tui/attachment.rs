//! Image attachments prepared for the harness by the interactive and print clients.
use super::{paste, shrink};
use serde_json::{json, Value};
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// The harness takes up to ten images and up to 5 MB of base64 per image.
pub(super) const MAX_IMAGES: usize = 10;
const MAX_IMAGE_BYTES: usize = 3_750_000;
const MAX_IMAGE_EDGE: u32 = 3000;

pub(super) fn count(count: usize) -> Result<(), String> {
    if count > MAX_IMAGES {
        return Err(trf!(
            "{count} images in one message: the harness takes {MAX_IMAGES} at most",
            "{count} images dans un message : le harness en prend {MAX_IMAGES} au plus"
        ));
    }
    Ok(())
}

pub(super) fn read(path: &Path, number: usize) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|error| {
        let path = path.display();
        trf!(
            "image #{number} unreadable ({path}): {error}",
            "image #{number} illisible ({path}) : {error}"
        )
    })
}

pub(super) fn encode(bytes: Vec<u8>, path: Option<&Path>, number: usize) -> Result<Value, String> {
    let (bytes, shrunk) = shrink::fit(bytes, MAX_IMAGE_EDGE, MAX_IMAGE_BYTES);
    if bytes.len() > MAX_IMAGE_BYTES {
        let megabytes = |bytes: usize| format!("{:.2}", bytes as f64 / 1_000_000.0);
        let (size, limit) = (megabytes(bytes.len()), megabytes(MAX_IMAGE_BYTES));
        let (taille, plafond) = (size.replace('.', ","), limit.replace('.', ","));
        return Err(trf!(
            "image #{number} is {size} MB: the harness takes {limit} MB at most",
            "l’image #{number} fait {taille} Mo : le harness en prend {plafond} Mo au plus"
        ));
    }
    let media = shrunk
        .or_else(|| path.and_then(paste::image_type))
        .unwrap_or("image/png");
    let extension = match shrunk {
        Some(media) => media.trim_start_matches("image/").replace("jpeg", "jpg"),
        None => path
            .and_then(Path::extension)
            .and_then(|extension| extension.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase(),
    };
    Ok(json!({
        "name": format!("image-{number}.{extension}"),
        "content": format!("data:{media};base64,{}", paste::base64(&bytes)),
    }))
}

pub(crate) fn from_paths(paths: &[PathBuf]) -> Result<Vec<Value>, String> {
    count(paths.len())?;
    paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let number = index + 1;
            let bytes = read(path, number)?;
            let image = image::ImageReader::new(Cursor::new(&bytes))
                .with_guessed_format()
                .ok();
            let media = image
                .as_ref()
                .and_then(image::ImageReader::format)
                .map(|format| format.to_mime_type());
            if media.is_none()
                || media != paste::image_type(path)
                || image
                    .and_then(|image| image.into_dimensions().ok())
                    .is_none()
            {
                let path = path.display();
                return Err(trf!(
                "unsupported or invalid image: {path} (expected PNG, JPEG, GIF, or WebP)",
                "image non prise en charge ou invalide : {path} (PNG, JPEG, GIF ou WebP attendu)"
            ));
            }
            encode(bytes, Some(path), number)
        })
        .collect()
}

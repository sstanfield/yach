//! Pictures for a model that can see.

use crate::base64;

/// The largest file.
pub const MAX_FILE: usize = 4 * 1024 * 1024;

/// The most of all of them in a request, as base64. It has every one that was not left out.
pub const MAX_ALL: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Where it is from, for the model.
    pub name: String,
    pub mime: String,
    /// In base64.
    pub data: String,
}

/// Why it is of no use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// Not one of the kinds that servers take.
    Unknown,
    TooLarge,
    /// The conversation has so many that no more fits.
    NoRoom,
    /// The model cannot see.
    Blind,
}

impl Problem {
    /// For the model.
    pub fn text(self) -> &'static str {
        match self {
            Self::Unknown => "it is no PNG, JPEG, GIF or WebP",
            Self::TooLarge => "it has more than 4 MiB. Make a smaller copy in $TMPDIR",
            Self::NoRoom => "there are too many images in this conversation already",
            Self::Blind => "this model is not set to see images",
        }
    }
}

/// What kind of image it is, from its first bytes: one that the usual servers take.
pub fn kind(start: &[u8]) -> Option<&'static str> {
    let is_gif = start.starts_with(b"GIF87a") || start.starts_with(b"GIF89a");
    let is_webp = start.starts_with(b"RIFF") && start.get(8..12) == Some(b"WEBP");
    let is_png = start.starts_with(b"\x89PNG\r\n\x1a\n");
    let is_jpeg = start.starts_with(b"\xff\xd8\xff");
    [
        (is_png, "image/png"),
        (is_jpeg, "image/jpeg"),
        (is_gif, "image/gif"),
        (is_webp, "image/webp"),
    ]
    .into_iter()
    .find(|(is_it, _)| *is_it)
    .map(|(_, mime)| mime)
}

impl Image {
    /// `room` is what a request still has for it, `None` if the model cannot see.
    pub fn new(name: String, bytes: &[u8], room: Option<usize>) -> Result<Self, Problem> {
        let mime = kind(bytes).ok_or(Problem::Unknown)?;
        let room = room.ok_or(Problem::Blind)?;
        if bytes.len() > MAX_FILE {
            return Err(Problem::TooLarge);
        }
        let data = base64::encode(bytes);
        if data.len() > room {
            return Err(Problem::NoRoom);
        }
        Ok(Self {
            name,
            mime: mime.into(),
            data,
        })
    }

    /// For the model and the user, who both see only this in the result.
    pub fn about(&self) -> String {
        let bytes = self.data.len() / 4 * 3;
        format!(
            "[An image, {}, about {bytes} bytes. It follows.]",
            self.mime
        )
    }

    pub fn url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_and_limits() {
        let room = Some(MAX_ALL);
        let png = b"\x89PNG\r\n\x1a\n1234";
        for (bytes, mime) in [
            (&png[..], "image/png"),
            (b"\xff\xd8\xff\xe0123", "image/jpeg"),
            (b"GIF89a123456", "image/gif"),
            (b"GIF87a123456", "image/gif"),
            (b"RIFF1234WEBPVP8 ", "image/webp"),
        ] {
            let image = Image::new("a".into(), bytes, room).unwrap();
            assert_eq!(image.mime, mime);
        }
        for bytes in [&b"RIFF1234WAVE"[..], b"", b"<svg>", b"\x89PNG"] {
            assert_eq!(Image::new("a".into(), bytes, room), Err(Problem::Unknown));
        }
        let with = |room| Image::new("a".into(), png, room);
        assert_eq!(with(None), Err(Problem::Blind));
        assert_eq!(with(Some(15)), Err(Problem::NoRoom));
        assert!(with(Some(16)).is_ok());
        let mut large = png.to_vec();
        large.resize(MAX_FILE + 1, 0);
        assert_eq!(Image::new("a".into(), &large, room), Err(Problem::TooLarge));
    }
}
